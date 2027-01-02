use std::io::{self, Write};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

pub struct Termination {
    requested: bool,
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(unix)]
    hup: tokio::signal::unix::Signal,
    #[cfg(unix)]
    int: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    ctrl_close: tokio::signal::windows::CtrlClose,
}

impl Termination {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            requested: false,
            #[cfg(unix)]
            term: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?,
            #[cfg(unix)]
            hup: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?,
            #[cfg(unix)]
            int: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?,
            #[cfg(windows)]
            ctrl_c: tokio::signal::windows::ctrl_c()?,
            #[cfg(windows)]
            ctrl_break: tokio::signal::windows::ctrl_break()?,
            #[cfg(windows)]
            ctrl_close: tokio::signal::windows::ctrl_close()?,
        })
    }

    pub fn requested(&self) -> bool {
        self.requested
    }

    pub async fn wait(&mut self) {
        if self.requested {
            return;
        }
        #[cfg(unix)]
        tokio::select! {
            _ = self.term.recv() => {},
            _ = self.hup.recv() => {},
            _ = self.int.recv() => {},
        }
        #[cfg(windows)]
        tokio::select! {
            _ = self.ctrl_c.recv() => {},
            _ = self.ctrl_break.recv() => {},
            _ = self.ctrl_close.recv() => {},
        }
        #[cfg(not(any(unix, windows)))]
        std::future::pending::<()>().await;
        self.requested = true;
    }

    pub async fn wait_suspended(&mut self) {
        if self.requested {
            return;
        }
        #[cfg(unix)]
        tokio::select! {
            _ = self.term.recv() => {},
            _ = self.hup.recv() => {},
        }
        #[cfg(windows)]
        tokio::select! {
            _ = self.ctrl_break.recv() => {},
            _ = self.ctrl_close.recv() => {},
        }
        #[cfg(not(any(unix, windows)))]
        std::future::pending::<()>().await;
        self.requested = true;
    }

    // Discard any `CTRL_C_EVENT` that arrived while a suspended child owned
    // the Windows console so it does not terminate the TUI upon return.
    #[cfg(windows)]
    fn drain_ctrl_c(&mut self) {
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        let _ = self.ctrl_c.poll_recv(&mut cx);
    }
}

pub async fn suspend_and_run(
    terminal: &mut ratatui::DefaultTerminal,
    argv: &[String],
    captured: bool,
    termination: &mut Termination,
) -> io::Result<()> {
    if argv.is_empty() {
        return Ok(());
    }
    suspend_and_await(terminal, captured, termination, async |termination| {
        run_command_async(argv, termination).await
    })
    .await?
}

pub async fn authenticate(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut crate::app::App,
    context: String,
    switch: bool,
    captured: bool,
    termination: &mut Termination,
) {
    let result = suspend_and_await(terminal, captured, termination, async |termination| {
        crate::k8s::authenticate_interactively_until(Some(&context), termination.wait_suspended())
            .await
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result)
    .map_err(|e| format!("{e:#}"));
    if !termination.requested() {
        app.authenticated(context, switch, result);
    }
}

pub async fn suspend_and_await<T>(
    terminal: &mut ratatui::DefaultTerminal,
    captured: bool,
    termination: &mut Termination,
    run: impl AsyncFnOnce(&mut Termination) -> T,
) -> io::Result<T> {
    #[cfg(unix)]
    let _signals = SignalGuard::new()?;
    let alternate_scroll = release(captured);
    let result = run(termination).await;
    if !termination.requested() {
        #[cfg(windows)]
        termination.drain_ctrl_c();
        restore(terminal, captured, alternate_scroll);
    }
    Ok(result)
}

// How long [`stop`] waits for a stop that `kill` did not apply before it
// returned. An orphaned process group discards `SIGTSTP`, and the TUI must
// come back then too.
#[cfg(unix)]
const STOP_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

// How often a job resumed in the background checks whether it has the
// terminal again. bash's `fg` sends no `SIGCONT` to a job that is running.
#[cfg(unix)]
const FOREGROUND_POLL: std::time::Duration = std::time::Duration::from_millis(100);

struct ReaderWaitState {
    active: usize,
    inner: std::task::Waker,
}

struct ReaderTaskWaker {
    shared: SharedReaderWait,
}

impl ReaderTaskWaker {
    fn new(shared: SharedReaderWait) -> std::sync::Arc<Self> {
        {
            let mut state = shared
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active += 1;
        }
        std::sync::Arc::new(Self { shared })
    }
}

impl std::task::Wake for ReaderTaskWaker {
    fn wake(self: std::sync::Arc<Self>) {
        let waker = self
            .shared
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .inner
            .clone();
        drop(self);
        waker.wake();
    }

    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        let waker = self
            .shared
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .inner
            .clone();
        waker.wake();
    }
}

impl Drop for ReaderTaskWaker {
    fn drop(&mut self) {
        let mut state = self
            .shared
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active -= 1;
        if state.active == 0 {
            self.shared.1.notify_all();
        }
    }
}

const EVENT_READER_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

type SharedReaderWait = std::sync::Arc<(std::sync::Mutex<ReaderWaitState>, std::sync::Condvar)>;

fn new_reader_shared() -> SharedReaderWait {
    std::sync::Arc::new((
        std::sync::Mutex::new(ReaderWaitState {
            active: 0,
            inner: std::task::Waker::noop().clone(),
        }),
        std::sync::Condvar::new(),
    ))
}

pub struct EventReader {
    stream: Option<crossterm::event::EventStream>,
    shared: SharedReaderWait,
}

impl Default for EventReader {
    fn default() -> Self {
        Self::new()
    }
}

impl EventReader {
    pub fn new() -> Self {
        Self {
            stream: Some(crossterm::event::EventStream::new()),
            shared: new_reader_shared(),
        }
    }

    pub fn stop(&mut self) {
        self.stop_with_timeout(EVENT_READER_STOP_TIMEOUT);
    }

    fn stop_with_timeout(&mut self, timeout: std::time::Duration) {
        // `crossterm::event::EventStream::drop` always fires the global reader
        // waker without joining its thread; on edge-triggered `mio` (`kqueue` /
        // `epoll`), a stray wake delivered alongside `TTY_TOKEN` makes
        // crossterm return `Interrupted` before reading the TTY and lose that
        // readiness edge. Only drop `EventStream` while its background task
        // holds our waker, and wait (bounded) for that task to consume the
        // wake and exit `poll_internal`.
        {
            let mut state = self
                .shared
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.active == 0 {
                return;
            }
            state.inner = std::task::Waker::noop().clone();
            self.stream.take();
            let _ = self
                .shared
                .1
                .wait_timeout_while(state, timeout, |s| s.active > 0)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        self.shared = new_reader_shared();
    }
}

impl futures_util::Stream for EventReader {
    type Item = io::Result<crossterm::event::Event>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let stream = this
            .stream
            .get_or_insert_with(crossterm::event::EventStream::new);
        {
            let mut state = this
                .shared
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.inner.clone_from(cx.waker());
        }
        let waker =
            std::task::Waker::from(ReaderTaskWaker::new(std::sync::Arc::clone(&this.shared)));
        let mut inner_cx = std::task::Context::from_waker(&waker);
        std::pin::Pin::new(stream).poll_next(&mut inner_cx)
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopOutcome {
    Resumed,
    TerminatedReleased,
}

#[cfg(unix)]
pub async fn stop(
    terminal: &mut ratatui::DefaultTerminal,
    captured: bool,
    termination: &mut Termination,
) -> io::Result<StopOutcome> {
    use tokio::signal::unix::{SignalKind, signal};

    if signal_action(libc::SIGTSTP)?.sa_sigaction == libc::SIG_IGN {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "SIGTSTP is ignored, so this shell has no job control",
        ));
    }
    // Listen first: the process can stop and resume before `kill` returns.
    let mut resumed = signal(SignalKind::from_raw(libc::SIGCONT))?;
    // Job control hands out the controlling terminal, whichever standard
    // streams are redirected. Without one there is no `fg` to wait for.
    let controlling = std::fs::File::open("/dev/tty").ok();
    let signals = SignalGuard::new()?;
    let alternate_scroll = release(captured);
    // SAFETY: kill has no memory preconditions. Process group 0 is this
    // process's own group.
    let sent = if unsafe { libc::kill(0, libc::SIGTSTP) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    };
    if sent.is_ok() {
        // Another thread can take the stop after `kill` returns.
        tokio::select! {
            biased;
            _ = termination.wait_suspended() => {}
            _ = tokio::time::timeout(STOP_GRACE, resumed.recv()) => {}
        }
        // `bg` resumes the job while the shell keeps the terminal. Restoring
        // then would change the shell's terminal modes, so wait for `fg` —
        // unless a termination signal arrives while stopped/backgrounded.
        while !termination.requested() && controlling.as_ref().is_some_and(|tty| !foreground(tty)) {
            tokio::select! {
                biased;
                _ = termination.wait_suspended() => break,
                _ = tokio::time::timeout(FOREGROUND_POLL, resumed.recv()) => {}
            }
        }
    }
    let outcome = if termination.requested() {
        StopOutcome::TerminatedReleased
    } else {
        restore(terminal, captured, alternate_scroll);
        StopOutcome::Resumed
    };
    drop(signals);
    sent.map(|()| outcome)
}

// Views that release mouse capture rely on the terminal turning the wheel
// into arrow keys on the alternate screen. xterm and some other terminals
// only do that with DEC private mode 1007 set. XTSAVE/XTRESTORE (`s`/`r`)
// hand the user's own 1007 setting back; terminals without them keep it reset.
struct AlternateScroll(bool);

impl crossterm::Command for AlternateScroll {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str(if self.0 {
            "\x1b[?1007s\x1b[?1007h"
        } else {
            "\x1b[?1007l\x1b[?1007r"
        })
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Ok(())
    }
}

static ALTERNATE_SCROLL: AtomicBool = AtomicBool::new(false);

pub fn set_alternate_scroll(on: bool) {
    if ALTERNATE_SCROLL.swap(on, Ordering::Relaxed) != on {
        let _ = crossterm::execute!(io::stdout(), AlternateScroll(on));
    }
}

fn release(captured: bool) -> bool {
    if captured {
        let _ = crossterm::execute!(io::stdout(), DisableMouseCapture);
    }
    let alternate_scroll = ALTERNATE_SCROLL.load(Ordering::Relaxed);
    set_alternate_scroll(false);
    let _ = disable_raw_mode();
    let _ = crossterm::execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
    alternate_scroll
}

fn restore(terminal: &mut ratatui::DefaultTerminal, captured: bool, alternate_scroll: bool) {
    // Set the modes directly. ratatui::init would install another panic hook.
    let _ = enable_raw_mode();
    let _ = crossterm::execute!(io::stdout(), EnterAlternateScreen);
    set_alternate_scroll(alternate_scroll);
    if captured {
        let _ = crossterm::execute!(io::stdout(), EnableMouseCapture);
    }
    let _ = reset_screen(terminal);
}

pub(crate) fn reset_screen<B: ratatui::backend::Backend>(
    terminal: &mut ratatui::Terminal<B>,
) -> Result<(), B::Error> {
    // `clear()` queries the cursor before invalidating the back buffer. A
    // missing cursor reply would leave unchanged cells invisible after resume.
    let area = terminal.get_frame().area();
    terminal.resize(area)
}

const ERROR_LIMIT: usize = 16 * 1024;

async fn run_command_async(argv: &[String], termination: &mut Termination) -> io::Result<()> {
    use tokio::io::AsyncReadExt;
    let mut child = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut tail = Vec::new();
    let mut buffer = [0; 4096];
    let mut closed = false;
    let status = loop {
        tokio::select! {
            biased;
            _ = termination.wait_suspended() => {
                child.kill().await?;
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Command stopped."));
            }
            result = child.wait() => break result?,
            result = stderr.read(&mut buffer), if !closed => {
                match result {
                    Ok(0) => closed = true,
                    Ok(n) => record_stderr(&mut tail, &mut io::stderr(), &buffer[..n]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
                    Err(_) => closed = true,
                }
            }
        }
    };
    if !closed {
        drain_stderr(
            &mut stderr,
            &mut tail,
            &mut io::stderr(),
            tokio::time::Instant::now() + std::time::Duration::from_millis(100),
        )
        .await;
    }
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "Command failed ({status}).\n{}",
            String::from_utf8_lossy(&tail).trim()
        )))
    }
}

fn record_stderr(tail: &mut Vec<u8>, output: &mut impl Write, bytes: &[u8]) {
    let _ = output.write_all(bytes);
    tail.extend_from_slice(bytes);
    if tail.len() > ERROR_LIMIT {
        tail.drain(..tail.len() - ERROR_LIMIT);
    }
}

async fn drain_stderr(
    stderr: &mut (impl tokio::io::AsyncRead + Unpin),
    tail: &mut Vec<u8>,
    output: &mut impl Write,
    deadline: tokio::time::Instant,
) {
    use tokio::io::AsyncReadExt;
    let mut buffer = [0; 4096];
    let mut remaining: usize = 1024 * 1024;
    while remaining > 0 {
        let capacity = remaining.min(buffer.len());
        tokio::select! {
            biased;
            // Read available bytes before an expired timer. Cooperative task
            // budgets must not make a ready pipe appear empty during this drain.
            result = tokio::task::unconstrained(stderr.read(&mut buffer[..capacity])) => {
                match result {
                    Ok(0) => break,
                    Ok(n) => {
                        record_stderr(tail, output, &buffer[..n]);
                        remaining -= n;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
                    Err(_) => break,
                }
            }
            _ = tokio::time::sleep_until(deadline) => break,
        }
    }
}

#[cfg(unix)]
fn foreground(tty: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;

    let group = unsafe { libc::tcgetpgrp(tty.as_raw_fd()) };
    group == -1 || group == unsafe { libc::getpgrp() }
}

#[cfg(unix)]
fn signal_action(signal: libc::c_int) -> io::Result<libc::sigaction> {
    // SAFETY: A null action pointer queries the current action into valid memory.
    unsafe {
        let mut action = std::mem::zeroed();
        if libc::sigaction(signal, std::ptr::null(), &mut action) == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(action)
    }
}

#[cfg(unix)]
struct SignalGuard {
    saved: Vec<(libc::c_int, libc::sigaction)>,
}

#[cfg(unix)]
impl SignalGuard {
    fn new() -> io::Result<Self> {
        // A caught handler resets to the default on exec. SIG_IGN would also
        // make the child ignore Ctrl-C. Keep both processes on the terminal.
        extern "C" fn catch_signal(_: libc::c_int) {}

        let mut guard = Self {
            saved: Vec::with_capacity(2),
        };
        for signal in [libc::SIGINT, libc::SIGQUIT] {
            // SAFETY: Both structures are initialized before use. The handler
            // has the required ABI and does not access memory or call functions.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                let mut previous: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = catch_signal as *const () as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(signal, &action, &mut previous) == -1 {
                    return Err(io::Error::last_os_error());
                }
                guard.saved.push((signal, previous));
            }
        }
        Ok(guard)
    }
}

#[cfg(unix)]
impl Drop for SignalGuard {
    fn drop(&mut self) {
        for (signal, previous) in self.saved.iter().rev() {
            unsafe {
                libc::sigaction(*signal, previous, std::ptr::null_mut());
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(test)]
mod reader_tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{EventReader, ReaderTaskWaker, new_reader_shared};

    #[test]
    fn stop_unblocks_after_timeout_and_resets_shared_state() {
        let mut reader = EventReader {
            stream: None,
            shared: new_reader_shared(),
        };
        let old_shared = Arc::clone(&reader.shared);
        let leaked_waker = ReaderTaskWaker::new(Arc::clone(&old_shared));

        let start = Instant::now();
        reader.stop_with_timeout(Duration::from_millis(40));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "stop did not unblock within timeout"
        );
        assert!(!Arc::ptr_eq(&reader.shared, &old_shared));
        assert_eq!(old_shared.0.lock().unwrap().active, 1);
        assert_eq!(reader.shared.0.lock().unwrap().active, 0);

        let second_start = Instant::now();
        reader.stop_with_timeout(Duration::from_secs(5));
        assert!(
            second_start.elapsed() < Duration::from_secs(1),
            "subsequent stop should not wait on leaked waker from an earlier stream"
        );
        drop(leaked_waker);
        assert_eq!(old_shared.0.lock().unwrap().active, 0);
    }
}
