use super::*;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::app::{App, Mode, Suspend};
use crate::config::Plugin;
use crate::k8s::Cluster;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

const CHILD_TEST: &str = "terminal::tests::terminal_plugin_child";
const COMMAND_TEST: &str = "terminal::tests::terminal_plugin_command";
const CASE_ENV: &str = "SOFKA_TERMINAL_TEST_CASE";
const AUTH_TEST: &str = "terminal::tests::exec_auth_child";
const SHELL_TEST: &str = "terminal::tests::job_control_shell";
const STOP_TEST: &str = "terminal::tests::job_control_child";

struct Session {
    child: Child,
    master: Option<File>,
    /// Output read past the last marker, which the next `expect` starts from:
    /// a child can print two markers in one write.
    unread: Vec<u8>,
}

impl Session {
    fn start(case: &str) -> Self {
        Self::start_test(CHILD_TEST, case, &[])
    }

    fn start_test(test: &str, case: &str, env: &[(&str, &std::path::Path)]) -> Self {
        let mut master = -1;
        let mut slave = -1;
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty writes two file descriptors to valid pointers.
        // Null name and termios pointers request the default terminal setup.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &raw mut size,
                )
            },
            0
        );
        // SAFETY: Each descriptor is valid and receives one owner.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        // SAFETY: F_SETFD accepts FD_CLOEXEC for these valid descriptors.
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            assert_ne!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                -1
            );
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", test, "--nocapture"])
            .env(CASE_ENV, case)
            .envs(env.iter().copied())
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // SAFETY: The child only calls signal-safe system functions before exec.
        // Its new session confines terminal signals to this test and its child.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                let limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::setrlimit(libc::RLIMIT_CORE, &limit) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Self {
            child: command.spawn().unwrap(),
            master: Some(master),
            unread: Vec::new(),
        }
    }

    /// Wait for `marker` and return the output before it.
    fn expect(&mut self, marker: &str) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut output = std::mem::take(&mut self.unread);
        if self.consume(&mut output, marker) {
            return output;
        }
        while Instant::now() < deadline {
            let mut fd = libc::pollfd {
                fd: self.master.as_ref().unwrap().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll receives one valid pollfd and a bounded timeout.
            let ready = unsafe { libc::poll(&mut fd, 1, 100) };
            if ready > 0 {
                let mut buffer = [0; 4096];
                match self.master.as_mut().unwrap().read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => output.extend_from_slice(&buffer[..n]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
                if self.consume(&mut output, marker) {
                    return output;
                }
            }
        }
        panic!("missing {marker}: {}", String::from_utf8_lossy(&output));
    }

    /// Whether `output` holds `marker`. What follows it is kept for later,
    /// and `output` keeps what precedes it.
    fn consume(&mut self, output: &mut Vec<u8>, marker: &str) -> bool {
        let Some(at) = output
            .windows(marker.len())
            .position(|window| window == marker.as_bytes())
        else {
            return false;
        };
        self.unread = output.split_off(at + marker.len());
        output.truncate(at);
        true
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.as_mut().unwrap().write_all(bytes).unwrap();
    }

    fn finish(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "test process failed: {status}");
                return;
            }
            let mut fd = libc::pollfd {
                fd: self.master.as_ref().unwrap().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll receives one valid pollfd. Drain the final output
            // so that terminal cleanup can finish on macOS.
            if unsafe { libc::poll(&mut fd, 1, 10) } > 0 {
                let _ = self.master.as_mut().unwrap().read(&mut [0; 4096]);
            }
        }
        panic!("test process did not exit");
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.master.take());
        // SAFETY: The test process owns this separate process group. Also stop
        // any command left in the group if an assertion fails.
        unsafe {
            libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL);
        }
        let _ = self.child.wait();
    }
}

#[test]
fn terminal_plugin_restores_tui_after_exit_interrupt_quit_and_spawn_error() {
    for case in [
        "exit",
        "failure",
        "descendant",
        "interrupt",
        "quit",
        "missing",
    ] {
        let mut session = Session::start(case);
        for _ in 0..2 {
            session.expect("TUI_READY");
            session.send(b"\x1bg");
            if case != "missing" {
                session.expect("PLUGIN_READY");
                session.send(match case {
                    "interrupt" => b"\x03",
                    "quit" => b"\x1c",
                    _ => b"done\n",
                });
            }
            session.expect("TUI_RESUMED");
            session.send(b"?");
            session.expect("INPUT_OK");
            session.send(b"\x1b");
        }
        session.expect("ALL_DONE");
        session.finish();
    }
}

fn read_key() -> KeyEvent {
    loop {
        assert!(crossterm::event::poll(Duration::from_secs(10)).unwrap());
        if let Event::Key(key) = crossterm::event::read().unwrap() {
            return key;
        }
    }
}

#[test]
fn terminal_plugin_command() {
    let Ok(case) = std::env::var(CASE_ENV) else {
        return;
    };
    // Check the dispositions after exec, before the parent can send a signal.
    for signal in [libc::SIGINT, libc::SIGQUIT] {
        assert_eq!(signal_action(signal).unwrap().sa_sigaction, libc::SIG_DFL);
    }
    println!("PLUGIN_READY");
    io::stdout().flush().unwrap();
    if matches!(case.as_str(), "exit" | "failure" | "descendant") {
        let mut answer = String::new();
        io::stdin().read_line(&mut answer).unwrap();
        assert_eq!(answer.trim_end(), "done");
        if case == "descendant" {
            let _child = Command::new("sleep")
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            eprintln!("descendant still has stderr open");
            std::process::exit(7);
        }
        if case == "failure" {
            eprintln!("exec: \"sh\": executable file not found in $PATH");
            std::process::exit(7);
        }
    } else {
        std::thread::sleep(Duration::from_secs(30));
        panic!("terminal interrupt did not stop the command");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_plugin_child() {
    let Ok(case) = std::env::var(CASE_ENV) else {
        return;
    };
    let (tx, _rx) = tokio::sync::mpsc::channel(32);
    let mut app = App::new(Cluster::fake(), tx);
    app.plugins = vec![Plugin {
        key: "alt-g".into(),
        name: "terminal-test".into(),
        command: if case == "missing" {
            "/sofka-test-command-does-not-exist".into()
        } else {
            std::env::current_exe().unwrap().to_str().unwrap().into()
        },
        args: vec!["--exact".into(), COMMAND_TEST.into(), "--nocapture".into()],
        target: Some("context".into()),
        mutating: Some(false),
        output: Some("terminal".into()),
        ..Default::default()
    }];
    let mut terminal = ratatui::init();
    let mut termination = Termination::new().unwrap();
    let before = [
        signal_action(libc::SIGINT).unwrap(),
        signal_action(libc::SIGQUIT).unwrap(),
    ];
    for captured in [false, true] {
        if captured {
            crossterm::execute!(io::stdout(), EnableMouseCapture).unwrap();
        }
        println!("TUI_READY");
        let key = read_key();
        assert_eq!(key, KeyEvent::new(KeyCode::Char('g'), KeyModifiers::ALT));
        app.handle_key(key).unwrap();
        let Some(Suspend::Shell(argv)) = app.pending.take() else {
            panic!("plugin did not queue a terminal command: {}", app.flash);
        };
        let result = suspend_and_run(&mut terminal, &argv, captured, &mut termination).await;
        assert_eq!(result.is_err(), case != "exit");
        if case == "failure" {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("executable file not found"), "{error}");
            assert!(error.contains("7"), "{error}");
        }
        app.after_suspend();
        assert!(crossterm::terminal::is_raw_mode_enabled().unwrap());
        for (signal, previous) in [libc::SIGINT, libc::SIGQUIT].into_iter().zip(&before) {
            let restored = signal_action(signal).unwrap();
            assert_eq!(restored.sa_sigaction, previous.sa_sigaction);
            // The kernel can add internal flags when an action is restored.
            let flags = libc::SA_RESTART
                | libc::SA_SIGINFO
                | libc::SA_NODEFER
                | libc::SA_RESETHAND
                | libc::SA_ONSTACK;
            assert_eq!(restored.sa_flags & flags, previous.sa_flags & flags);
            for member in [libc::SIGINT, libc::SIGQUIT] {
                // SAFETY: Both masks came from successful sigaction queries.
                unsafe {
                    assert_eq!(
                        libc::sigismember(&restored.sa_mask, member),
                        libc::sigismember(&previous.sa_mask, member),
                    );
                }
            }
        }
        println!("TUI_RESUMED");
        app.handle_key(read_key()).unwrap();
        assert_eq!(app.mode, Mode::Help);
        assert!(!app.should_quit);
        println!("INPUT_OK");
        app.handle_key(read_key()).unwrap();
        assert_eq!(app.mode, Mode::Table);
    }
    crossterm::execute!(io::stdout(), DisableMouseCapture).unwrap();
    ratatui::restore();
    println!("ALL_DONE");
}

#[tokio::test]
async fn stderr_drain_keeps_ready_tail_after_deadline() {
    let final_error = b"exec: \"sh\": executable file not found in $PATH\n";
    let mut bytes = vec![b'x'; ERROR_LIMIT * 4];
    bytes.extend_from_slice(final_error);
    let mut reader = bytes.as_slice();
    let mut tail = Vec::new();
    let mut output = Vec::new();
    drain_stderr(
        &mut reader,
        &mut tail,
        &mut output,
        tokio::time::Instant::now(),
    )
    .await;
    assert_eq!(output, bytes);
    assert_eq!(tail.len(), ERROR_LIMIT);
    assert!(tail.ends_with(final_error));
}

#[tokio::test]
async fn stderr_drain_stops_for_idle_or_continuously_writing_descendants() {
    let (mut reader, _held_open) = tokio::io::duplex(4096);
    let mut tail = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(1),
        drain_stderr(
            &mut reader,
            &mut tail,
            &mut io::sink(),
            tokio::time::Instant::now(),
        ),
    )
    .await
    .unwrap();
    assert!(tail.is_empty());
    let mut reader = tokio::io::repeat(b'x');
    let mut output = Vec::new();
    drain_stderr(
        &mut reader,
        &mut tail,
        &mut output,
        tokio::time::Instant::now(),
    )
    .await;
    assert_eq!(output.len(), 1024 * 1024);
    assert_eq!(tail.len(), ERROR_LIMIT);
}

/// The exec plugin the auth test runs: it prompts on the terminal like the
/// AWS CLI does for an MFA code, and caches the code it accepts.
const AUTH_PLUGIN: &str = r#"printf "Enter MFA code: " >/dev/tty; read code </dev/tty || exit 1; [ "$code" = 123456 ] || { echo "wrong code" >&2; exit 1; }; printf "%s" "$code" > "$CACHE"; printf "{\"apiVersion\":\"client.authentication.k8s.io/v1beta1\",\"kind\":\"ExecCredential\",\"status\":{\"token\":\"t\"}}""#;

/// Accepting the offer a watch error makes suspends the TUI, runs the exec
/// plugin on the real terminal where it reads the code, and restores the TUI
/// whether the plugin succeeds, rejects the code, or is interrupted.
#[test]
fn exec_auth_runs_the_plugin_on_the_terminal_and_restores_the_tui() {
    for case in ["ok", "wrong", "interrupt"] {
        let dir = std::env::temp_dir().join(format!("sofka-auth-{case}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let kubeconfig = dir.join("kubeconfig");
        let config = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Config",
            "current-context": "test",
            "contexts": [{"name": "test", "context": {"cluster": "test", "user": "mfa"}}],
            "clusters": [{"name": "test", "cluster": {"server": "https://127.0.0.1:1"}}],
            "users": [{"name": "mfa", "user": {"exec": {
                "apiVersion": "client.authentication.k8s.io/v1beta1",
                "command": "sh",
                "args": ["-c", AUTH_PLUGIN],
                "env": [{"name": "CACHE", "value": dir.join("cache")}]
            }}}]
        });
        std::fs::write(&kubeconfig, serde_yaml::to_string(&config).unwrap()).unwrap();
        let mut session = Session::start_test(AUTH_TEST, case, &[("KUBECONFIG", &kubeconfig)]);
        session.expect("TUI_READY");
        session.send(b"y");
        session.expect("Enter MFA code");
        session.send(match case {
            "ok" => b"123456\n",
            "wrong" => b"000000\n",
            _ => b"\x03",
        });
        session.expect("TUI_RESUMED");
        session.send(b"?");
        session.expect("INPUT_OK");
        session.expect("ALL_DONE");
        session.finish();
        let cache = std::fs::read_to_string(dir.join("cache")).ok();
        assert_eq!(
            cache.as_deref(),
            (case == "ok").then_some("123456"),
            "{case}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_auth_child() {
    let Ok(case) = std::env::var(CASE_ENV) else {
        return;
    };
    let (tx, _rx) = tokio::sync::mpsc::channel(32);
    let mut app = App::new(Cluster::fake(), tx);
    app.switch_kind("pods");
    let mut terminal = ratatui::init();
    let mut termination = Termination::new().unwrap();
    let before = [
        signal_action(libc::SIGINT).unwrap(),
        signal_action(libc::SIGQUIT).unwrap(),
    ];
    let generation = app.generation;
    app.handle_msg(crate::store::Msg::WatchError {
        generation: app.generation,
        error: "MFA code required".into(),
        failure: crate::store::WatchFailure::NeedsInput,
    });
    assert_eq!(app.mode, Mode::Confirm);
    println!("TUI_READY");
    app.handle_key(read_key()).unwrap();
    let Some(Suspend::Authenticate { context, switch }) = app.pending.take() else {
        panic!("accepting did not queue authentication: {}", app.flash);
    };
    authenticate(
        &mut terminal,
        &mut app,
        context,
        switch,
        false,
        &mut termination,
    )
    .await;

    assert!(crossterm::terminal::is_raw_mode_enabled().unwrap());
    for (signal, previous) in [libc::SIGINT, libc::SIGQUIT].into_iter().zip(&before) {
        assert_eq!(
            signal_action(signal).unwrap().sa_sigaction,
            previous.sa_sigaction
        );
    }
    assert_eq!(app.mode, Mode::Table);
    match case.as_str() {
        "ok" => {
            assert_eq!(app.flash, "authenticated");
            assert!(app.generation > generation, "watch not restarted");
        }
        "wrong" => assert!(
            app.flash.contains("authentication failed") && app.flash.contains("exit status: 1"),
            "{}",
            app.flash
        ),
        _ => assert!(
            app.flash.contains("authentication failed") && app.flash.contains("signal"),
            "{}",
            app.flash
        ),
    }
    println!("TUI_RESUMED");
    app.handle_key(read_key()).unwrap();
    assert_eq!(app.mode, Mode::Help);
    println!("INPUT_OK");
    ratatui::restore();
    println!("ALL_DONE");
}

/// Whether the terminal on stdin echoes and reads lines, as a shell leaves it.
fn cooked() -> bool {
    // SAFETY: tcgetattr writes the settings of the valid stdin descriptor.
    let mut settings: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(0, &mut settings) }, 0);
    settings.c_lflag & (libc::ICANON | libc::ECHO) == (libc::ICANON | libc::ECHO)
}

/// A bound `suspend` key releases the terminal and stops the TUI so the
/// shell's job control sees it stop; `fg` brings the TUI back with its
/// terminal modes, with and without mouse capture. The second stop is resumed
/// with `bg` first: the TUI leaves the shell's terminal alone until `fg`, also
/// when its stdout is not the terminal.
#[test]
fn job_control_suspend_stops_and_resumes_the_tui() {
    for case in ["tty", "redirected"] {
        let tty = case == "tty";
        let mut session = Session::start_test(SHELL_TEST, case, &[]);
        for captured in [false, true] {
            session.expect("TUI_READY");
            session.send(b"\x1a");
            if tty && captured {
                session.expect("\x1b[?1000l");
            }
            if tty {
                session.expect("\x1b[?1049l");
            }
            session.expect("JOB_STOPPED");
            if captured {
                let background = session.expect("JOB_BACKGROUND");
                assert!(
                    !background.contains(&0x1b),
                    "{case}: the background job wrote to the terminal: {}",
                    String::from_utf8_lossy(&background)
                );
            }
            if tty {
                session.expect("\x1b[?1049h");
            }
            if tty && captured {
                session.expect("\x1b[?1000h");
            }
            session.expect("TUI_RESUMED");
            session.send(b"?");
            session.expect("INPUT_OK");
            session.send(b"\x1b");
        }
        session.expect("ALL_DONE");
        session.finish();
    }
}

/// A minimal job-control shell: it runs the TUI as the foreground job in its
/// own process group, and on a stop takes the terminal back and checks it.
/// It resumes the first stop the way `fg` does. It resumes the second with
/// `bg`, checks that the job keeps running without taking the terminal, then
/// hands it the terminal without a `SIGCONT`, as bash's `fg` does for a running
/// job. The TUI cannot be the session leader the harness starts: that group
/// has no parent in the session, and the kernel discards `SIGTSTP` sent to such
/// an orphaned group. The `redirected` case sends the TUI's stdout elsewhere.
#[test]
fn job_control_shell() {
    let Ok(case) = std::env::var(CASE_ENV) else {
        return;
    };
    // SAFETY: Ignoring SIGTTOU lets this background shell set the foreground
    // group, as interactive shells do.
    unsafe { libc::signal(libc::SIGTTOU, libc::SIG_IGN) };
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", STOP_TEST, "--nocapture"])
        .env(CASE_ENV, &case);
    if case == "redirected" {
        command.stdout(Stdio::null());
    }
    // SAFETY: The child only calls signal-safe functions before exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGTTOU, libc::SIG_DFL);
            if libc::setpgid(0, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let job = command.spawn().unwrap().id() as libc::pid_t;
    // SAFETY: Both calls take plain integers. The parent sets the group too,
    // so the terminal never goes to a group that does not exist yet.
    unsafe {
        libc::setpgid(job, job);
        assert_eq!(libc::tcsetpgrp(0, job), 0);
    }
    let mut stops = 0;
    loop {
        let mut status = 0;
        // SAFETY: waitpid writes the status of this shell's own child.
        assert_eq!(
            unsafe { libc::waitpid(job, &mut status, libc::WUNTRACED) },
            job
        );
        if libc::WIFSTOPPED(status) {
            assert_eq!(libc::WSTOPSIG(status), libc::SIGTSTP);
            stops += 1;
            // SAFETY: These calls take plain integers for this session.
            unsafe { assert_eq!(libc::tcsetpgrp(0, libc::getpgrp()), 0) };
            assert!(cooked(), "the stopped TUI kept the terminal in raw mode");
            println!("JOB_STOPPED");
            io::stdout().flush().unwrap();
            if stops == 1 {
                // SAFETY: As above; SIGCONT resumes the stopped job's group.
                unsafe {
                    assert_eq!(libc::tcsetpgrp(0, job), 0);
                    assert_eq!(libc::kill(-job, libc::SIGCONT), 0);
                }
                continue;
            }
            // SAFETY: As above.
            unsafe { assert_eq!(libc::kill(-job, libc::SIGCONT), 0) };
            std::thread::sleep(Duration::from_millis(500));
            // SAFETY: A background job that touches the terminal stops with
            // SIGTTOU, which waitpid would report here.
            assert_eq!(
                unsafe { libc::waitpid(job, &mut status, libc::WNOHANG | libc::WUNTRACED) },
                0,
                "the background job stopped or exited: {status}"
            );
            assert!(cooked(), "the background job changed the terminal");
            // SAFETY: Plain integers for this session.
            unsafe { assert_eq!(libc::tcgetpgrp(0), libc::getpgrp()) };
            println!("JOB_BACKGROUND");
            io::stdout().flush().unwrap();
            // SAFETY: As above.
            unsafe { assert_eq!(libc::tcsetpgrp(0, job), 0) };
            continue;
        }
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "TUI failed: {status}"
        );
        break;
    }
    // SAFETY: Take the terminal back from the finished job.
    unsafe { assert_eq!(libc::tcsetpgrp(0, libc::getpgrp()), 0) };
    assert_eq!(stops, 2);
    println!("ALL_DONE");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_control_child() {
    if std::env::var(CASE_ENV).is_err() {
        return;
    }
    // Markers go to stderr, which stays on the terminal when stdout does not.
    let (tx, _rx) = tokio::sync::mpsc::channel(32);
    let mut app = App::new(Cluster::fake(), tx);
    let config: crate::config::Config =
        toml::from_str("[keys.global]\nsuspend = 'ctrl-z'\n[keys.table]\nfaults = 'Z'\n[keys.logs]\nlog_warnings = 'Z'\n[keys.events]\nfaults = 'Z'").unwrap();
    app.keymap = crate::keymap::Keymap::compile(&config.keys).unwrap();
    let mut terminal = ratatui::init();
    let mut termination = Termination::new().unwrap();
    let before = [
        signal_action(libc::SIGINT).unwrap(),
        signal_action(libc::SIGQUIT).unwrap(),
    ];
    for captured in [false, true] {
        if captured {
            crossterm::execute!(io::stdout(), EnableMouseCapture).unwrap();
        }
        eprintln!("TUI_READY");
        let key = read_key();
        assert_eq!(
            key,
            KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)
        );
        app.handle_key(key).unwrap();
        let Some(Suspend::Stop) = app.pending.take() else {
            panic!("suspend did not queue a stop: {}", app.flash);
        };
        assert_eq!(
            stop(&mut terminal, captured, &mut termination)
                .await
                .unwrap(),
            StopOutcome::Resumed
        );
        assert!(!cooked(), "the resumed TUI is not in raw mode");
        for (signal, previous) in [libc::SIGINT, libc::SIGQUIT].into_iter().zip(&before) {
            assert_eq!(
                signal_action(signal).unwrap().sa_sigaction,
                previous.sa_sigaction
            );
        }
        eprintln!("TUI_RESUMED");
        app.handle_key(read_key()).unwrap();
        assert_eq!(app.mode, Mode::Help);
        eprintln!("INPUT_OK");
        app.handle_key(read_key()).unwrap();
        assert_eq!(app.mode, Mode::Table);
    }
    crossterm::execute!(io::stdout(), DisableMouseCapture).unwrap();
    ratatui::restore();
}

const SIGINT_CHILD: &str = "terminal::tests::external_sigint_child";

#[test]
fn external_sigint_resolves_termination() {
    let mut session = Session::start_test(SIGINT_CHILD, "sigint", &[]);
    session.expect("WAITING_SIGINT");
    // SAFETY: Send SIGINT only to this test's isolated child process.
    assert_eq!(
        unsafe { libc::kill(session.child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    session.expect("SIGINT_HANDLED");
    session.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_sigint_child() {
    if std::env::var(CASE_ENV).as_deref() != Ok("sigint") {
        return;
    }
    let mut termination = Termination::new().unwrap();
    println!("WAITING_SIGINT");
    io::stdout().flush().unwrap();
    tokio::time::timeout(Duration::from_secs(5), termination.wait())
        .await
        .expect("external SIGINT must resolve Termination::wait()");
    assert!(termination.requested());
    println!("SIGINT_HANDLED");
    io::stdout().flush().unwrap();
}

const STOP_TERM_SHELL: &str = "terminal::tests::stop_terminated_in_background_shell";
const STOP_TERM_CHILD: &str = "terminal::tests::stop_terminated_in_background_child";

#[test]
fn stop_in_background_exits_on_sigterm_without_restoring_terminal() {
    let mut session = Session::start_test(STOP_TERM_SHELL, "stop-term", &[]);
    session.expect("JOB_STOPPED");
    let bg = session.expect("STOP_TERM_DONE");
    assert!(
        !bg.contains(&0x1b),
        "terminated background job wrote escape sequences to the terminal: {}",
        String::from_utf8_lossy(&bg)
    );
    session.finish();
}

#[test]
fn stop_terminated_in_background_shell() {
    if std::env::var(CASE_ENV).as_deref() != Ok("stop-term") {
        return;
    }
    // SAFETY: Ignoring SIGTTOU lets this test shell manage foreground pgrp.
    unsafe { libc::signal(libc::SIGTTOU, libc::SIG_IGN) };
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", STOP_TERM_CHILD, "--nocapture"])
        .env(CASE_ENV, "stop-term");
    // SAFETY: Only async-signal-safe calls before exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGTTOU, libc::SIG_DFL);
            if libc::setpgid(0, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let job = command.spawn().unwrap().id() as libc::pid_t;
    // SAFETY: Plain integers for this isolated session.
    unsafe {
        libc::setpgid(job, job);
        assert_eq!(libc::tcsetpgrp(0, job), 0);
    }
    let mut status = 0;
    // SAFETY: Reap stop status of our own child.
    assert_eq!(
        unsafe { libc::waitpid(job, &mut status, libc::WUNTRACED) },
        job
    );
    assert!(libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == libc::SIGTSTP);
    // SAFETY: Take back the terminal, resume job in background, then SIGTERM it.
    unsafe {
        assert_eq!(libc::tcsetpgrp(0, libc::getpgrp()), 0);
        assert_eq!(libc::kill(-job, libc::SIGCONT), 0);
    }
    assert!(cooked(), "stopped TUI left terminal in raw mode");
    println!("JOB_STOPPED");
    io::stdout().flush().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    // SAFETY: Send SIGTERM to the backgrounded job.
    unsafe {
        assert_eq!(libc::kill(job, libc::SIGTERM), 0);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let rc = unsafe { libc::waitpid(job, &mut status, libc::WNOHANG) };
        if rc == job {
            assert!(
                libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
                "backgrounded child did not exit cleanly on SIGTERM: {status}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "backgrounded child hung in terminal::stop after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(cooked(), "terminated background job altered terminal mode");
    println!("STOP_TERM_DONE");
    io::stdout().flush().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_terminated_in_background_child() {
    if std::env::var(CASE_ENV).as_deref() != Ok("stop-term") {
        return;
    }
    let mut terminal = ratatui::init();
    let mut termination = Termination::new().unwrap();
    let outcome = stop(&mut terminal, true, &mut termination).await.unwrap();
    assert_eq!(outcome, StopOutcome::TerminatedReleased);
    assert!(termination.requested());
    assert!(cooked(), "stop() restored raw mode despite termination");
}

const EVENTSTREAM_CHILD: &str = "terminal::tests::eventstream_drop_child";

/// Dropping `EventStream` while its background reader is actively polling the
/// TTY prevents it from stealing keystrokes typed to a suspended child, and
/// recreating it after `suspend_and_run` restores TUI input.
#[test]
fn dropping_eventstream_before_suspend_prevents_keystroke_stealing() {
    let mut session = Session::start_test(EVENTSTREAM_CHILD, "eventstream", &[]);
    session.expect("PLUGIN_READY");
    session.send(b"done\n");
    session.expect("TUI_RESUMED");
    session.send(b"?");
    session.expect("INPUT_OK");
    session.expect("ALL_DONE");
    session.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eventstream_drop_child() {
    use futures_util::StreamExt as _;

    if std::env::var(CASE_ENV).as_deref() != Ok("eventstream") {
        return;
    }
    let mut terminal = ratatui::init();
    let mut termination = Termination::new().unwrap();
    let mut reader = Some(crossterm::event::EventStream::new());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(1);
    let wake = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = tx.send(()).await;
    });
    // Poll `EventStream` in `select!` so its background reader thread enters
    // `poll_internal` on the PTY, then cancel it via `rx.recv()`.
    tokio::select! {
        _ = async { reader.as_mut().unwrap().next().await } => panic!("unexpected early key"),
        _ = rx.recv() => {}
    }
    wake.await.unwrap();
    // Drop `EventStream` and synchronize with crossterm's reader lock before
    // suspending for the interactive child.
    stop_event_stream(&mut reader);

    let exe = std::env::current_exe().unwrap();
    // `terminal_plugin_command` reads `"done\n"` from stdin when CASE_ENV == "exit".
    let argv = [
        "sh".to_string(),
        "-c".to_string(),
        format!(
            "SOFKA_TERMINAL_TEST_CASE=exit \"{}\" --exact {} --nocapture",
            exe.display(),
            COMMAND_TEST
        ),
    ];
    suspend_and_run(&mut terminal, &argv, false, &mut termination)
        .await
        .unwrap();

    // Recreate `EventStream` and confirm TUI key input works again.
    let mut reader = crossterm::event::EventStream::new();
    println!("TUI_RESUMED");
    io::stdout().flush().unwrap();
    let got_help = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(event)) = reader.next().await {
            if let Event::Key(key) = event
                && key.code == KeyCode::Char('?')
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(got_help);
    println!("INPUT_OK");
    drop(reader);
    ratatui::restore();
    println!("ALL_DONE");
}
