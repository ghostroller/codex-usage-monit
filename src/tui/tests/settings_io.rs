use super::*;

#[test]
fn history_source_choices_follow_successful_metadata_reloads() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = interaction_test_app(0, 0);
    install_remote_sources_fixture(&mut app, directory.path(), UtcTimestamp::now());
    let id: NodeId = "node-22222222222222222222222222222222".parse().unwrap();
    let selection = HistorySourceSelection::Remote(id.clone());
    assert!(!app.history_source_choices().contains(&selection));
    let mut detached = SourceMetadata::new(id.clone(), SourceKind::Ssh, "archived lab").unwrap();
    detached.set_detached(true);
    detached.set_include_in_aggregates(false);
    let history_store = SourceHistoryStore::new(
        directory.path().join("source-history"),
        "0123456789abcdef".parse().unwrap(),
    );
    history_store.save_source_metadata(&detached).unwrap();
    app.remote_source_history_store = Some(history_store.clone());
    app.reload_remote_sources_with_history(true);
    app.settle_settings_io();
    assert_eq!(app.remote_sources.history_sources, vec![detached]);
    assert!(app.history_source_choices().contains(&selection));
    assert_eq!(app.history_source_label(&selection), "SSH archived lab");

    app.remote_source_history_store = None;
    app.reload_remote_sources_with_history(true);
    app.settle_settings_io();
    assert!(app.remote_sources.history_error.is_some());
    assert!(app.history_source_choices().contains(&selection));
    assert_eq!(app.history_source_label(&selection), "SSH archived lab");

    history_store
        .update_source_metadata(&id, |source| source.set_display_label("retired lab"))
        .unwrap();
    app.remote_source_history_store = Some(history_store);
    app.reload_remote_sources_with_history(true);
    app.settle_settings_io();
    assert!(app.remote_sources.history_error.is_none());
    assert_eq!(app.history_source_label(&selection), "SSH retired lab");

    // After a purge, only a persisted exact selection keeps the unavailable
    // source in the cycle. Cycling away must drop it from subsequent choices.
    app.request_history_source(selection.clone());
    let mut purged = app.remote_sources.clone();
    purged.history_sources.clear();
    assert!(app.apply_remote_sources(purged, false, true));
    assert!(app.history_source_choices().contains(&selection));
    app.cycle_history_source();
    assert!(!app.history_source_choices().contains(&selection));
}

fn settings_and_health_panels(app: &mut App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(180, 64)).unwrap();
    terminal
        .draw(|frame| {
            let mut hitboxes = SettingsControlsHitbox::default();
            render_remote_sources_settings(frame, Rect::new(0, 0, 180, 14), app, &mut hitboxes);
            render_project_mapping_settings(frame, Rect::new(0, 14, 180, 18), app, &mut hitboxes);
            render_remote_sync_health(frame, Rect::new(0, 32, 180, 32), app);
        })
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[test]
fn settings_io_each_store_recovers_after_unlock_and_renders_its_new_value() {
    for (relative, expected) in [
        ("remote-sync-health-v3/health.lock", "new-host"),
        ("remote-bandwidth-v1/ledger.lock", "budget rolling=2345 B"),
        ("config/project-mappings.lock", "recovered-mapping"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut app = interaction_test_app(0, 0);
        let now = UtcTimestamp::now();
        let (_, health) = install_remote_sources_fixture(&mut app, root.path(), now);
        let mappings = install_project_mapping_fixture(&mut app, root.path());
        match relative {
            "remote-sync-health-v3/health.lock" => {
                health
                    .record_failure(
                        "new-host",
                        None,
                        now,
                        RemoteSyncErrorCategory::Transport,
                        None,
                    )
                    .unwrap();
            }
            "remote-bandwidth-v1/ledger.lock" => record_remote_bandwidth(&app, "lab", now, 2345),
            _ => {
                mappings
                    .resolve_or_create(
                        mappings.load().unwrap().revision(),
                        project_mapping_observation_without_git('3', '3', "recovered-mapping"),
                    )
                    .unwrap();
            }
        }
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.path().join(relative))
            .unwrap();
        lock.lock().unwrap();
        app.reload_remote_sources();
        app.reload_project_mappings();
        app.settle_settings_io();
        let retry = if relative.starts_with("config/") {
            assert!(app.project_mappings.error.is_some());
            assert!(app.remote_config_retry_not_before.is_none());
            app.settings_io.mapping_retry_at.unwrap()
        } else {
            assert!(app.settings_io.mapping_retry_at.is_none());
            if relative.starts_with("remote-sync-health") {
                assert!(app.remote_sources.health_error.is_some());
            } else {
                assert!(
                    app.remote_sources
                        .bandwidth
                        .iter()
                        .all(|host| host.error.is_some())
                );
            }
            app.remote_config_retry_not_before.unwrap()
        };
        assert!(!settings_and_health_panels(&mut app).contains(expected));
        drop(lock);
        app.retry_remote_config_if_due(retry);
        app.settle_settings_io();
        assert!(app.remote_config_retry_not_before.is_none());
        assert!(app.settings_io.mapping_retry_at.is_none());
        let rendered = settings_and_health_panels(&mut app);
        assert!(
            rendered.contains(expected),
            "{relative}: missing {expected} in {rendered}"
        );
    }
}

#[test]
fn settings_io_config_mutation_captures_revision_and_reloads_on_conflict() {
    let root = tempfile::tempdir().unwrap();
    let mut app = interaction_test_app(0, 0);
    let store = install_empty_remote_sources_fixture(&mut app, root.path());
    let revision = app
        .remote_sources
        .config
        .as_ref()
        .unwrap()
        .config_revision();
    let external = store
        .update(
            revision,
            RemotesConfigMutation::add_host("other", "other-box"),
        )
        .unwrap();
    app.toggle_remote_global();
    app.settle_settings_io();

    assert_eq!(store.load().unwrap(), external);
    assert_eq!(app.remote_sources.config.as_ref(), Some(&external));
    assert!(
        matches!(app.remote_action_status, Some(RemoteActionStatus::Rejected(ref status)) if status.contains("busy"))
    );
}

#[test]
fn settings_io_refresh_and_editor_validation_preserve_intervening_input() {
    let root = tempfile::tempdir().unwrap();
    let mut app = interaction_test_app(0, 0);
    install_empty_remote_sources_fixture(&mut app, root.path());
    app.view = View::Settings;
    app.begin_remote_add();
    let editor = app.remote_editor.as_mut().unwrap();
    editor.host_id = "dev".to_owned();
    editor.ssh_host = "old-box".to_owned();
    app.reload_remote_sources();
    app.submit_remote_editor();
    // Even a validation that already finished on the worker has not been
    // consumed. A subsequent edit must not launch the old target or close it.
    app.remote_editor.as_mut().unwrap().ssh_host = "new-box".to_owned();
    app.project_mapping_offset = 3;
    app.remote_action_status = Some(RemoteActionStatus::State("newer notice".into()));
    app.settle_settings_io();
    assert!(app.pending_remote_action.is_none());
    assert_eq!(app.remote_editor.unwrap().ssh_host, "new-box");
    assert_eq!(app.project_mapping_offset, 3);
    assert_eq!(app.remote_action_status.unwrap().message(), "newer notice");
}

#[test]
fn settings_io_panels_distinguish_loading_empty_and_failed_reads() {
    let mut app = interaction_test_app(0, 0);
    let loading = settings_and_health_panels(&mut app);
    assert_eq!(loading.matches("Loading remote sources").count(), 2);
    assert!(loading.contains("Loading project mappings"));
    assert!(!loading.contains("Automatic sync: Off"));

    app.remote_sources.config = Some(RemotesConfig::default());
    app.last_remote_source_metadata_reload = Some(Instant::now());
    app.project_mappings.mappings = Some(ProjectMappings::default());
    let empty = settings_and_health_panels(&mut app);
    assert!(empty.contains("No configured or retained remote sources"));
    assert!(empty.contains("No configured remote sources"));
    assert!(empty.contains("No project instances or explicit logical mappings"));

    app.remote_sources.config_error = Some("local-state/config-denied".into());
    app.project_mappings.error = Some("local-state/mapping-denied".into());
    let failed = settings_and_health_panels(&mut app);
    assert_eq!(failed.matches("local-state/config-denied").count(), 2);
    assert!(failed.contains("local-state/mapping-denied"));
    assert!(!failed.contains("No configured"));
    assert!(!failed.contains("No project instances"));
}

#[test]
fn settings_io_add_success_publishes_actionable_selection_with_the_notice() {
    for change_selection in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mut app = interaction_test_app(0, 0);
        let (store, _) = install_remote_sources_fixture(&mut app, root.path(), UtcTimestamp::now());
        app.view = View::Settings;
        app.selected_setting = SettingItem::ALL.len();
        let revision = store.load().unwrap().config_revision();
        app.queue_remote_action(
            RemoteUiActionKind::Add {
                ssh_host: "new-box".into(),
                agent_executable: DEFAULT_REMOTE_AGENT_EXECUTABLE.into(),
                redact_content: true,
            },
            "new-host".into(),
            revision,
        );
        let request = app.remote_action_running.clone().unwrap();
        store
            .update(
                revision,
                RemotesConfigMutation::add_host("new-host", "new-box"),
            )
            .unwrap();
        if change_selection {
            app.selected_setting += 1;
        }
        app.apply_remote_action_completion(RemoteUiActionCompletion {
            request,
            result: Ok(RemoteUiActionOutcome::Complete),
        });
        assert!(
            app.remote_action_status
                .as_ref()
                .unwrap()
                .message()
                .contains("started")
        );
        assert!(app.remote_action_running.is_some());
        app.settle_settings_io();
        assert_eq!(
            app.remote_action_status.as_ref().unwrap().message(),
            "Remote add completed for new-host"
        );
        let expected = if change_selection { "lab" } else { "new-host" };
        assert_eq!(app.selected_remote_host_id().as_deref(), Some(expected));
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| render(frame, &mut app)).unwrap();
        assert!(
            app.settings_controls_hitbox
                .as_ref()
                .unwrap()
                .remote_test_enabled
        );
        assert!(!handle_key_event(&mut app, key_event(KeyCode::Char('C'))));
        let test = app
            .pending_remote_action
            .as_ref()
            .expect("first keystroke after the notice must work");
        assert_eq!(test.kind, RemoteUiActionKind::Test);
        assert_eq!(test.host_id, expected);
    }
}
