//! Data prepared at the draw boundary and reused across layout, focus and cursor changes.
use std::collections::HashMap;
use std::sync::Arc;

use super::{
    App, TaskListMode, TaskListRow, TaskRowKind, TaskSourceFilter, Theme, View,
    ensure_summary_cache, prepare_trend_data_at,
};
use crate::history::{
    HistoryData, LocalHalfHourBucket, QuotaPoint, SharedHistorySeries, WeeklyLocalPoint,
};
use crate::time::{Duration, UtcTimestamp};
use crate::trends::{TrendsReport, trend_day_bounds};

pub(super) struct PreparedOverview {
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

    fn new(app: &App) -> Self {
        let (rows, ordinary_task_count) =
            app.filtered_task_rows_with_total(Some(&app.expanded_task_threads));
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

    pub(super) fn prepare_view(&mut self, now: UtcTimestamp) {
        match self.view {
            View::Overview => {
                if self
                    .prepared_overview
                    .as_ref()
                    .is_none_or(|view| !view.matches(self))
                {
                    self.prepared_overview = Some(Arc::new(PreparedOverview::new(self)));
                    self.prepared_turns = None;
                }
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
