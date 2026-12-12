//! Data prepared at the draw boundary and reused across layout, focus and cursor changes.
use std::collections::HashMap;
use std::sync::Arc;

use super::{
    App, TaskListMode, TaskListRow, TaskRowKind, TaskSourceFilter, Theme, View, WindowScope,
    ensure_summary_cache, has_legacy_codex_window, legacy_task_usage, legacy_turn_usage,
    prepare_trend_data_at, rollup_task_row, window_analysis_position,
};
use crate::domain::{Snapshot, WindowAnalysis, WindowUsage};
use crate::history::{
    HistoryData, LocalHalfHourBucket, QuotaPoint, SharedHistorySeries, WeeklyLocalPoint,
};
use crate::time::{Duration, UtcTimestamp};
use crate::trends::{TrendsReport, trend_day_bounds};

// Positions point into the immutable published snapshot. A missing entry is
// authoritative zero, even when a remote live record has cumulative counters.
struct WindowPositions {
    threads: Vec<usize>,
    turns: Vec<usize>,
}

impl WindowPositions {
    fn new(snapshot: &Snapshot, analysis: &WindowAnalysis) -> Self {
        fn positions<K: Eq + std::hash::Hash>(
            records: impl Iterator<Item = K>,
            analysis: impl Iterator<Item = K>,
        ) -> Vec<usize> {
            let mut lookup = HashMap::new();
            for (position, id) in analysis.enumerate() {
                // Match the first observation for a duplicate, as the direct lookup does.
                lookup.entry(id).or_insert(position);
            }
            records
                .map(|id| lookup.get(&id).copied().unwrap_or(usize::MAX))
                .collect()
        }
        Self {
            threads: positions(
                snapshot.tasks.iter().map(|task| task.thread_id.as_str()),
                analysis.threads.iter().map(|row| row.thread_id.as_str()),
            ),
            turns: positions(
                snapshot
                    .turns
                    .iter()
                    .map(|turn| (turn.thread_id.as_str(), turn.turn_id.as_str())),
                analysis
                    .turns
                    .iter()
                    .map(|row| (row.thread_id.as_str(), row.turn_id.as_str())),
            ),
        }
    }
}

pub(super) struct OverviewWindow {
    scope: WindowScope,
    long_context: bool,
    base: Option<(usize, WindowPositions)>,
    legacy: bool,
    adjusted: Option<WindowPositions>,
}

impl OverviewWindow {
    pub(super) fn new(snapshot: &Snapshot, scope: WindowScope, long_context: bool) -> Self {
        let position = window_analysis_position(snapshot, scope);
        let analysis = position.map(|position| &snapshot.window_analyses[position]);
        Self {
            scope,
            long_context,
            base: position.zip(analysis.map(|analysis| WindowPositions::new(snapshot, analysis))),
            legacy: scope == WindowScope::FiveHours && has_legacy_codex_window(snapshot),
            adjusted: analysis
                .filter(|_| long_context)
                .and_then(|analysis| analysis.api_long_context.as_deref())
                .map(|adjusted| WindowPositions::new(snapshot, adjusted)),
        }
    }

    pub(super) fn has_analysis(&self) -> bool {
        self.base.is_some()
    }

    fn usage(
        &self,
        snapshot: &Snapshot,
        indexed: impl Fn(&WindowPositions, &WindowAnalysis) -> WindowUsage,
        legacy: impl FnOnce() -> WindowUsage,
    ) -> WindowUsage {
        let Some((position, base)) = &self.base else {
            return if self.legacy {
                legacy()
            } else {
                WindowUsage::default()
            };
        };
        let analysis = &snapshot.window_analyses[*position];
        let original = indexed(base, analysis);
        if let Some((adjusted, alternate)) = self
            .adjusted
            .as_ref()
            .zip(analysis.api_long_context.as_deref())
        {
            // The long-context switch changes the quota projection, never the API price.
            WindowUsage {
                api_equivalent_cost: original.api_equivalent_cost,
                ..indexed(adjusted, alternate)
            }
        } else {
            original
        }
    }

    pub(super) fn task_usage(&self, snapshot: &Snapshot, index: usize) -> WindowUsage {
        self.usage(
            snapshot,
            |positions, analysis| {
                analysis
                    .threads
                    .get(positions.threads[index])
                    .map(|row| row.usage)
                    .unwrap_or_default()
            },
            || legacy_task_usage(&snapshot.tasks[index]),
        )
    }

    pub(super) fn turn_usage(&self, snapshot: &Snapshot, index: usize) -> WindowUsage {
        self.usage(
            snapshot,
            |positions, analysis| {
                analysis
                    .turns
                    .get(positions.turns[index])
                    .map(|row| row.usage)
                    .unwrap_or_default()
            },
            || legacy_turn_usage(&snapshot.turns[index]),
        )
    }
}

pub(super) struct PreparedOverview {
    window: Arc<OverviewWindow>,
    rollups: HashMap<usize, WindowUsage>,
    query: String,
    mode: TaskListMode,
    source: TaskSourceFilter,
    pub(super) rows: Vec<TaskListRow>,
    pub(super) positions: HashMap<usize, usize>,
    pub(super) session_count: usize,
    pub(super) ordinary_task_count: usize,
    pub(super) collapsible: bool,
    pub(super) all_collapsed: bool,
}

impl PreparedOverview {
    fn matches(&self, app: &App) -> bool {
        self.query == app.task_search
            && self.mode == app.task_list_mode
            && self.source == app.task_source_filter
    }

    pub(super) fn row_usage(&self, snapshot: &Snapshot, row: &TaskListRow) -> WindowUsage {
        self.rollups.get(&row.index).copied().unwrap_or_else(|| {
            if row.kind == TaskRowKind::DeletedRoot {
                WindowUsage::default()
            } else {
                self.window.task_usage(snapshot, row.index)
            }
        })
    }

    fn new(app: &App, window: Arc<OverviewWindow>) -> Self {
        let (rows, ordinary_task_count) =
            app.filtered_task_rows_with_total(Some(&app.expanded_task_threads));
        let rollups = rows
            .iter()
            .filter(|row| !row.hidden_descendants.is_empty())
            .map(|row| {
                (
                    row.index,
                    rollup_task_row(&app.snapshot, row, window.has_analysis(), |index| {
                        window.task_usage(&app.snapshot, index)
                    }),
                )
            })
            .collect();
        let positions = rows
            .iter()
            .enumerate()
            .map(|(position, row)| (row.index, position))
            .collect();
        let session_count = rows
            .iter()
            .filter(|row| row.kind == TaskRowKind::Session)
            .count();
        let collapsible = app.filtered_collapsible_task_threads();
        let all_collapsed = !collapsible.is_empty()
            && collapsible
                .iter()
                .all(|id| !app.expanded_task_threads.contains(id));
        Self {
            window,
            rollups,
            query: app.task_search.clone(),
            mode: app.task_list_mode,
            source: app.task_source_filter,
            rows,
            positions,
            session_count,
            ordinary_task_count,
            collapsible: !collapsible.is_empty(),
            all_collapsed,
        }
    }
}

pub(super) struct PreparedTurns {
    task: usize,
    query: String,
    theme: Theme,
    pub(super) indices: Arc<Vec<usize>>,
    pub(super) raw_count: usize,
}

impl PreparedTurns {
    fn matches(&self, app: &App) -> bool {
        self.task == app.selected_task && self.query == app.turn_search && self.theme == app.theme
    }

    fn new(app: &App) -> Self {
        let mut indices = app.raw_turn_indices();
        let raw_count = indices.len();
        let query = app.turn_search.to_lowercase();
        if !query.is_empty() {
            indices
                .retain(|&index| app.turn_matches_filter_query(&app.snapshot.turns[index], &query));
        }
        Self {
            task: app.selected_task,
            query: app.turn_search.clone(),
            theme: app.theme,
            raw_count,
            indices: Arc::new(indices),
        }
    }
}

pub(super) struct PreparedTrends {
    quota: SharedHistorySeries<QuotaPoint>,
    buckets: SharedHistorySeries<LocalHalfHourBucket>,
    weekly: SharedHistorySeries<WeeklyLocalPoint>,
    next_observation: Option<UtcTimestamp>,
    pub(super) report: Arc<TrendsReport>,
}

impl PreparedTrends {
    pub(super) fn matches_history(&self, history: &HistoryData) -> bool {
        self.quota.shares_records_with(&history.quota_points)
            && self.buckets.shares_records_with(&history.half_hour_buckets)
            && self
                .weekly
                .shares_records_with(&history.weekly_local_points)
            && self.report.history_warnings == history.warnings
            && self.report.history_read_only == history.read_only
    }

    fn matches(&self, app: &App, now: UtcTimestamp) -> bool {
        self.report.as_of <= now
            && self.report.day_offset == app.trend_day_offset
            && self.report.api_long_context_multiplier == app.api_long_context_multiplier
            && self.matches_history(&app.history)
            && self.next_observation.is_none_or(|boundary| now < boundary)
            && self.report.half_hour_bounds == trend_day_bounds(now, app.trend_day_offset)
    }

    fn new(app: &App, now: UtcTimestamp) -> Self {
        // Future samples can become visible before the next aligned bucket.
        // A weekly cycle also changes its live readout at its start and reset.
        let cycle_edges = |observed, reset: UtcTimestamp| {
            [
                Some(observed),
                Some(reset),
                reset.checked_sub_signed(Duration::days(7)),
            ]
            .into_iter()
            .flatten()
        };
        let next_observation = app
            .history
            .quota_points
            .iter()
            .flat_map(|p| cycle_edges(p.observed_at, p.resets_at))
            .chain(
                app.history
                    .weekly_local_points
                    .iter()
                    .flat_map(|p| cycle_edges(p.observed_at, p.resets_at)),
            )
            .chain(app.history.half_hour_buckets.iter().map(|b| b.sampled_at))
            .filter(|at| *at > now)
            .min();
        Self {
            quota: app.history.quota_points.clone(),
            buckets: app.history.half_hour_buckets.clone(),
            weekly: app.history.weekly_local_points.clone(),
            next_observation,
            report: Arc::new(prepare_trend_data_at(app, now)),
        }
    }
}

impl App {
    pub(super) fn invalidate_overview_rows(&mut self) {
        self.prepared_overview = None;
        self.prepared_turns = None;
    }

    pub(super) fn task_visible(&self, index: usize) -> bool {
        self.prepared_overview
            .as_ref()
            .filter(|view| view.matches(self))
            .map_or_else(
                || self.filtered_task_indices().contains(&index),
                |view| view.positions.contains_key(&index),
            )
    }

    pub(super) fn current_turns(&self) -> Option<&PreparedTurns> {
        self.prepared_overview
            .as_ref()
            .filter(|view| view.matches(self))?;
        self.prepared_turns
            .as_ref()
            .filter(|view| view.matches(self))
    }

    // Input can arrive before the first draw or after a filter change. Navigation
    // and drawing must agree on the visible order, including collapsed groups.
    pub(super) fn prepare_overview_rows(&mut self) -> Arc<PreparedOverview> {
        let scope = self.window_scope;
        let long_context = self.api_long_context_multiplier;
        if self
            .overview_window
            .as_ref()
            .is_some_and(|window| window.scope != scope || window.long_context != long_context)
        {
            self.overview_window = None;
            self.invalidate_overview_rows();
        }
        if let Some(view) = &self.prepared_overview
            && view.matches(self)
        {
            return Arc::clone(view);
        }
        let window = self.overview_window.get_or_insert_with(|| {
            Arc::new(OverviewWindow::new(&self.snapshot, scope, long_context))
        });
        let window = Arc::clone(window);
        let view = Arc::new(PreparedOverview::new(self, window));
        self.prepared_overview = Some(Arc::clone(&view));
        self.prepared_turns = None;
        view
    }

    pub(super) fn prepare_view(&mut self, now: UtcTimestamp) {
        match self.view {
            View::Overview => {
                self.prepare_overview_rows();
                if self.current_turns().is_none() {
                    self.prepared_turns = Some(PreparedTurns::new(self));
                }
            }
            View::Summary => ensure_summary_cache(self, now),
            View::Trends
                if self
                    .prepared_trends
                    .as_ref()
                    .is_none_or(|view| !view.matches(self, now)) =>
            {
                self.prepared_trends = Some(PreparedTrends::new(self, now));
            }
            View::Trends | View::Health | View::Settings => {}
        }
    }
}
