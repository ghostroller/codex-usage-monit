use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::Instant;

use super::{
    App, ProjectMappingsSettingsState, REMOTE_CONFIG_BUSY_RETRY,
    REMOTE_SOURCE_METADATA_REFRESH_INTERVAL, RemoteActionStatus, RemoteEditorMode,
    RemoteEditorState, RemotePurgeConfirmation, RemoteRemoveConfirmation, RemoteSourcesState,
    RemoteUiActionKind, RemoteUpdateDialog, SettingItem, View, io_error_category,
    load_project_mappings_settings_state, load_remote_history_sources, load_remote_sources_state,
};
use super::{RemoteUiActionCompletion, RemoteUiActionOutcome};
use crate::file_lock::LockWait;
use crate::project_mapping::ProjectMappingStore;
use crate::remote_bandwidth_budget::RemoteBandwidthBudgetStore;
use crate::remote_sync_health::RemoteSyncHealthStore;
use crate::remotes_config::{RemotesConfig, RemotesConfigMutation, RemotesConfigStore};
use crate::source_history::SourceHistoryStore;
use crate::source_model::{ProjectDisplayLabel, ProjectInstanceId};
use crate::time::UtcTimestamp;

pub(super) enum MappingChange {
    Merge {
        label: ProjectDisplayLabel,
        manual: bool,
    },
    Split,
}

pub(super) enum SettingsConfirmation {
    Editor(RemoteEditorState),
    Update(RemoteUpdateDialog),
    Remove(RemoteRemoveConfirmation),
    Purge(RemotePurgeConfirmation),
}

pub(super) enum SettingsAction {
    Config {
        revision: u64,
        mutation: RemotesConfigMutation,
        label: String,
    },
    Mapping {
        revision: u64,
        instance_ids: Vec<ProjectInstanceId>,
        change: MappingChange,
    },
    Confirm(SettingsConfirmation),
}

struct Stores {
    config: RemotesConfigStore,
    mappings: ProjectMappingStore,
    health: Option<RemoteSyncHealthStore>,
    bandwidth: Option<RemoteBandwidthBudgetStore>,
    history: Option<SourceHistoryStore>,
}

enum Request {
    Remotes {
        previous: Option<RemotesConfig>,
        history: bool,
    },
    Mappings,
    Action(SettingsAction),
}

enum Completion {
    Remotes {
        state: RemoteSourcesState,
        retry: bool,
        history: bool,
    },
    Mappings(ProjectMappingsSettingsState, bool),
    Config(io::Result<RemotesConfig>, String),
    Mapping(String),
    Confirm(SettingsConfirmation, Result<(), String>),
}

impl Request {
    fn execute(self, stores: Stores, cancelled: &Arc<AtomicBool>) -> Completion {
        match self {
            Self::Remotes { previous, history } => {
                let health = stores.health.map(|s| s.with_lock_wait(LockWait::Try));
                let bandwidth = stores.bandwidth.map(|s| s.with_lock_wait(LockWait::Try));
                let (mut state, retry) = load_remote_sources_state(
                    &stores.config,
                    health.as_ref(),
                    bandwidth.as_ref(),
                    previous.as_ref(),
                    UtcTimestamp::now(),
                );
                if history {
                    (state.history_sources, state.history_error) =
                        load_remote_history_sources(stores.history.as_ref());
                }
                Completion::Remotes {
                    state,
                    retry,
                    history,
                }
            }
            Self::Mappings => {
                let (state, busy) = load_project_mappings_settings_state(
                    &stores.mappings.with_lock_wait(LockWait::Try),
                );
                Completion::Mappings(state, busy)
            }
            Self::Action(action) => {
                let wait = LockWait::UntilCancelled(Arc::clone(cancelled));
                match action {
                    SettingsAction::Config {
                        revision,
                        mutation,
                        label,
                    } => Completion::Config(
                        stores
                            .config
                            .with_lock_wait(wait)
                            .update(revision, mutation),
                        label,
                    ),
                    SettingsAction::Mapping {
                        revision,
                        instance_ids,
                        change,
                    } => {
                        let store = stores.mappings.with_lock_wait(wait);
                        let count = instance_ids.len();
                        let status = match change {
                            MappingChange::Merge { label, manual } => {
                                let result = store.merge_instances(
                                    revision,
                                    None,
                                    Some(label.clone()),
                                    &instance_ids,
                                );
                                let operation = if manual {
                                    "Manual project merge"
                                } else {
                                    "Project merge"
                                };
                                let selected = if manual { " selected" } else { "" };
                                result
                                    .map(|_| {
                                        format!(
                                            "Merged {count}{selected} instances as {}",
                                            label.as_str()
                                        )
                                    })
                                    .map_err(|error| {
                                        format!(
                                            "{operation} failed ({})",
                                            io_error_category(&error)
                                        )
                                    })
                            }
                            MappingChange::Split => store
                                .split_instances(revision, &instance_ids)
                                .map(|_| format!("Split {count} mapped instance(s)"))
                                .map_err(|error| {
                                    format!("Project split failed ({})", io_error_category(&error))
                                }),
                        };
                        Completion::Mapping(status.unwrap_or_else(|message| message))
                    }
                    SettingsAction::Confirm(dialog) => {
                        let result = dialog.validate(
                            &stores.config.with_lock_wait(LockWait::Try),
                            stores.history.as_ref(),
                        );
                        Completion::Confirm(dialog, result)
                    }
                }
            }
        }
    }
}

impl SettingsConfirmation {
    fn validate(
        &self,
        config: &RemotesConfigStore,
        history: Option<&SourceHistoryStore>,
    ) -> Result<(), String> {
        if let Self::Purge(dialog) = self {
            let (sources, error) = load_remote_history_sources(history);
            if let Some(error) = error {
                return Err(format!(
                    "Source history unavailable ({error}); purge was not started"
                ));
            }
            return sources
                .iter()
                .any(|s| s.source_id() == &dialog.source_id && s.detached())
                .then_some(())
                .ok_or_else(|| "Source changed; purge was not started".to_owned());
        }
        let current = config.load().map_err(|error| {
            format!("Remote config unavailable ({})", io_error_category(&error))
        })?;
        match self {
            Self::Editor(editor) if current.config_revision() != editor.config_revision => {
                Err("Remote config changed; cancel and reopen this editor".to_owned())
            }
            Self::Editor(editor) => match editor.mode {
                RemoteEditorMode::Add if current.host(&editor.host_id).is_some() => {
                    Err("That host ID is already configured".to_owned())
                }
                RemoteEditorMode::Edit if current.host(&editor.host_id).is_none() => {
                    Err("This host was removed; cancel and reopen the editor".to_owned())
                }
                _ => Ok(()),
            },
            Self::Update(dialog)
                if current.config_revision() != dialog.config_revision
                    || current.host(&dialog.host_id).is_none() =>
            {
                Err("Remote config changed or unavailable; update was not started".to_owned())
            }
            Self::Remove(dialog)
                if current.config_revision() != dialog.config_revision
                    || current.host(&dialog.host_id).is_none() =>
            {
                Err("Remote config changed; remove was not started".to_owned())
            }
            _ => Ok(()),
        }
    }

    fn still_open(&self, app: &App) -> bool {
        match self {
            Self::Editor(dialog) => app.remote_editor.as_ref() == Some(dialog),
            Self::Update(dialog) => app.remote_update_dialog.as_ref() == Some(dialog),
            Self::Remove(dialog) => app.remote_remove_confirmation.as_ref() == Some(dialog),
            Self::Purge(dialog) => app.remote_purge_confirmation.as_ref() == Some(dialog),
        }
    }
}

// The UI sends a second request only after consuming the first completion.
// The FIFO handshake orders reads against writes even when the event loop is paused.
struct Worker {
    send: SyncSender<(u64, Request, Stores)>,
    receive: Receiver<(u64, Completion)>,
}

impl Worker {
    fn start(cancelled: Arc<AtomicBool>) -> io::Result<Self> {
        let (send, requests) = mpsc::sync_channel::<(u64, Request, Stores)>(1);
        let (results, receive) = mpsc::channel();
        thread::Builder::new()
            .name("tui-settings".into())
            .spawn(move || {
                while let Ok((id, request, stores)) = requests.recv() {
                    if cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    let completion = request.execute(stores, &cancelled);
                    if results.send((id, completion)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self { send, receive })
    }
}

struct Control {
    action: SettingsAction,
    context: ControlContext,
}
struct ControlContext {
    mapping: bool,
    remote_status: Option<RemoteActionStatus>,
    mapping_status: Option<String>,
    dialog_generation: u64,
}
enum Active {
    Remotes { obsolete: bool },
    Mappings,
    Control(ControlContext),
}

pub(super) struct CancelSettingsOnExit(Arc<AtomicBool>);

impl Drop for CancelSettingsOnExit {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub(super) struct SettingsIo {
    worker: Option<Worker>,
    cancelled: Arc<AtomicBool>,
    id: u64,
    active: Option<Active>,
    reconcile_config: bool,
    reconcile_mappings: bool,
    control: Option<Control>,
    remotes: Option<bool>,
    mappings: bool,
    last_read_was_mapping: bool,
    pub(super) mapping_retry_at: Option<Instant>,
    pub(super) dialog_generation: u64,
    pub(super) add_completion: Option<RemoteUiActionCompletion>,
    pub(super) add_selection: Option<(usize, View)>,
}

impl SettingsIo {
    pub(super) fn cancel_on_exit(&self) -> CancelSettingsOnExit {
        CancelSettingsOnExit(Arc::clone(&self.cancelled))
    }

    pub(super) fn busy(&self) -> bool {
        self.active.is_some()
    }
    pub(super) fn control_busy(&self) -> bool {
        self.control.is_some() || matches!(self.active, Some(Active::Control(_)))
    }
    pub(super) fn stop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.worker.take();
        self.control = None;
        self.active = None;
        self.remotes = None;
        self.mappings = false;
    }
}
impl Drop for SettingsIo {
    fn drop(&mut self) {
        self.stop();
    }
}

impl App {
    pub(super) fn reload_remote_sources(&mut self) {
        self.reload_remote_sources_with_history(false);
    }

    pub(super) fn reload_remote_sources_with_history(&mut self, force: bool) {
        if force && let Some(Active::Remotes { obsolete }) = self.settings_io.active.as_mut() {
            *obsolete = true;
        }
        self.settings_io.remotes = Some(force || self.settings_io.remotes.unwrap_or(false));
        self.start_settings_io();
    }

    pub(super) fn reload_project_mappings(&mut self) {
        self.settings_io.mappings = true;
        self.start_settings_io();
    }

    pub(super) fn retry_remote_config_if_due(&mut self, now: Instant) {
        if self
            .remote_config_retry_not_before
            .is_some_and(|deadline| deadline <= now)
        {
            self.remote_config_retry_not_before = None;
            self.reload_remote_sources();
        }
        if self
            .settings_io
            .mapping_retry_at
            .is_some_and(|deadline| deadline <= now)
        {
            self.settings_io.mapping_retry_at = None;
            self.reload_project_mappings();
        }
    }

    pub(super) fn submit_settings_action(&mut self, action: SettingsAction) {
        if self.settings_io.control_busy() {
            if matches!(action, SettingsAction::Mapping { .. }) {
                self.project_mappings.status =
                    Some("Another settings operation is still running".into());
            } else {
                self.remote_action_status = Some(RemoteActionStatus::Rejected(
                    "Another remote operation is still running".into(),
                ));
            }
            return;
        }
        let mapping = matches!(action, SettingsAction::Mapping { .. });
        if mapping && self.settings_io.reconcile_mappings {
            self.project_mappings.status =
                Some("Reloading project mappings before making further changes".into());
            self.reload_project_mappings();
            return;
        }
        if !mapping && self.settings_io.reconcile_config {
            self.remote_action_status = Some(RemoteActionStatus::Rejected(
                "Reloading remote config before making further changes".into(),
            ));
            self.reload_remote_sources();
            return;
        }
        self.settings_io.control = Some(Control {
            action,
            context: ControlContext {
                mapping,
                remote_status: self.remote_action_status.clone(),
                mapping_status: self.project_mappings.status.clone(),
                dialog_generation: self.settings_io.dialog_generation,
            },
        });
        self.start_settings_io();
    }

    fn start_settings_io(&mut self) {
        let io = &mut self.settings_io;
        if io.active.is_some() || io.cancelled.load(Ordering::Acquire) {
            return;
        }
        let (request, active) = if let Some(control) = io.control.take() {
            (
                Request::Action(control.action),
                Active::Control(control.context),
            )
        } else if io.mappings && (io.remotes.is_none() || !io.last_read_was_mapping) {
            io.mappings = false;
            io.last_read_was_mapping = true;
            (Request::Mappings, Active::Mappings)
        } else if let Some(force) = io.remotes.take() {
            io.last_read_was_mapping = false;
            let history = !self.history_initialization_pending
                && (force
                    || self.last_remote_source_metadata_reload.is_none_or(|last| {
                        last.elapsed() >= REMOTE_SOURCE_METADATA_REFRESH_INTERVAL
                    }));
            (
                Request::Remotes {
                    previous: self.remote_sources.config.clone(),
                    history,
                },
                Active::Remotes { obsolete: false },
            )
        } else {
            return;
        };
        let stores = Stores {
            config: self.remote_config_store.clone(),
            mappings: self.project_mapping_store.clone(),
            history: self.remote_source_history_store.clone(),
            health: self.remote_health_store.clone(),
            bandwidth: self.remote_bandwidth_store.clone(),
        };
        io.id = io.id.wrapping_add(1);
        io.active = Some(active);
        if io.worker.is_none() {
            io.worker = Worker::start(Arc::clone(&io.cancelled)).ok();
        }
        if io
            .worker
            .as_ref()
            .is_none_or(|worker| worker.send.try_send((io.id, request, stores)).is_err())
        {
            self.settings_io_disconnected();
        }
    }

    fn settings_io_disconnected(&mut self) {
        let io = &mut self.settings_io;
        let uncertain = matches!(io.active, Some(Active::Control(_)));
        let not_started = io.control.is_some();
        if let Some(Active::Control(context)) = &io.active {
            if context.mapping {
                io.reconcile_mappings = true;
            } else {
                io.reconcile_config = true;
            }
        }
        io.worker = None;
        io.active = None;
        io.control = None;
        io.remotes = Some(true);
        io.mappings = true;
        let status = if uncertain {
            "Settings worker stopped; checking changes on disk"
        } else if not_started {
            "Settings worker stopped; queued settings operation was not started"
        } else {
            "Settings worker stopped; refresh will retry"
        };
        self.remote_action_status = Some(RemoteActionStatus::Rejected(status.into()));
        self.project_mappings.error = Some(status.into());
        let now = Instant::now();
        self.remote_config_retry_not_before = now.checked_add(REMOTE_CONFIG_BUSY_RETRY);
        io.mapping_retry_at = self.remote_config_retry_not_before;
        self.finish_added_host(
            (self.selected_setting, self.view),
            Some("settings worker stopped".into()),
        );
    }

    pub(super) fn poll_settings_io(&mut self) -> bool {
        let Some(worker) = &self.settings_io.worker else {
            return false;
        };
        let (id, result) = match worker.receive.try_recv() {
            Ok(value) => value,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.settings_io_disconnected();
                return true;
            }
        };
        if id != self.settings_io.id {
            return false;
        }
        let active = self.settings_io.active.take();
        let changed = match (active, result) {
            (
                Some(Active::Remotes { obsolete: false }),
                Completion::Remotes {
                    state,
                    retry,
                    history,
                },
            ) => {
                let selection = (self.selected_setting, self.view);
                let config_error = state.config_error.clone();
                // A contended read carries the last validated config until its scheduled retry.
                let retry_config = retry && config_error.is_some() && state.config.is_some();
                if config_error.is_none() {
                    self.settings_io.reconcile_config = false;
                }
                let changed = self.apply_remote_sources(state, retry, history);
                let finished = !retry_config && self.finish_added_host(selection, config_error);
                changed || finished
            }
            (Some(Active::Mappings), Completion::Mappings(state, busy)) => {
                if state.error.is_none() {
                    self.settings_io.reconcile_mappings = false;
                }
                self.settings_io.mapping_retry_at =
                    busy.then(|| Instant::now() + REMOTE_CONFIG_BUSY_RETRY);
                self.apply_project_mappings(state)
            }
            (Some(Active::Control(context)), completion) => {
                self.apply_settings_control(context, completion);
                true
            }
            _ => false,
        };
        self.start_settings_io();
        changed
    }

    fn finish_added_host(
        &mut self,
        previous_selection: (usize, View),
        error: Option<String>,
    ) -> bool {
        let Some(mut completion) = self.settings_io.add_completion.take() else {
            return false;
        };
        let original = self.settings_io.add_selection.take();
        let index = self.remote_sources.config.as_ref().and_then(|config| {
            config
                .hosts()
                .iter()
                .position(|host| host.id() == completion.request.host_id)
        });
        if let Some(reason) = error.or_else(|| {
            index
                .is_none()
                .then(|| "host is no longer configured".into())
        }) {
            let warning = format!(
                "host was added but its current settings could not be confirmed ({reason})"
            );
            completion.result = Ok(RemoteUiActionOutcome::NeedsAttention(
                match completion.result {
                    Ok(RemoteUiActionOutcome::CompleteWithDetails(detail)) => {
                        format!("{detail}; {warning}")
                    }
                    _ => warning,
                },
            ));
        } else if let Some(index) = index
            && original == Some(previous_selection)
        {
            self.selected_setting = SettingItem::ALL.len() + index;
        }
        self.finish_remote_action(completion);
        true
    }

    fn apply_settings_control(&mut self, context: ControlContext, result: Completion) {
        match result {
            Completion::Config(result, label) => {
                let status = match result {
                    Ok(config) => {
                        self.remote_sources.config = Some(config);
                        self.remote_sources.config_error = None;
                        RemoteActionStatus::State(label)
                    }
                    Err(error) => RemoteActionStatus::Rejected(format!(
                        "Remote config update failed ({})",
                        io_error_category(&error)
                    )),
                };
                if self.remote_action_status == context.remote_status {
                    self.remote_action_status = Some(status);
                }
                self.reload_remote_sources();
            }
            Completion::Mapping(status) => {
                if self.project_mappings.status == context.mapping_status {
                    self.project_mappings.status = Some(status);
                }
                self.reload_project_mappings();
            }
            Completion::Confirm(dialog, result)
                if self.settings_io.dialog_generation == context.dialog_generation
                    && dialog.still_open(self) =>
            {
                if let Err(message) = result {
                    match dialog {
                        SettingsConfirmation::Editor(_) => {
                            if let Some(editor) = self.remote_editor.as_mut() {
                                editor.validation_error = Some(message);
                            }
                            self.reload_remote_sources();
                            return;
                        }
                        SettingsConfirmation::Update(_) => self.cancel_remote_update(),
                        SettingsConfirmation::Remove(_) => self.cancel_remote_remove_confirmation(),
                        SettingsConfirmation::Purge(_) => self.cancel_remote_purge_confirmation(),
                    }
                    self.remote_action_status = Some(RemoteActionStatus::Rejected(message));
                    self.reload_remote_sources_with_history(true);
                    return;
                }
                match dialog {
                    SettingsConfirmation::Editor(editor) => self.queue_validated_editor(editor),
                    SettingsConfirmation::Update(dialog) => self.queue_validated_update(dialog),
                    SettingsConfirmation::Remove(dialog) => {
                        self.cancel_remote_remove_confirmation();
                        self.queue_remote_action(
                            RemoteUiActionKind::Remove,
                            dialog.host_id,
                            dialog.config_revision,
                        );
                    }
                    SettingsConfirmation::Purge(dialog) => {
                        self.cancel_remote_purge_confirmation();
                        self.queue_remote_action(
                            RemoteUiActionKind::Purge,
                            dialog.source_id.to_string(),
                            self.remote_sources
                                .config
                                .as_ref()
                                .map_or(0, RemotesConfig::config_revision),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    #[cfg(test)]
    pub(super) fn settle_settings_io(&mut self) -> bool {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        let mut changed = false;
        while self.settings_io.busy() {
            changed |= self.poll_settings_io();
            assert!(
                Instant::now() < deadline,
                "settings worker failed to settle"
            );
            thread::yield_now();
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CollectConfig;
    use crate::tui::{Theme, initial_loading_result};
    use std::time::Duration;

    fn isolated_app(root: &std::path::Path) -> App {
        let mut app = App::new(
            initial_loading_result(&CollectConfig::default()),
            Theme::Dark,
        );
        app.remote_config_store = RemotesConfigStore::new(root.join("config/remotes.json"));
        app.project_mapping_store =
            ProjectMappingStore::new(root.join("config/project-mappings.json"));
        app.remote_health_store = None;
        app.remote_bandwidth_store = None;
        app.remote_sources.config = Some(app.remote_config_store.load_or_create().unwrap());
        app
    }

    #[test]
    fn settings_io_held_lock_cancel_has_no_late_write_or_unbounded_join() {
        let root = tempfile::tempdir().unwrap();
        let mut app = isolated_app(root.path());
        let store = app.remote_config_store.clone();
        let initial = store.load().unwrap();
        let lock = store.lock_exclusive_for_test().unwrap();
        app.toggle_remote_global();
        assert!(app.settings_io.control_busy());
        // Keep only the result receiver to observe worker shutdown while the
        // external lock remains held. The event loop drops cancellation first.
        let Worker { send, receive } = app.settings_io.worker.take().unwrap();
        drop(app.settings_io.cancel_on_exit());
        drop(send);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok((_, Completion::Config(Err(error), _)))
                    if error.kind() == io::ErrorKind::Interrupted => {}
                _ => panic!("worker did not stop cleanly behind the lock"),
            }
        }
        drop(lock);
        assert_eq!(store.load().unwrap(), initial);
    }

    #[test]
    fn settings_io_lost_commit_completion_reconciles_without_replaying() {
        let root = tempfile::tempdir().unwrap();
        let mut app = isolated_app(root.path());
        let initial = app.remote_sources.config.clone().unwrap();
        app.toggle_remote_global();
        let worker = app.settings_io.worker.as_mut().unwrap();
        let (_, Completion::Config(Ok(committed), _)) =
            worker.receive.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected durable commit")
        };
        assert_ne!(initial.config_revision(), committed.config_revision());
        // Lose the reply after publication, then let the real polling path
        // encounter a disconnected channel while the UI still owns the request.
        let (sender, disconnected) = mpsc::channel();
        drop(sender);
        worker.receive = disconnected;
        assert!(app.poll_settings_io());
        assert!(!app.settings_io.control_busy());
        assert!(app.settings_io.reconcile_config);
        app.toggle_remote_global();
        app.settle_settings_io();
        assert_eq!(app.remote_sources.config.as_ref(), Some(&committed));
        assert_eq!(app.remote_config_store.load().unwrap(), committed);
        assert!(!app.settings_io.reconcile_config);
    }

    #[test]
    fn settings_io_disconnect_rejects_an_undispatched_write_explicitly() {
        let root = tempfile::tempdir().unwrap();
        let mut app = isolated_app(root.path());
        let initial = app.remote_sources.config.clone().unwrap();
        app.reload_remote_sources();
        app.toggle_remote_global();
        assert!(app.settings_io.control.is_some());
        let (sender, disconnected) = mpsc::channel();
        drop(sender);
        app.settings_io.worker.as_mut().unwrap().receive = disconnected;
        assert!(app.poll_settings_io());
        assert!(!app.settings_io.control_busy());
        assert!(
            app.remote_action_status
                .as_ref()
                .unwrap()
                .message()
                .contains("was not started")
        );
        assert_eq!(app.remote_config_store.load().unwrap(), initial);
    }

    #[test]
    fn settings_io_panicked_worker_clears_busy_and_preserves_displayed_config() {
        let root = tempfile::tempdir().unwrap();
        let mut app = isolated_app(root.path());
        let initial = app.remote_sources.config.clone();
        let (send, requests) = mpsc::sync_channel(1);
        let (reply, receive) = mpsc::channel();
        app.settings_io.worker = Some(Worker { send, receive });
        let panicking_worker = thread::spawn(move || {
            let _reply = reply;
            let _request = requests.recv().unwrap();
            panic!("interrupted settings operation");
        });
        app.toggle_remote_global();
        assert!(panicking_worker.join().is_err());
        assert!(app.poll_settings_io());
        assert!(!app.settings_io.control_busy());
        assert_eq!(app.remote_sources.config, initial);
        assert!(app.settings_io.reconcile_config);
    }

    #[test]
    fn settings_io_coalesces_refreshes_and_discards_obsolete_results() {
        let root = tempfile::tempdir().unwrap();
        let mut app = isolated_app(root.path());
        app.reload_remote_sources();
        let original_id = app.settings_io.id;
        app.reload_remote_sources_with_history(true);
        for _ in 0..500 {
            app.reload_remote_sources();
            app.reload_project_mappings();
        }
        assert_eq!(app.settings_io.id, original_id);
        assert_eq!(app.settings_io.remotes, Some(true));
        assert!(app.settings_io.mappings);
        assert!(matches!(
            app.settings_io.active,
            Some(Active::Remotes { obsolete: true })
        ));
        app.settle_settings_io();
        assert_eq!(app.settings_io.id, original_id + 2);
        assert!(app.last_remote_source_metadata_reload.is_some());
    }
}
