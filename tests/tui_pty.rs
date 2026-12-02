#![cfg(any(unix, windows))]

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, NativePtySystem, PtySize, PtySystem};

const START_SIZE: PtySize = PtySize {
    rows: 24,
    cols: 120,
    pixel_width: 0,
    pixel_height: 0,
};

struct PtySession {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    output: Receiver<Vec<u8>>,
    parser: vt100::Parser,
    cursor_query_progress: usize,
    _temp: tempfile::TempDir,
}

impl PtySession {
    fn spawn() -> Self {
        Self::spawn_with_mock_ssh(false)
    }

    fn spawn_with_mock_ssh(mock_ssh: bool) -> Self {
        Self::spawn_in(tempfile::tempdir().unwrap(), mock_ssh)
    }

    fn spawn_in(temp: tempfile::TempDir, mock_ssh: bool) -> Self {
        // NativePtySystem uses ConPTY on Windows, so the same interaction
        // contract is exercised by all three platform verification jobs.
        let system = NativePtySystem::default();
        let pair = system.openpty(START_SIZE).unwrap();
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_codex-usage-monit"));
        let fixture_home = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("codex-home")
            .join("normal");
        command.args([
            "--codex-home",
            fixture_home.to_str().unwrap(),
            "--days",
            "3650",
            "--offline",
            "--no-rollout-cache",
        ]);
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env_remove("NO_COLOR");
        command.env("CODEX_USAGE_MONIT_STATE_DIR", temp.path().join("state"));
        command.env("CODEX_USAGE_MONIT_CONFIG_DIR", temp.path().join("config"));
        command.env("CODEX_USAGE_MONIT_CACHE_DIR", temp.path().join("cache"));
        #[cfg(windows)]
        if mock_ssh {
            command.args(["--log-level", "debug"]);
            // A real native process that rejects SSH arguments and writes to
            // stderr. Never start OpenSSH or contact any host in this test.
            let bin = temp.path().join("mock-ssh");
            std::fs::create_dir(&bin).unwrap();
            let system_root = std::env::var_os("SystemRoot").unwrap();
            std::fs::copy(
                PathBuf::from(system_root).join("System32/where.exe"),
                bin.join("ssh.exe"),
            )
            .unwrap();
            command.env("PATH", bin);
        }
        #[cfg(not(windows))]
        let _ = mock_ssh;
        let child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().unwrap();
        let writer = pair.master.take_writer().unwrap();
        let (sender, output) = mpsc::channel();
        thread::spawn(move || {
            let mut buffer = [0_u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if sender.send(buffer[..read].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            master: pair.master,
            child,
            writer,
            output,
            parser: vt100::Parser::new(START_SIZE.rows, START_SIZE.cols, 0),
            cursor_query_progress: 0,
            _temp: temp,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).unwrap();
        self.writer.flush().unwrap();
    }

    fn process_output(&mut self, bytes: &[u8]) {
        const CURSOR_POSITION_QUERY: &[u8] = b"\x1b[6n";
        for byte in bytes {
            self.parser.process(std::slice::from_ref(byte));
            if *byte == CURSOR_POSITION_QUERY[self.cursor_query_progress] {
                self.cursor_query_progress += 1;
                if self.cursor_query_progress == CURSOR_POSITION_QUERY.len() {
                    self.cursor_query_progress = 0;
                    // The backend queries cursor position during terminal
                    // initialization. vt100 parses output but does not send
                    // device replies, so emulate the terminal's response.
                    let (row, column) = self.parser.screen().cursor_position();
                    self.send(format!("\x1b[{};{}R", row + 1, column + 1).as_bytes());
                }
            } else {
                self.cursor_query_progress = usize::from(*byte == CURSOR_POSITION_QUERY[0]);
            }
        }
    }

    fn click(&mut self, column: u16, row: u16) {
        let column = column + 1;
        let row = row + 1;
        self.send(format!("\u{1b}[<0;{column};{row}M\u{1b}[<0;{column};{row}m").as_bytes());
    }

    fn resize(&mut self, columns: u16, rows: u16) {
        while let Ok(bytes) = self.output.try_recv() {
            self.process_output(&bytes);
        }
        let size = PtySize {
            rows,
            cols: columns,
            pixel_width: 0,
            pixel_height: 0,
        };
        self.master.resize(size).unwrap();
        self.parser.screen_mut().set_size(rows, columns);
    }

    fn wait_for_new_output(
        &mut self,
        description: &str,
        predicate: impl Fn(&vt100::Screen) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let now = Instant::now();
            if now >= deadline {
                panic!(
                    "timed out waiting for {description}\nterminal:\n{}",
                    self.parser.screen().contents()
                );
            }
            match self
                .output
                .recv_timeout((deadline - now).min(Duration::from_millis(100)))
            {
                Ok(bytes) => {
                    self.process_output(&bytes);
                    if predicate(self.parser.screen()) {
                        return;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!(
                        "PTY closed while waiting for {description}\nterminal:\n{}",
                        self.parser.screen().contents()
                    );
                }
            }
        }
    }

    fn wait_for(&mut self, description: &str, predicate: impl Fn(&vt100::Screen) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if predicate(self.parser.screen()) {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                panic!(
                    "timed out waiting for {description}\nterminal:\n{}",
                    self.parser.screen().contents()
                );
            }
            match self
                .output
                .recv_timeout((deadline - now).min(Duration::from_millis(100)))
            {
                Ok(bytes) => self.process_output(&bytes),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!(
                        "PTY closed while waiting for {description}\nterminal:\n{}",
                        self.parser.screen().contents()
                    );
                }
            }
        }
    }

    fn wait_for_exit(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "TUI exited with {status:?}");
                return;
            }
            assert!(Instant::now() < deadline, "TUI did not exit after q");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    fn signal_and_wait_for_exit(&mut self, signal: libc::c_int) -> Vec<u8> {
        let process_id = self
            .child
            .process_id()
            .expect("PTY child should have a pid");
        // SAFETY: this targets the live child process created by this session.
        let result = unsafe { libc::kill(process_id as libc::pid_t, signal) };
        assert_eq!(result, 0, "failed to signal PTY child");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut output = Vec::new();
        loop {
            while let Ok(bytes) = self.output.try_recv() {
                output.extend_from_slice(&bytes);
                self.process_output(&bytes);
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "signal-aware TUI exited with {status:?}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "TUI did not exit after signal {signal}"
            );
            match self.output.recv_timeout(Duration::from_millis(20)) {
                Ok(bytes) => {
                    output.extend_from_slice(&bytes);
                    self.process_output(&bytes);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {}
            }
        }
        let drain_deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match self.output.recv_timeout(Duration::from_millis(50)) {
                Ok(bytes) => {
                    output.extend_from_slice(&bytes);
                    self.process_output(&bytes);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < drain_deadline => {}
                Err(mpsc::RecvTimeoutError::Timeout) => break,
            }
        }
        output
    }

    fn top_row(&self) -> String {
        top_row(self.parser.screen())
    }

    fn label_is_bold(&self, label: &str) -> bool {
        label_is_bold(self.parser.screen(), label)
    }
}

#[cfg(windows)]
#[test]
fn remote_setup_errors_are_visible_in_the_real_windows_tui() {
    let mut session = PtySession::spawn_with_mock_ssh(true);
    session.wait_for("initial screen", |screen| {
        // Source setup is available while the deferred history scan is still
        // running. This test needs the navigation controls, not task data.
        label_is_bold(screen, "Overview") && screen.contents().contains("Settings")
    });
    session.send(b"4");
    session.wait_for("enabled new remote control", |screen| {
        // The empty config starts with automatic sync disabled. Its loaded value
        // distinguishes a clickable control from the placeholder in the first frame.
        let contents = screen.contents();
        contents.contains("Automatic sync: Off") && contents.contains("[N]New")
    });
    let (row, column) = session
        .parser
        .screen()
        .rows(0, START_SIZE.cols)
        .enumerate()
        .find_map(|(row, line)| {
            line.find("[N]New")
                .map(|index| (row as u16, line[..index].chars().count() as u16))
        })
        .expect("new remote control is visible");
    session.click(column + 1, row);
    session.wait_for("new remote editor", |screen| {
        screen.contents().contains("Agent exe:")
    });
    session.send(b"mock-host\tmock-host\r");
    session.wait_for("saved remote", |screen| {
        screen.contents().contains("completed for mock-host")
    });
    session.send(b"C");
    session.wait_for("SSH failure details", |screen| {
        screen.contents().contains("system SSH exited")
    });
    let log_directory = session._temp.path().join("state/logs");
    let logs = std::fs::read_dir(&log_directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(logs.len(), 1, "default TUI log should be created once");
    // Verify persistence during the live ConPTY session, before shutdown.
    let contents = std::fs::read_to_string(&logs[0]).unwrap();
    let rows = contents
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    let failure = rows
        .iter()
        .find(|row| row["event"] == "remote.test" && row["level"] == "error")
        .expect("remote failure must be logged");
    assert!(
        failure["message"]
            .as_str()
            .unwrap()
            .contains("system SSH exited")
    );
    assert!(failure["operationId"].is_string());
    assert_eq!(failure["kind"], "operation");
    assert_eq!(failure["status"], "failed");
    assert_ne!(failure["sourceId"], "mock-host");
    for event in ["tui.initializing", "tui.ready"] {
        assert!(
            rows.iter()
                .any(|row| row["event"] == event && row["kind"] == "lifecycle")
        );
    }
    assert!(!rows.iter().any(|row| row["event"] == "remote.history"));
    session.send(b"3");
    session.wait_for("diagnostic details", |screen| {
        label_is_bold(screen, "Other") && screen.contents().contains("system SSH exited")
    });
    session.send(b"q");
    session.wait_for_exit();
}

impl Drop for PtySession {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
    }
}

fn top_row(screen: &vt100::Screen) -> String {
    let (_, columns) = screen.size();
    screen.rows(0, columns).next().unwrap_or_default()
}

fn label_is_bold(screen: &vt100::Screen, label: &str) -> bool {
    let row = top_row(screen);
    let Some(column) = row.find(label) else {
        return false;
    };
    screen.cell(0, column as u16).is_some_and(vt100::Cell::bold)
}

fn line_contains(screen: &vt100::Screen, label: &str, value: &str) -> bool {
    screen
        .contents()
        .lines()
        .any(|line| line.contains(label) && line.contains(value))
}

#[test]
fn restored_settings_handles_navigation_and_quit_while_store_is_locked() {
    use codex_usage_monit::project_mapping::ProjectMappingStore;
    use codex_usage_monit::remote_bandwidth_budget::RemoteBandwidthBudgetStore;
    use codex_usage_monit::remote_sync_health::{RemoteSyncErrorCategory, RemoteSyncHealthStore};
    use codex_usage_monit::remotes_config::RemotesConfigStore;
    use codex_usage_monit::time::UtcTimestamp;
    use codex_usage_monit::ui_state::{UiState, UiStateStore, UiView};

    for relative in [
        "state/remote-sync-health-v3/health.lock",
        "state/remote-bandwidth-v1/ledger.lock",
        "config/remotes.lock",
        "config/project-mappings.lock",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let config = temp.path().join("config");
        let now = UtcTimestamp::now();
        RemoteSyncHealthStore::new(state.clone())
            .record_failure(
                "fixture",
                None,
                now,
                RemoteSyncErrorCategory::Transport,
                None,
            )
            .unwrap();
        RemoteBandwidthBudgetStore::new(state.clone())
            .usage("fixture", None, now)
            .unwrap()
            .unwrap();
        RemotesConfigStore::new(config.join("remotes.json"))
            .load_or_create()
            .unwrap();
        ProjectMappingStore::new(config.join("project-mappings.json"))
            .load_or_create()
            .unwrap();
        assert!(
            UiStateStore::new(state.join("tui-state.json"))
                .save(&UiState {
                    view: UiView::Settings,
                    ..UiState::default()
                })
                .unwrap()
        );

        // This harness owns the real store lock before the separate TUI
        // process starts, and releases it only after that process has exited.
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(temp.path().join(relative))
            .unwrap();
        holder.lock().unwrap();
        let mut session = PtySession::spawn_in(temp, false);
        session.wait_for(
            &format!("restored Settings while holding {relative}"),
            |screen| label_is_bold(screen, "Settings"),
        );
        session.send(b"1");
        session.wait_for(&format!("navigation while holding {relative}"), |screen| {
            label_is_bold(screen, "Overview")
        });
        session.send(b"q");
        session.wait_for_exit();
        drop(holder);
    }
}

#[test]
fn native_tui_renders_durable_health_bandwidth_and_mappings_after_each_unlock() {
    use codex_usage_monit::project_mapping::{
        ProjectMappingStore, ProjectObservation, SourceObservedProject,
    };
    use codex_usage_monit::remote_bandwidth_budget::{
        RemoteBandwidthAdmission, RemoteBandwidthBudgetStore, RemoteBandwidthTransferKind,
    };
    use codex_usage_monit::remote_sync_health::{RemoteSyncErrorCategory, RemoteSyncHealthStore};
    use codex_usage_monit::remotes_config::{RemotesConfigMutation, RemotesConfigStore};
    use codex_usage_monit::time::UtcTimestamp;

    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let config = temp.path().join("config");
    let now = UtcTimestamp::now();
    let remotes = RemotesConfigStore::new(config.join("remotes.json"));
    let mut txn = remotes.begin_transaction().unwrap();
    txn.apply(RemotesConfigMutation::add_host("fixture", "fixture-box"))
        .unwrap();
    remotes.commit(txn).unwrap();
    RemoteSyncHealthStore::new(state.clone())
        .record_failure(
            "fixture",
            None,
            now,
            RemoteSyncErrorCategory::Transport,
            None,
        )
        .unwrap();
    let budget = RemoteBandwidthBudgetStore::new(state.clone());
    let RemoteBandwidthAdmission::Granted(reservation) = budget
        .begin_attempt(
            "fixture",
            None,
            now,
            RemoteBandwidthTransferKind::ManualOverride,
            2345,
        )
        .unwrap()
    else {
        panic!("fresh fixture bandwidth budget was paused")
    };
    budget.complete_attempt(&reservation, now, 2345).unwrap();
    let mappings = ProjectMappingStore::new(config.join("project-mappings.json"));
    let revision = mappings.load_or_create().unwrap().revision();
    let observation = ProjectObservation::new(SourceObservedProject::new(
        "node-11111111111111111111111111111111".parse().unwrap(),
        format!("opk-hmac-sha256-v1-{}", "1".repeat(64))
            .parse()
            .unwrap(),
    ))
    .with_display_label(Some("recovered-mapping".parse().unwrap()));
    mappings.resolve_or_create(revision, observation).unwrap();

    let hold = |path| {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        file.lock().unwrap();
        file
    };
    let health_lock = hold(state.join("remote-sync-health-v3/health.lock"));
    let budget_lock = hold(state.join("remote-bandwidth-v1/ledger.lock"));
    let mapping_lock = hold(config.join("project-mappings.lock"));
    let mut session = PtySession::spawn_in(temp, false);
    session.wait_for("initial Overview", |screen| {
        label_is_bold(screen, "Overview")
    });
    session.send(b"3");
    session.wait_for(
        "keyboard switch to Other while stores are locked",
        |screen| label_is_bold(screen, "Other"),
    );
    session.resize(160, 42);
    session.wait_for("health and bandwidth pending while locked", |screen| {
        let text = screen.contents();
        label_is_bold(screen, "Other")
            && text.contains("fixture")
            && text.contains("result=never")
            && text.contains("budget rolling=unavailable")
    });
    drop(health_lock);
    session.wait_for("saved health after unlocking only health", |screen| {
        let text = screen.contents();
        text.contains("result=failure")
            && text.contains("error=transport")
            && text.contains("budget rolling=unavailable")
    });
    drop(budget_lock);
    session.wait_for("saved bandwidth after unlocking bandwidth", |screen| {
        screen.contents().contains("budget rolling=2345 B")
    });
    session.send(b"4");
    session.wait_for("mapping read while its lock is held", |screen| {
        label_is_bold(screen, "Settings") && screen.contents().contains("local-state/busy")
    });
    drop(mapping_lock);
    session.wait_for("saved mapping after unlocking mappings", |screen| {
        screen.contents().contains("recovered-mapping")
    });
    session.send(b"q");
    session.wait_for_exit();
}

#[cfg(target_os = "linux")]
#[test]
fn resize_and_navigation_key_are_both_processed_without_additional_input() {
    let mut session = PtySession::spawn();
    session.wait_for("initial Overview", |screen| {
        label_is_bold(screen, "Overview")
    });
    for _ in 0..4 {
        for (columns, rows, key, tab) in [(160, 42, b'3', "Other"), (120, 24, b'1', "Overview")] {
            // Both events can reach the same kernel poll. Sending an extra
            // key here would wake a stranded key and hide the regression.
            session.resize(columns, rows);
            session.send(&[key]);
            session.wait_for(tab, |screen| label_is_bold(screen, tab));
        }
    }
    session.send(b"q");
    session.wait_for_exit();
}

#[test]
fn real_tui_pty_handles_keyboard_mouse_search_resize_and_exit() {
    let mut session = PtySession::spawn();
    session.wait_for("initial fixture session", |screen| {
        screen.contents().contains("codex-usage-monit | desktop")
    });
    session.wait_for("selected Overview tab", |screen| {
        label_is_bold(screen, "Overview") || label_is_bold(screen, "Ovw")
    });
    // The default logger is the first writer on a fresh installation. Loading
    // fixture rows alone also succeeds in the degraded legacy fallback, so
    // require source-aware initialization rather than merely a visible TUI.
    let state = session._temp.path().join("state");
    assert!(state.join("logs").is_dir());
    codex_usage_monit::source_identity::SourceIdentityStore::at_path(
        state.join("source-identity.json"),
    )
    .load()
    .expect("default logging must not disable private source-aware history");
    assert!(!session.label_is_bold("Other"));

    session.send(b"3");
    session.wait_for("keyboard switch to Other", |screen| {
        label_is_bold(screen, "Other")
    });

    session.send(b"4");
    session.wait_for("keyboard switch to Settings", |screen| {
        (label_is_bold(screen, "Settings") || label_is_bold(screen, "Set"))
            && screen.contents().contains("Table columns")
            && screen.contents().contains("EST Longx")
    });
    session.wait_for("API equivalent column enabled", |screen| {
        line_contains(screen, "API equivalent", "On")
    });

    session.send(b"a");
    session.wait_for("API equivalent column disabled", |screen| {
        line_contains(screen, "API equivalent", "Off")
    });
    session.send(b"a");
    session.wait_for("API equivalent column restored", |screen| {
        line_contains(screen, "API equivalent", "On")
    });

    session.send(b"?");
    session.wait_for("version information via keyboard", |screen| {
        let contents = screen.contents();
        contents.contains(&format!("Version: {}", env!("CARGO_PKG_VERSION")))
            && contents.contains("Release notes")
            && contents.contains("[←]Back")
    });
    session.send(b"q");
    session.wait_for("version popup closes without quitting", |screen| {
        !screen.contents().contains("Release notes")
            && line_contains(screen, "API equivalent", "On")
    });

    session.send(b"1");
    session.wait_for("keyboard switch back to Overview", |screen| {
        label_is_bold(screen, "Overview") || label_is_bold(screen, "Ovw")
    });

    session.send(b"/2");
    session.wait_for("search editor to consume 2", |screen| {
        screen.contents().contains("Filter:2")
    });
    assert!(
        !session.label_is_bold("Other"),
        "2 must be consumed by the search editor"
    );
    session.send(&[0x1b]);
    session.wait_for("search cancellation", |screen| {
        !screen.contents().contains("Filter:2")
    });

    let other_column = session.top_row().find("Other").unwrap() as u16;
    session.click(other_column + 2, 0);
    session.wait_for("mouse switch to Other", |screen| {
        label_is_bold(screen, "Other")
    });

    session.click(2, 0);
    session.wait_for("mouse switch back to Overview", |screen| {
        label_is_bold(screen, "Overview") || label_is_bold(screen, "Ovw")
    });

    session.resize(60, 24);
    session.wait_for_new_output("compact controls after resize", |screen| {
        let contents = screen.contents();
        let mut lines = contents.lines();
        let header = lines.next().unwrap_or_default();
        let controls = lines.next().unwrap_or_default();
        screen.size() == (24, 60)
            && header.contains("1 Ovw")
            && header.contains("4 Set")
            && [header, controls]
                .iter()
                .any(|row| row.contains("[V]") && row.contains("[M]"))
    });

    session.send(b"4");
    session.wait_for("compact keyboard switch to Settings", |screen| {
        label_is_bold(screen, "Set") && screen.contents().contains("API equivalent")
    });

    // ConPTY can join wrapped rows in contents(); mouse coordinates need the
    // physical screen rows even when a border reaches the last column.
    let screen = session.parser.screen();
    let (column, row) = screen
        .rows(0, screen.size().1)
        .enumerate()
        .find_map(|(row, text)| {
            text.find("[?]Version info").map(|index| {
                (
                    unicode_width::UnicodeWidthStr::width(&text[..index]) as u16,
                    row as u16,
                )
            })
        })
        .expect("compact Settings must show the version information control");
    session.click(column + 14, row);
    session.wait_for(
        "compact version information via full-label click",
        |screen| {
            screen.contents().contains("Release notes") && screen.contents().contains("[←]Back")
        },
    );
    session.send(b"\x1b[D");
    session.wait_for("compact version popup returns to Settings", |screen| {
        !screen.contents().contains("Release notes") && screen.contents().contains("API equivalent")
    });

    session.send(b"q");
    session.wait_for_exit();
}

#[cfg(unix)]
#[test]
fn termination_signals_restore_terminal_modes_before_exiting() {
    for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        let mut session = PtySession::spawn();
        session.wait_for("initial fixture session", |screen| {
            screen.contents().contains("codex-usage-monit | desktop")
        });

        let output = session.signal_and_wait_for_exit(signal);
        let output = String::from_utf8_lossy(&output);
        assert!(
            output.contains("\u{1b}[?1006l"),
            "mouse capture stayed enabled after signal {signal}"
        );
        assert!(
            output.contains("\u{1b}[?1049l"),
            "alternate screen stayed enabled after signal {signal}"
        );
        assert!(
            output.contains("\u{1b}[?25h"),
            "cursor stayed hidden after signal {signal}"
        );
    }
}
