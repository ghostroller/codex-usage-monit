//! Selection and deadlines for the single interactive collection worker.
use crate::domain::Provenance;
use crate::snapshot::CollectionResult;
use std::time::{Duration, Instant};

pub(crate) const LOCAL_REFRESH: Duration = Duration::from_secs(2);
pub(crate) const ACCOUNT_REFRESH: Duration = Duration::from_secs(45);
pub(crate) const ACCOUNT_REFRESH_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_secs(5), Duration::from_secs(10)];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshWork {
    Bootstrap,
    SourceQuery,
    SummaryBackfill,
    Collect { account: bool },
}

pub(crate) struct RefreshSchedule {
    pub(crate) initial_bootstrap_pending: bool,
    pub(crate) history_source_query_pending: bool,
    pub(crate) summary_backfill_pending: bool,
    pub(crate) summary_backfill_running: bool,
    pub(crate) worker_running: bool,
    pub(crate) refresh_retry_not_before: Option<Instant>,
    pub(crate) refresh_stopped: bool,
    pub(crate) last_local_refresh: Instant,
    pub(crate) next_account_refresh: Instant,
    pub(crate) account_refresh_retry_count: usize,
}

impl RefreshSchedule {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            initial_bootstrap_pending: false,
            history_source_query_pending: false,
            summary_backfill_pending: false,
            summary_backfill_running: false,
            worker_running: false,
            refresh_retry_not_before: None,
            refresh_stopped: false,
            last_local_refresh: now,
            next_account_refresh: now,
            account_refresh_retry_count: 0,
        }
    }

    pub(crate) fn claim_work(
        &mut self,
        now: Instant,
        forced_local: bool,
        account_enabled: bool,
        long_summary_visible: bool,
        remote_only: bool,
        needs_backfill: impl FnOnce() -> bool,
    ) -> Option<RefreshWork> {
        if self.refresh_stopped || self.worker_running || self.refresh_retry_wait(now).is_some() {
            return None;
        }
        self.refresh_retry_not_before = None;
        let work = if std::mem::take(&mut self.initial_bootstrap_pending) {
            RefreshWork::Bootstrap
        } else if std::mem::take(&mut self.history_source_query_pending) {
            RefreshWork::SourceQuery
        } else {
            let local_due = now.saturating_duration_since(self.last_local_refresh) >= LOCAL_REFRESH;
            let account = !forced_local && account_enabled && self.account_refresh_due(now);
            if !forced_local && local_due && long_summary_visible && !self.summary_backfill_running
            {
                self.summary_backfill_pending = needs_backfill();
            }
            if !forced_local
                && long_summary_visible
                && self.summary_backfill_pending
                && !remote_only
                && !account
            {
                self.summary_backfill_pending = false;
                self.summary_backfill_running = true;
                RefreshWork::SummaryBackfill
            } else if forced_local || local_due || account {
                RefreshWork::Collect { account }
            } else {
                return None;
            }
        };
        self.worker_running = true;
        Some(work)
    }

    pub(crate) fn next_wake(
        &self,
        now: Instant,
        account_enabled: bool,
        channel_poll: Duration,
    ) -> Duration {
        if self.refresh_stopped {
            return LOCAL_REFRESH;
        }
        if self.worker_running {
            return channel_poll;
        }
        if let Some(wait) = self.refresh_retry_wait(now) {
            return wait;
        }
        let local =
            LOCAL_REFRESH.saturating_sub(now.saturating_duration_since(self.last_local_refresh));
        if account_enabled {
            local.min(self.next_account_refresh.saturating_duration_since(now))
        } else {
            local
        }
    }

    pub(crate) fn account_refresh_due(&self, now: Instant) -> bool {
        now >= self.next_account_refresh
    }

    pub(crate) fn refresh_retry_wait(&self, now: Instant) -> Option<Duration> {
        self.refresh_retry_not_before
            .map(|retry_not_before| retry_not_before.saturating_duration_since(now))
            .filter(|wait| !wait.is_zero())
    }

    pub(crate) fn schedule_next_account_refresh(
        &mut self,
        result: &CollectionResult,
        now: Instant,
    ) {
        let delay = if account_refresh_is_complete(result) {
            self.account_refresh_retry_count = 0;
            ACCOUNT_REFRESH
        } else {
            self.next_account_refresh_retry_delay()
        };
        self.next_account_refresh = now.checked_add(delay).unwrap_or(now);
    }

    pub(crate) fn schedule_account_refresh_retry(&mut self, now: Instant) {
        let delay = self.next_account_refresh_retry_delay();
        self.next_account_refresh = now.checked_add(delay).unwrap_or(now);
    }

    fn next_account_refresh_retry_delay(&mut self) -> Duration {
        let delay = ACCOUNT_REFRESH_RETRY_DELAYS
            .get(self.account_refresh_retry_count)
            .copied()
            .unwrap_or(ACCOUNT_REFRESH);
        self.account_refresh_retry_count = self
            .account_refresh_retry_count
            .saturating_add(1)
            .min(ACCOUNT_REFRESH_RETRY_DELAYS.len());
        delay
    }
}
fn account_limits_are_fresh(result: &CollectionResult) -> bool {
    result
        .account
        .limits
        .iter()
        .any(|limit| limit.provenance == Provenance::ServerSnapshot)
}

pub(crate) fn account_refresh_is_complete(result: &CollectionResult) -> bool {
    let reset_credits_complete = result
        .account
        .rate_limit_reset_credits
        .as_ref()
        .is_none_or(|reset_credits| reset_credits.provenance == Provenance::ServerSnapshot);

    account_limits_are_fresh(result)
        && !result.account.rate_limit_reset_credits_partial
        && reset_credits_complete
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_schedule_prioritizes_bootstrap_query_account_and_summary_without_overlap() {
        let now = Instant::now();
        let mut schedule = RefreshSchedule::new(now);
        schedule.initial_bootstrap_pending = true;
        schedule.history_source_query_pending = true;
        schedule.summary_backfill_pending = true;
        let claim = |schedule: &mut RefreshSchedule| {
            schedule.claim_work(now, false, true, true, false, || {
                panic!("local scan not due")
            })
        };
        assert_eq!(claim(&mut schedule), Some(RefreshWork::Bootstrap));
        assert_eq!(claim(&mut schedule), None);
        schedule.worker_running = false;
        assert_eq!(claim(&mut schedule), Some(RefreshWork::SourceQuery));
        schedule.worker_running = false;
        assert_eq!(
            claim(&mut schedule),
            Some(RefreshWork::Collect { account: true })
        );
        schedule.worker_running = false;
        schedule.next_account_refresh = now + ACCOUNT_REFRESH;
        assert_eq!(claim(&mut schedule), Some(RefreshWork::SummaryBackfill));
        assert!(schedule.summary_backfill_running);
        assert!(!schedule.summary_backfill_pending);
    }
}
