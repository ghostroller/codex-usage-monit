use super::stacked_area::{StackedArea, StackedAreaPlot, StackedAreaSeries, StackedAreaState};
use super::{
    App, PreparedSummary, SummaryChartData, SummaryDailyState, SummaryGrain, SummaryMetric,
    SummaryMetrics, SummaryProjectSeries, Theme, extend_assigned_summary_project_colors,
    extend_summary_project_colors_from_history, nice_trend_maximum, ranked_project_series,
    summary_daily_is_lower_bound, summary_project_display_labels, summary_project_metrics_at,
    summary_project_order, summary_project_series_has_values,
};
use ratatui::layout::Rect;
use ratatui::style::Color;

#[cfg(test)]
thread_local! {
    pub(super) static BUILD_COUNTS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SummaryProjectViewSettings {
    pub(super) metric: SummaryMetric,
    pub(super) long_context: bool,
    grain: SummaryGrain,
    theme: Theme,
    show_all: bool,
}

impl SummaryProjectViewSettings {
    pub(super) fn current(app: &App) -> Self {
        Self {
            metric: app.summary_metric,
            long_context: app.api_long_context_multiplier,
            grain: app.summary_grain,
            theme: app.theme,
            show_all: app.summary_show_all_projects,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct RankedProject {
    pub(super) key: String,
    pub(super) label: String,
    pub(super) totals: SummaryMetrics,
    pub(super) color: Color,
}

#[derive(Clone, Debug)]
pub(super) struct SummaryProjectView {
    pub(super) settings: SummaryProjectViewSettings,
    pub(super) top: Vec<RankedProject>,
    pub(super) count: usize,
    pub(super) series: Vec<SummaryProjectSeries>,
    pub(super) states: Vec<SummaryDailyState>,
    pub(super) complete: usize,
    pub(super) partial: usize,
    pub(super) lower_bound: bool,
    pub(super) has_values: bool,
    pub(super) y_max: f64,
    plot: Option<StackedAreaPlot>,
}

impl SummaryProjectView {
    pub(super) fn prepare(
        app: &mut App,
        prepared: &PreparedSummary,
        chart: &SummaryChartData,
    ) -> Self {
        #[cfg(test)]
        {
            let (views, plots) = BUILD_COUNTS.get();
            BUILD_COUNTS.set((views + 1, plots));
        }
        let settings = SummaryProjectViewSettings::current(app);
        let colors = &mut app.summary_project_colors;
        // Change the tree palette together with the cached bars and plot. A theme
        // round trip in another view must leave all three on the same assignment.
        if app.summary_project_color_theme != settings.theme {
            colors.clear();
            app.summary_project_color_theme = settings.theme;
        }
        if colors.is_empty() {
            extend_summary_project_colors_from_history(colors, &app.history, app.theme);
        }
        extend_assigned_summary_project_colors(
            colors,
            prepared
                .usage
                .projects
                .iter()
                .map(|project| project.key.as_str()),
            app.theme,
        );
        let ranked = summary_project_order(&prepared.usage, settings.metric, settings.long_context);
        let labels = summary_project_display_labels(&prepared.usage);
        let top = ranked
            .iter()
            .take(8)
            .map(|project| RankedProject {
                key: project.key.clone(),
                label: labels[&project.key].clone(),
                totals: project.totals,
                color: colors[&project.key],
            })
            .collect();
        let count = ranked.partition_point(|project| {
            settings.metric.value(project.totals, settings.long_context) > 0
        });
        let series = ranked_project_series(
            &ranked[..count],
            chart,
            &labels,
            colors,
            settings.show_all,
            settings.theme,
        );
        let states: Vec<_> = chart
            .buckets
            .iter()
            .map(|bucket| {
                prepared.chart_bucket_state(
                    bucket,
                    chart.grain,
                    settings.metric,
                    settings.long_context,
                )
            })
            .collect();
        let complete = states
            .iter()
            .filter(|state| **state == SummaryDailyState::Complete)
            .count();
        let partial = states
            .iter()
            .filter(|state| **state == SummaryDailyState::Partial)
            .count();
        let maximum = chart
            .buckets
            .iter()
            .zip(&states)
            .filter(|(_, state)| **state != SummaryDailyState::Missing)
            .map(|(bucket, _)| settings.metric.value(bucket.totals, settings.long_context))
            .max()
            .unwrap_or_default();
        let y_max = if maximum == 0 {
            1.0
        } else {
            nice_trend_maximum(maximum as f64)
        };
        let lower_bound =
            summary_daily_is_lower_bound(prepared, chart, settings.metric, settings.long_context);
        let has_values = summary_project_series_has_values(
            &series,
            chart,
            &states,
            settings.metric,
            settings.long_context,
        );
        Self {
            settings,
            top,
            count,
            series,
            states,
            complete,
            partial,
            lower_bound,
            has_values,
            y_max,
            plot: None,
        }
    }

    /// Only the terminal-sized raster is retained. The usage chart stays sparse even in the hourly, all-projects view.
    pub(super) fn plot(&mut self, chart: &SummaryChartData, area: Rect) -> &StackedAreaPlot {
        let size = (area.width, area.height);
        if self.plot.as_ref().is_some_and(|plot| plot.size != size) {
            self.plot = None;
        }
        self.plot.get_or_insert_with(|| {
            #[cfg(test)]
            {
                let (views, plots) = BUILD_COUNTS.get();
                BUILD_COUNTS.set((views, plots + 1));
            }
            let layers = self
                .series
                .iter()
                .map(|candidate| {
                    StackedAreaSeries::new(
                        candidate.color,
                        (0..chart.buckets.len())
                            .map(|index| {
                                self.settings.metric.value(
                                    summary_project_metrics_at(candidate, chart, index),
                                    self.settings.long_context,
                                )
                            })
                            .collect(),
                    )
                })
                .collect::<Vec<_>>();
            let states = self
                .states
                .iter()
                .map(|state| match state {
                    SummaryDailyState::Complete => StackedAreaState::Complete,
                    SummaryDailyState::Partial => StackedAreaState::Partial,
                    SummaryDailyState::Missing => StackedAreaState::Missing,
                })
                .collect::<Vec<_>>();
            StackedArea::new(
                &layers,
                &states,
                self.y_max,
                self.settings.theme.palette().background,
            )
            .rasterize(size.0, size.1)
        })
    }
}
