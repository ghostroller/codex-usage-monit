use super::*;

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
    fn panels(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
        terminal
            .draw(|frame| {
                let mut hitboxes = SettingsControlsHitbox::default();
                render_remote_sources_settings(frame, Rect::new(0, 0, 100, 12), app, &mut hitboxes);
                render_project_mapping_settings(
                    frame,
                    Rect::new(0, 12, 100, 12),
                    app,
                    &mut hitboxes,
                );
                render_remote_sync_health(frame, Rect::new(0, 24, 100, 8), app);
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

    let mut app = interaction_test_app(0, 0);
    let loading = panels(&mut app);
    assert_eq!(loading.matches("Loading remote sources").count(), 2);
    assert!(loading.contains("Loading project mappings"));
    assert!(!loading.contains("Automatic sync: Off"));

    app.remote_sources.config = Some(RemotesConfig::default());
    app.last_remote_source_metadata_reload = Some(Instant::now());
    app.project_mappings.mappings = Some(ProjectMappings::default());
    let empty = panels(&mut app);
    assert!(empty.contains("No configured or retained remote sources"));
    assert!(empty.contains("No configured remote sources"));
    assert!(empty.contains("No project instances or explicit logical mappings"));

    app.remote_sources.config_error = Some("local-state/config-denied".into());
    app.project_mappings.error = Some("local-state/mapping-denied".into());
    let failed = panels(&mut app);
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
