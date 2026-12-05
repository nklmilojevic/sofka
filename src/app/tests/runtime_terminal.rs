use super::*;
use crossterm::event::{KeyEventKind, KeyEventState};

#[tokio::test]
async fn editor_return_redraws_the_whole_screen_without_a_cursor_reply() {
    use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
    use ratatui::buffer::Cell;
    use ratatui::layout::{Position, Size};
    use std::io;

    struct NoCursorReply(TestBackend);

    impl Backend for NoCursorReply {
        type Error = io::Error;

        fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            self.0.draw(content).unwrap();
            Ok(())
        }

        fn hide_cursor(&mut self) -> io::Result<()> {
            self.0.hide_cursor().unwrap();
            Ok(())
        }

        fn show_cursor(&mut self) -> io::Result<()> {
            self.0.show_cursor().unwrap();
            Ok(())
        }

        fn get_cursor_position(&mut self) -> io::Result<Position> {
            Err(io::Error::new(io::ErrorKind::TimedOut, "no cursor reply"))
        }

        fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
            self.0.set_cursor_position(position).unwrap();
            Ok(())
        }

        fn clear(&mut self) -> io::Result<()> {
            self.0.clear().unwrap();
            Ok(())
        }

        fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
            self.0.clear_region(clear_type).unwrap();
            Ok(())
        }

        fn size(&self) -> io::Result<Size> {
            Ok(self.0.size().unwrap())
        }

        fn window_size(&mut self) -> io::Result<WindowSize> {
            Ok(self.0.window_size().unwrap())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let (mut app, _rx) = app_with_pod();
    let mut terminal = ratatui::Terminal::new(NoCursorReply(TestBackend::new(100, 30))).unwrap();
    terminal
        .draw(|frame| crate::ui::draw(frame, &mut app))
        .unwrap();

    for (width, height) in [(100, 30), (80, 24)] {
        let path = open_table_yaml_editor(&mut app);
        terminal.backend_mut().0.resize(width, height);
        terminal.backend_mut().clear().unwrap();
        close_yaml_editor(&mut app, &path, "");
        assert_eq!(app.mode, Mode::Table);

        let mut expected = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
        expected
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();

        crate::terminal::reset_screen(&mut terminal).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert_eq!(terminal.backend().0.buffer(), expected.backend().buffer());
    }
}

#[tokio::test]
async fn repeat_key_events_scroll_the_table_through_handle_key() {
    let (mut app, _rx) = test_app();
    app.switch_kind("pods");
    for i in 0..5 {
        apply(
            &mut app,
            json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": format!("pod-{i}"), "namespace": "default"},
                "status": {"phase": "Running"}
            }),
        );
    }
    app.table_state.select(Some(0));
    let repeat_down = KeyEvent {
        code: KeyCode::Down,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Repeat,
        state: KeyEventState::NONE,
    };
    app.handle_key(repeat_down).unwrap();
    app.handle_key(repeat_down).unwrap();
    assert_eq!(app.table_state.selected(), Some(2));
}

#[tokio::test]
async fn altscroll_ss3_with_shift_scrolls_detail_without_closing_via_handle_key() {
    let (mut app, _rx) = test_app();
    app.mode = Mode::Detail;
    app.detail = Scrollable {
        lines: (0..30).map(|i| format!("line-{i}")).collect(),
        ..Default::default()
    };
    let mut repair = crate::altscroll::Repair::default();
    let seq = [
        press(KeyCode::Esc),
        KeyEvent::new(KeyCode::Char('O'), KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Char('B'), KeyModifiers::SHIFT),
    ];
    let mut emitted = Vec::new();
    for key in seq {
        emitted.extend(repair.push(key));
    }
    assert!(!repair.pending());
    assert_eq!(emitted.len(), 1);
    for key in emitted {
        app.handle_key(key).unwrap();
    }
    assert_eq!(app.mode, Mode::Detail, "split SS3 must not leak Esc");
    assert_eq!(app.detail.scroll, 1);
}

#[test]
fn synchronized_update_guard_ends_and_flushes_on_panic() {
    use ratatui::{Terminal, TerminalOptions, Viewport, backend::CrosstermBackend, layout::Rect};
    use std::cell::RefCell;
    use std::io;
    use std::rc::Rc;

    const BEGIN: &[u8] = b"\x1b[?2026h";
    const END: &[u8] = b"\x1b[?2026l";

    #[derive(Default)]
    struct Output {
        bytes: Vec<u8>,
        flushed: usize,
    }

    struct Writer(Rc<RefCell<Output>>);

    impl io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let mut out = self.0.borrow_mut();
            out.flushed = out.bytes.len();
            Ok(())
        }
    }

    let output = Rc::new(RefCell::new(Output::default()));
    let mut terminal = Terminal::with_options(
        CrosstermBackend::new(Writer(Rc::clone(&output))),
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, 80, 16)),
        },
    )
    .unwrap();

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = crate::ui::present_with(&mut terminal, |_frame| {
            panic!("simulated mid-frame render panic");
        });
    }));
    assert!(panicked.is_err());

    let out = output.borrow();
    assert!(out.bytes.starts_with(BEGIN), "{:?}", out.bytes);
    assert!(out.bytes.ends_with(END), "{:?}", out.bytes);
    assert_eq!(out.flushed, out.bytes.len());
}

#[test]
fn osc52_cap_and_clip_exe_platform_selection() {
    assert!(should_use_clip_exe(true, false, false));
    assert!(should_use_clip_exe(false, true, false));
    assert!(should_use_clip_exe(false, false, true));
    assert!(!should_use_clip_exe(false, false, false));

    let at_limit = "a".repeat(OSC52_MAX_BYTES);
    let seq = try_osc52_sequence(&at_limit).expect("exact limit must fit");
    assert_eq!(seq.len(), 100_000);
    assert!(seq.starts_with("\x1b]52;c;") && seq.ends_with('\x07'));

    let over_limit = "a".repeat(OSC52_MAX_BYTES + 1);
    assert!(try_osc52_sequence(&over_limit).is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn osc52_fallback_queues_for_main_loop_and_enforces_size_cap_via_handle_key() {
    const CHILD_ENV: &str = "SOFKA_OSC52_FALLBACK_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        let (mut app, mut rx) = test_app();
        app.mode = Mode::Detail;
        app.detail = Scrollable {
            lines: vec!["hello-osc52".into()].into(),
            ..Default::default()
        };
        app.handle_key(press(KeyCode::Char('c'))).unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("osc52 clipboard msg timeout")
            .unwrap();
        assert!(matches!(&msg, Msg::ClipboardCopied { copied: true, .. }));
        app.handle_msg(msg);
        assert_eq!(
            app.take_osc52().as_deref(),
            Some("\x1b]52;c;aGVsbG8tb3NjNTI=\x07")
        );
        assert_eq!(app.take_osc52(), None, "sequence is drained once");

        // Oversized payload is refused cleanly without queuing an OSC 52 write.
        app.detail = Scrollable {
            lines: vec!["x".repeat(OSC52_MAX_BYTES + 1)].into(),
            ..Default::default()
        };
        app.handle_key(press(KeyCode::Char('c'))).unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("oversized osc52 msg timeout")
            .unwrap();
        assert!(matches!(&msg, Msg::ClipboardCopied { copied: false, .. }));
        app.handle_msg(msg);
        assert!(app.flash_err);
        assert_eq!(app.take_osc52(), None);
        return;
    }

    let empty_bin = std::env::temp_dir().join(format!(
        "sofka-empty-path-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&empty_bin).unwrap();
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "app::tests::runtime_terminal::osc52_fallback_queues_for_main_loop_and_enforces_size_cap_via_handle_key",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env("PATH", &empty_bin)
        .env_remove("WSL_INTEROP")
        .env_remove("WSL_DISTRO_NAME")
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(15), output)
        .await
        .expect("child timeout")
        .unwrap();
    let _ = std::fs::remove_dir_all(&empty_bin);
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn copy_with_tool_timeout_kills_hanging_clipboard_tool() {
    let start = Instant::now();
    // Large payload (> pipe buffer) ensures even a blocked stdin write does not
    // hang past the timeout when the tool refuses to read stdin.
    let big = vec![b'a'; 256 * 1024];
    assert!(!copy_with_tool_timeout(
        "/bin/sh",
        &["-c", "sleep 30"],
        &big,
        Duration::from_millis(120),
    ));
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "hanging clipboard tool exceeded timeout: {:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn stale_clipboard_osc52_is_ignored_while_current_generation_is_queued() {
    let (mut app, _rx) = test_app();
    let stale = app.generation;
    app.bump_generation();

    let claim = app.claim_status("copying to clipboard…");
    app.handle_msg(Msg::ClipboardCopied {
        generation: stale,
        claim,
        copied: true,
        osc52: Some("\x1b]52;c;c3RhbGU=\x07".into()),
        success: "copied stale".into(),
        failure: "stale failed".into(),
    });
    assert_eq!(app.take_osc52(), None);

    let claim = app.claim_status("copying to clipboard…");
    app.handle_msg(Msg::ClipboardCopied {
        generation: app.generation,
        claim,
        copied: true,
        osc52: Some("\x1b]52;c;Y3VycmVudA==\x07".into()),
        success: "copied current".into(),
        failure: "current failed".into(),
    });
    assert_eq!(
        app.take_osc52().as_deref(),
        Some("\x1b]52;c;Y3VycmVudA==\x07")
    );
    assert_eq!(app.take_osc52(), None);
}

#[test]
fn browser_url_validation_and_encoding_handles_documented_templates_and_rejects_unsafe_inputs() {
    let kibana = "https://kibana.example.com/app/discover#/?_g=(time:(from:now-1h))&_a=(query:(language:kuery,query:'kubernetes.namespace:prod and kubernetes.pod.name:api-1'))";
    assert_eq!(
        prepare_browser_url(kibana).as_deref(),
        Some(
            "https://kibana.example.com/app/discover#/?_g=(time:(from:now-1h))&_a=(query:(language:kuery,query:'kubernetes.namespace:prod%20and%20kubernetes.pod.name:api-1'))"
        )
    );

    let literal_json = "https://logs.example.com/?q={\"ns\":\"web\"}&c=gke_my-project_asia-southeast1_main&k=pods&n=api%201&p=api%201&ct=app&ctx=prod&since=1h&x={unknown}";
    assert_eq!(
        prepare_browser_url(literal_json).as_deref(),
        Some(
            "https://logs.example.com/?q=%7B%22ns%22:%22web%22%7D&c=gke_my-project_asia-southeast1_main&k=pods&n=api%201&p=api%201&ct=app&ctx=prod&since=1h&x=%7Bunknown%7D"
        )
    );

    let grafana_logql = r#"https://grafana.example.com/explore?left={"datasource":"Loki","queries":[{"expr":"{namespace=\"prod\",pod=\"api-1\"} |= \"error\""}]}"#;
    let encoded_grafana =
        prepare_browser_url(grafana_logql).expect("grafana LogQL URL must be valid");
    assert!(
        !encoded_grafana.contains([' ', '"', '{', '}', '|', '\\', '[', ']']),
        "RFC 3986-disallowed chars must be percent-encoded: {encoded_grafana}"
    );
    assert!(
        encoded_grafana.contains("%7Bnamespace=%5C%22prod%5C%22"),
        "{encoded_grafana}"
    );
    assert!(
        encoded_grafana.contains("%20%7C=%20%5C%22error%5C%22"),
        "{encoded_grafana}"
    );

    for good in [
        "https://logs.example.com/?ns=prod&pod=api-1",
        "http://localhost:9428/select/logsql/query?query=foo",
        "https://[::1]:8443/explore",
        "https://console.cloud.google.com/logs/query;query=resource.type%3D%22k8s_container%22;duration=PT1H?project=my-project",
    ] {
        assert_eq!(
            prepare_browser_url(good).as_deref(),
            Some(good),
            "expected valid unchanged URL: {good}"
        );
    }

    for bad in [
        "",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/html,<script>alert(1)</script>",
        "ftp://example.com/file",
        "-a /Applications/Calculator.app",
        "http://",
        "https:///etc/passwd",
        "http://-bad.example.com/",
        "https://user:pass@example.com/",
        "https://example.com:99999/",
        "https://example.com:+80/",
        "https://example.com:/",
        "https://[::1]:+80/",
        "https://[:::]/explore",
        "https://[::1]extra/",
        "https://example.com/\nfoo",
        "https://example.com/\rfoo",
        "https://example.com/\x1b[31m",
        "https://example.com/?q=abc\u{202e}def",
        "https://example.com/?q=abc\u{202a}def",
        "https://example.com/?q=abc\u{2066}def",
        "https://example.com/?q=abc\u{2069}def",
    ] {
        assert!(!valid_browser_url(bad), "expected rejected: {bad}");
    }
}

#[tokio::test]
async fn log_link_key_opens_documented_templates_encoded_through_handle_key() {
    let cases = [
        (
            "https://kibana.example.com/app/discover#/?_g=(time:(from:now-{lookback}))&_a=(query:(language:kuery,query:'kubernetes.namespace:{namespace} and kubernetes.pod.name:{pod}'))",
            "https://kibana.example.com/app/discover#/?_g=(time:(from:now-1h))&_a=(query:(language:kuery,query:'kubernetes.namespace:prod%20and%20kubernetes.pod.name:api-1'))",
        ),
        (
            "https://logs.example.com/?q={\"ns\":\"{namespace}\"}&p={pod}&x={unknown}",
            "https://logs.example.com/?q=%7B%22ns%22:%22prod%22%7D&p=api-1&x=%7Bunknown%7D",
        ),
        (
            "https://grafana.example.com/explore?expr={namespace=\"{namespace}\",pod=\"{pod}\"} |= \"error\"",
            "https://grafana.example.com/explore?expr=%7Bnamespace=%22prod%22,pod=%22api-1%22%7D%20%7C=%20%22error%22",
        ),
    ];

    for (template, expected) in cases {
        let (mut app, _rx) = test_app();
        app.log_link = Some(crate::providers::LogLink::Template {
            url: template.into(),
            lookback: "1h".into(),
        });
        app.log_provider_configured = true;
        app.switch_kind("pods");
        apply(
            &mut app,
            json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": "api-1", "namespace": "prod"},
                "spec": {"containers": [{"name": "app"}]}
            }),
        );
        app.table_state.select(Some(0));
        app.handle_key(press(KeyCode::Char('L'))).unwrap();
        assert!(
            !app.flash_err,
            "template failed: {template} -> {}",
            app.flash
        );
        assert_eq!(app.opened_links, vec![expected.to_string()]);
    }
}

#[tokio::test]
async fn log_link_key_rejects_unsafe_urls_through_handle_key() {
    for template in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "https://logs.example.com:+80/?pod={pod}",
        "https://[:::]/explore?pod={pod}",
        "https://logs.example.com/?pod={pod}\u{202e}",
        "https://logs.example.com/\x1b[31m?pod={pod}",
    ] {
        let (mut app, _rx) = test_app();
        app.log_link = Some(crate::providers::LogLink::Template {
            url: template.into(),
            lookback: "1h".into(),
        });
        app.log_provider_configured = true;
        app.switch_kind("pods");
        apply(
            &mut app,
            json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": "api-1", "namespace": "prod"},
                "spec": {"containers": [{"name": "app"}]}
            }),
        );
        app.table_state.select(Some(0));
        app.handle_key(press(KeyCode::Char('L'))).unwrap();
        assert!(
            app.opened_links.is_empty(),
            "unsafe URL must not open: {template}"
        );
        assert!(app.flash_err, "unsafe URL must warn: {template}");
        assert!(app.flash.contains("invalid log link URL"), "{}", app.flash);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn decoded_secret_edit_refuses_symlink_swap_through_handle_key() {
    use std::os::unix::fs::symlink;

    let (mut app, mut rx) = test_app();
    app.switch_kind("secrets");
    let secret = json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {"name": "creds", "namespace": "default", "resourceVersion": "7"},
        "data": {"key": "dmFsdWU="}
    });
    apply(&mut app, secret.clone());
    app.table_state.select(Some(0));
    app.handle_key(press(KeyCode::Char('x'))).unwrap();
    assert_eq!(app.mode, Mode::Detail);

    // Deliver the fresh Secret returned by `e` (SecretEditFetch) directly,
    // after triggering `e` via handle_key.
    app.handle_key(press(KeyCode::Char('e'))).unwrap();
    let _ = rx.try_recv();
    let fresh: DynamicObject = serde_json::from_value(secret).unwrap();
    app.edit_decoded_secret(fresh);
    let Some(Suspend::Shell(argv)) = app.pending.take() else {
        panic!("expected editor shell suspend, flash={}", app.flash);
    };
    let edit_path = std::path::PathBuf::from(argv.last().unwrap());
    let outside = std::env::temp_dir().join(format!(
        "sofka-secret-outside-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&outside, "stringData:\n  key: stolen\n").unwrap();
    std::fs::remove_file(&edit_path).unwrap();
    symlink(&outside, &edit_path).unwrap();

    app.after_suspend();
    assert_eq!(
        app.mode,
        Mode::Detail,
        "symlink must not open confirm dialog"
    );
    assert!(app.flash_err);
    assert!(app.flash.contains("secret not changed"), "{}", app.flash);
    let _ = std::fs::remove_file(&outside);
}

#[tokio::test]
async fn config_edit_palette_command_rejects_non_regular_file_via_handle_key() {
    let dir = std::env::temp_dir().join(format!(
        "sofka-config-edit-key-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("config.toml")).unwrap();

    let (mut app, _rx) = test_app();
    app.config = crate::config::ConfigLoader::from_dir(Some(dir.clone()));

    app.handle_key(press(KeyCode::Char(':'))).unwrap();
    for ch in "config edit base".chars() {
        app.handle_key(press(KeyCode::Char(ch))).unwrap();
    }
    app.handle_key(press(KeyCode::Enter)).unwrap();

    assert!(app.pending.is_none());
    assert!(app.flash_err);
    assert!(
        app.flash.contains("not a regular file"),
        "unexpected flash: {}",
        app.flash
    );
    let _ = std::fs::remove_dir_all(&dir);
}
