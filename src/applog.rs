//! Structured application logging.
//!
//! Off by default. When `[logging] level` (or `SOFKA_LOG`) turns it on, every
//! event is one logfmt line — `ts=… level=… event=… key=value …` — appended to
//! a rotating file under the state directory. Machine-parseable by design: the
//! point of a log from a TUI is that you read it *after* the session, usually
//! with `grep`.
//!
//! Two properties matter more than the format:
//!
//! * **It never stalls the UI.** Lines are handed to a writer thread through a
//!   bounded queue; a full queue drops the line and counts the drop rather than
//!   blocking the event loop behind a filesystem that has stopped answering.
//!   Same reasoning as [`crate::state_writer`], same shutdown grace.
//! * **It never writes a credential.** Every field value goes through
//!   [`crate::redact::text`] on the way in, so a bearer token, a kubeconfig
//!   credential, or a URL with userinfo is replaced before it can reach the
//!   disk — including when it arrives inside an error string from a library
//!   that echoed the request back.

use std::fmt::{Display, Write as _};
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use k8s_openapi::jiff::Timestamp;

/// Lines the writer may fall behind by before it starts dropping them. A
/// session logging at `debug` writes a few hundred lines a minute; 4096 is
/// several minutes of backlog, far past the point where a stalled disk is the
/// real problem.
const QUEUE_DEPTH: usize = 4096;

/// How long [`shutdown`] waits for the writer to drain before giving up. The
/// terminal is already restored by then; nothing may hold the process open.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(300);

/// Environment override for the configured level, e.g. `SOFKA_LOG=debug`.
pub const LEVEL_ENV: &str = "SOFKA_LOG";

/// Verbosity. Ordered: a level is emitted when it is at most the active one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Level {
    #[default]
    Off = 0,
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
    Trace = 5,
}

impl Level {
    /// Parse a configured level name. `None` for anything else, so the caller
    /// can warn and fall back rather than silently logging the wrong amount.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "silent" => Some(Self::Off),
            "error" => Some(Self::Error),
            "warn" | "warning" => Some(Self::Warn),
            "info" => Some(Self::Info),
            "debug" => Some(Self::Debug),
            "trace" => Some(Self::Trace),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

static LEVEL: AtomicU8 = AtomicU8::new(Level::Off as u8);

/// Whether `level` would be written. One relaxed load — the macros call this
/// before formatting anything, so a disabled log site costs a compare.
#[inline]
pub fn enabled(level: Level) -> bool {
    level != Level::Off && (level as u8) <= LEVEL.load(Ordering::Relaxed)
}

/// The active level (`Off` when logging is disabled).
pub fn level() -> Level {
    match LEVEL.load(Ordering::Relaxed) {
        1 => Level::Error,
        2 => Level::Warn,
        3 => Level::Info,
        4 => Level::Debug,
        5 => Level::Trace,
        _ => Level::Off,
    }
}

/// The effective level: `SOFKA_LOG` overrides the config file for one run.
///
/// The returned warning is only ever about the environment variable — an
/// unparseable *config* level is [`crate::config::logging_warnings`]'s to
/// report, so a typo is named once and by the file it is in.
pub fn resolve_level(configured: &str) -> (Level, Option<String>) {
    resolve_level_from(configured, std::env::var(LEVEL_ENV).ok().as_deref())
}

/// [`resolve_level`] with the environment passed in, so the precedence rule is
/// testable without mutating process state.
fn resolve_level_from(configured: &str, env: Option<&str>) -> (Level, Option<String>) {
    let from_config = Level::parse(configured).unwrap_or_default();
    match env {
        Some(raw) if !raw.trim().is_empty() => match Level::parse(raw) {
            Some(level) => (level, None),
            None => (
                from_config,
                Some(format!(
                    "{LEVEL_ENV}: level '{raw}' is not off/error/warn/info/debug/trace; ignored"
                )),
            ),
        },
        _ => (from_config, None),
    }
}

enum Entry {
    Line(String),
    /// Out-of-band wakeup so [`shutdown`] still flushes when the bounded queue
    /// is full and cannot accept an inline flush marker.
    Wake,
}

struct Sink {
    tx: SyncSender<Entry>,
    pending_flushes: Arc<Mutex<Vec<SyncSender<()>>>>,
    path: PathBuf,
    written: AtomicU64,
    dropped: AtomicU64,
}

static SINK: OnceLock<Sink> = OnceLock::new();
static INIT_LOCK: Mutex<()> = Mutex::new(());

/// Start logging at `level`, appending to `path` and rotating it at
/// `max_bytes`. A no-op at `Level::Off` — no file is created and no thread is
/// spawned, so the default configuration costs nothing.
///
/// Called once, from startup. A second call is ignored (the first sink stays),
/// which keeps the "one log file per process" invariant that rotation assumes.
pub fn init(level: Level, path: PathBuf, max_bytes: u64) -> Result<(), String> {
    let _guard = INIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if SINK.get().is_some() {
        return Ok(());
    }
    if level == Level::Off {
        LEVEL.store(Level::Off as u8, Ordering::Relaxed);
        return Ok(());
    }
    let mut writer = Writer::open(&path, max_bytes)
        .map_err(|e| format!("opening log file {}: {e}", path.display()))?;
    let (tx, rx) = sync_channel(QUEUE_DEPTH);
    let pending_flushes = Arc::new(Mutex::new(Vec::new()));
    let worker_flushes = Arc::clone(&pending_flushes);
    std::thread::Builder::new()
        .name("sofka-log".into())
        .spawn(move || run_writer(&mut writer, rx, &worker_flushes))
        .map_err(|e| format!("starting log writer: {e}"))?;
    let _ = SINK.set(Sink {
        tx,
        pending_flushes,
        path,
        written: AtomicU64::new(0),
        dropped: AtomicU64::new(0),
    });
    LEVEL.store(level as u8, Ordering::Relaxed);
    Ok(())
}

/// Flush the queue and stop logging. Bounded by [`SHUTDOWN_GRACE`]: a log file
/// on a wedged filesystem must not outlive the TUI it was recording.
pub fn shutdown() {
    LEVEL.store(Level::Off as u8, Ordering::Relaxed);
    let Some(sink) = SINK.get() else { return };
    let _ = flush_sink(sink, SHUTDOWN_GRACE);
}

fn flush_sink(sink: &Sink, grace: Duration) -> bool {
    let (ack_tx, ack_rx) = sync_channel(1);
    {
        let mut pending = sink
            .pending_flushes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.push(ack_tx);
    }
    // Wake the writer thread if it is parked in `rx.recv()`. If the queue is
    // full, the writer is already awake draining buffered lines and will signal
    // `pending_flushes` once the queue drains.
    let _ = sink.tx.try_send(Entry::Wake);
    ack_rx.recv_timeout(grace).is_ok()
}

/// What the diagnostics view reports about logging.
pub struct Status {
    pub level: Level,
    /// `None` when logging is off (no file is opened).
    pub path: Option<PathBuf>,
    pub written: u64,
    /// Lines dropped because the writer fell behind — always zero in practice,
    /// and the number to look at first if the log has gaps.
    pub dropped: u64,
}

pub fn status() -> Status {
    let sink = SINK.get();
    Status {
        level: level(),
        path: sink.map(|s| s.path.clone()),
        written: sink.map_or(0, |s| s.written.load(Ordering::Relaxed)),
        dropped: sink.map_or(0, |s| s.dropped.load(Ordering::Relaxed)),
    }
}

/// Emit one event. Prefer the [`log_info!`](crate::log_info) family, which
/// skips formatting entirely when the level is disabled.
pub fn emit(level: Level, event: &str, fields: &[(&str, &dyn Display)]) {
    let Some(sink) = SINK.get() else { return };
    let line = format_line(level, event, fields);
    match sink.tx.try_send(Entry::Line(line)) {
        Ok(()) => sink.written.fetch_add(1, Ordering::Relaxed),
        Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
            sink.dropped.fetch_add(1, Ordering::Relaxed)
        }
    };
}

/// Render one logfmt line, redacting every value.
fn format_line(level: Level, event: &str, fields: &[(&str, &dyn Display)]) -> String {
    let mut line = String::with_capacity(96 + fields.len() * 24);
    // jiff honours the precision flag: milliseconds is enough to line a log up
    // against a watch event without three extra digits of noise per line.
    let _ = write!(
        line,
        "ts={:.3} level={} event={event}",
        Timestamp::now(),
        level.as_str()
    );
    // One scratch buffer for every field: values have to be rendered before
    // they can be redacted, and redaction borrows when there is nothing to
    // replace, which is almost always.
    let mut scratch = String::new();
    for (key, value) in fields {
        scratch.clear();
        let _ = write!(scratch, "{value}");
        line.push(' ');
        line.push_str(key);
        line.push('=');
        push_value(&mut line, &scratch);
    }
    line.push('\n');
    line
}

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Append one redacted, logfmt-quoted value. Control characters and
/// bidirectional formatting controls are always escaped so viewing the log
/// cannot inject terminal escape sequences or fake log lines.
fn push_value(out: &mut String, raw: &str) {
    let value = crate::redact::text(raw);
    let plain = !value.is_empty()
        && !value
            .chars()
            .any(|c| c.is_control() || is_bidi_control(c) || matches!(c, ' ' | '"' | '=' | '\\'));
    if plain {
        out.push_str(&value);
        return;
    }
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || is_bidi_control(c) => {
                let _ = write!(out, "\\u{{{:04x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The log file and its rotation. All sessions use the same lock file.
/// Only writer threads wait for this lock.
pub(crate) struct Writer {
    path: PathBuf,
    max_bytes: u64,
    lock: File,
    size: u64,
}

fn open_append_private(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

/// Open the advisory lock file with read+write access. On Windows,
/// `File::lock()` (`LockFileEx`) requires write access (`FILE_WRITE_DATA`),
/// which `append(true)` alone does not grant.
fn open_lock_private(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

impl Writer {
    pub(crate) fn open(path: &Path, max_bytes: u64) -> std::io::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock = open_lock_private(&PathBuf::from(lock_path))?;
        // Verify the target log file can be created/opened up front, then drop
        // the handle so Windows never holds a sharing lock across rotations.
        let file = open_append_private(path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        drop(file);
        Ok(Self {
            path: path.to_path_buf(),
            max_bytes: max_bytes.max(1),
            lock,
            size,
        })
    }

    pub(crate) fn write(&mut self, line: &str) -> std::io::Result<()> {
        // The lock file stays in place when any session rotates the log.
        self.lock.lock()?;
        let result = self.write_locked(line);
        let unlocked = self.lock.unlock();
        result.and(unlocked)
    }

    fn write_locked(&mut self, line: &str) -> std::io::Result<()> {
        // Another session can have replaced the file since the previous line.
        self.size = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if self.size + line.len() as u64 > self.max_bytes && self.size > 0 {
            self.rotate()?;
        }
        let mut file = open_append_private(&self.path)?;
        file.write_all(line.as_bytes())?;
        file.flush()?;
        self.size += line.len() as u64;
        Ok(())
    }

    /// Keep exactly one previous generation (`<file>.1`). A log this small is
    /// read by a human right after the session that produced it; an archive
    /// policy would only make the state directory grow without bound.
    fn rotate(&mut self) -> std::io::Result<()> {
        let mut rotated = self.path.clone().into_os_string();
        rotated.push(".1");
        std::fs::rename(&self.path, PathBuf::from(rotated))?;
        self.size = 0;
        Ok(())
    }
}

/// Drain the queue on the writer thread. Each line is flushed while the
/// rotation lock is held, so other sessions see its size before they write.
fn run_writer(
    writer: &mut Writer,
    rx: Receiver<Entry>,
    pending_flushes: &Mutex<Vec<SyncSender<()>>>,
) {
    while let Ok(entry) = rx.recv() {
        handle(writer, entry);
        while let Ok(entry) = rx.try_recv() {
            handle(writer, entry);
        }
        let waiters: Vec<_> = {
            let mut pending = pending_flushes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *pending)
        };
        for ack in waiters {
            let _ = ack.try_send(());
        }
    }
    let mut pending = pending_flushes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for ack in pending.drain(..) {
        let _ = ack.try_send(());
    }
}

fn handle(writer: &mut Writer, entry: Entry) {
    match entry {
        // A write error is unreportable from here (the UI owns the screen and
        // the log is what would have carried the news). Dropping is correct:
        // the next line retries, and `:info` shows the file's line count.
        Entry::Line(line) => {
            let _ = writer.write(&line);
        }
        Entry::Wake => {}
    }
}

/// Emit a structured event at `level`, formatting the fields only if that
/// level is enabled.
///
/// ```ignore
/// log_event!(Level::Info, "watch.start", kind = "pods", ns = "default");
/// ```
#[macro_export]
macro_rules! log_event {
    ($level:expr, $event:expr $(, $key:ident = $value:expr)* $(,)?) => {
        if $crate::applog::enabled($level) {
            $crate::applog::emit(
                $level,
                $event,
                &[$((stringify!($key), &$value as &dyn ::std::fmt::Display)),*],
            );
        }
    };
}

/// `log_error!("watch.failed", kind = kind, error = err)` and friends.
#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => { $crate::log_event!($crate::applog::Level::Error, $($arg)*) };
}
#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::log_event!($crate::applog::Level::Warn, $($arg)*) };
}
#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::log_event!($crate::applog::Level::Info, $($arg)*) };
}
#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => { $crate::log_event!($crate::applog::Level::Debug, $($arg)*) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_names_levels() {
        assert_eq!(Level::parse("WARNING"), Some(Level::Warn));
        assert_eq!(Level::parse(" debug "), Some(Level::Debug));
        assert_eq!(Level::parse("off"), Some(Level::Off));
        assert_eq!(Level::parse("verbose"), None);
        assert_eq!(Level::Trace.as_str(), "trace");
        assert!(Level::Error < Level::Warn && Level::Warn < Level::Trace);
    }

    #[test]
    fn env_overrides_config_and_a_bad_env_value_is_ignored() {
        assert_eq!(resolve_level_from("info", None), (Level::Info, None));
        assert_eq!(resolve_level_from("info", Some("")), (Level::Info, None));
        assert_eq!(resolve_level_from("off", Some("trace")).0, Level::Trace);
        // An unparseable config level is the config's warning to report, not
        // this function's — it just falls back to off.
        assert_eq!(resolve_level_from("chatty", None), (Level::Off, None));
        let (level, warning) = resolve_level_from("warn", Some("chatty"));
        assert_eq!(
            level,
            Level::Warn,
            "a bad override keeps the configured level"
        );
        assert!(warning.is_some_and(|w| w.contains("chatty")));
    }

    #[test]
    fn renders_logfmt_with_timestamp_and_fields() {
        let out = format_line(
            Level::Info,
            "watch.start",
            &[("kind", &"pods"), ("ns", &"default")],
        );
        assert!(out.starts_with("ts="), "{out}");
        assert!(out.contains(" level=info event=watch.start "), "{out}");
        assert!(out.ends_with("kind=pods ns=default\n"), "{out}");
        // Milliseconds, not nanoseconds: one line, one timestamp width.
        let ts = out["ts=".len()..out.find(' ').unwrap()].to_string();
        assert!(ts.ends_with('Z') && ts.contains('.'), "{ts}");
        assert_eq!(ts.split('.').next_back().map(str::len), Some(4), "{ts}");
    }

    #[test]
    fn quotes_values_that_need_it() {
        let out = format_line(Level::Warn, "action.failed", &[("error", &"a \"b\" c")]);
        assert!(out.ends_with("error=\"a \\\"b\\\" c\"\n"), "{out}");
        let empty = format_line(Level::Warn, "e", &[("v", &"")]);
        assert!(empty.ends_with("v=\"\"\n"), "{empty}");
    }

    #[test]
    fn redacts_credentials_in_field_values() {
        let out = format_line(
            Level::Debug,
            "request",
            &[("error", &"401 for Bearer eyJhbGciOiJIUzI1NiJ9.e30.sig")],
        );
        assert!(!out.contains("eyJhbGciOiJIUzI1NiJ9"), "{out}");
        assert!(out.contains(crate::redact::REDACTED), "{out}");
    }

    #[test]
    fn redaction_preserves_logfmt_fields() {
        let line = format_line(
            Level::Warn,
            "request.failed",
            &[
                (
                    "server",
                    &"https://api.example/?token_value=private123&limit=5",
                ),
                (
                    "error",
                    &r#"{"password":"abc\"private456","status":"denied"}"#,
                ),
                ("attempt", &2),
            ],
        );
        assert!(
            !line.contains("private123") && !line.contains("private456"),
            "{line}"
        );
        assert!(
            line.contains("limit=5") && line.ends_with(" attempt=2\n"),
            "{line}"
        );
        assert!(line.contains(r#"\"status\":\"denied\""#), "{line}");
        assert_eq!(line.lines().count(), 1);
    }

    #[test]
    fn log_fields_mask_ipv4_and_ipv6_addresses() {
        let line = format_line(
            Level::Warn,
            "request.failed",
            &[
                ("server", &"https://10.40.0.3:6443/"),
                ("error", &"cannot connect to [fd00::3]:6443"),
            ],
        );
        assert!(
            !line.contains("10.40.0.3") && !line.contains("fd00::3"),
            "{line}"
        );
        assert!(
            line.contains("https://«redacted»:6443/") && line.contains("[«redacted»]:6443"),
            "{line}"
        );
    }

    #[test]
    fn disabled_level_emits_nothing() {
        // The global sink is never initialised in tests, so `emit` is inert;
        // what matters here is that the gate itself is closed by default.
        assert!(!enabled(Level::Error));
        assert!(!enabled(Level::Off));
        assert_eq!(level(), Level::Off);
        let status = status();
        assert!(status.path.is_none() && status.written == 0 && status.dropped == 0);
    }

    #[test]
    fn a_second_writer_uses_the_current_file_after_rotation() {
        let dir = std::env::temp_dir().join(format!("sofka-shared-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sofka.log");
        let mut first = Writer::open(&path, 10).unwrap();
        let mut second = Writer::open(&path, 10).unwrap();
        first.write("session-a\n").unwrap();
        first.write("rotate-a\n").unwrap();
        first.write("rotate-a\n").unwrap();
        second.write("b\n").unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().ends_with("b\n"));
        assert!(std::fs::metadata(&path).unwrap().len() <= 10);
        drop((first, second));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_writers_keep_complete_lines_and_respect_the_size_limit() {
        let dir = std::env::temp_dir().join(format!("sofka-concurrent-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sofka.log");
        let first = Writer::open(&path, 128).unwrap();
        let second = Writer::open(&path, 128).unwrap();
        std::thread::scope(|scope| {
            for (mut writer, prefix) in [(first, 'a'), (second, 'b')] {
                scope.spawn(move || {
                    for n in 0..100 {
                        writer.write(&format!("{prefix}{n:03}\n")).unwrap();
                    }
                });
            }
        });
        for file in [&path, &dir.join("sofka.log.1")] {
            let text = std::fs::read_to_string(file).unwrap();
            assert!(text.len() <= 128);
            for line in text.lines() {
                assert!(
                    line.len() == 4 && matches!(line.as_bytes()[0], b'a' | b'b'),
                    "{line}"
                );
                assert!(line[1..].bytes().all(|b| b.is_ascii_digit()), "{line}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn writer_appends_and_rotates() {
        let dir = std::env::temp_dir().join(format!("sofka-applog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("logs").join("sofka.log");
        let mut writer = Writer::open(&path, 64).expect("open");
        for i in 0..8 {
            writer
                .write(&format!("line {i} padded out to force a rotation\n"))
                .expect("write");
        }

        let current = std::fs::read_to_string(&path).expect("current");
        let rotated =
            std::fs::read_to_string(dir.join("logs").join("sofka.log.1")).expect("rotated");
        assert!(current.contains("line 7"), "{current}");
        assert!(!current.contains("line 0"), "{current}");
        assert!(rotated.contains("line 6"), "{rotated}");
        // Reopening appends rather than truncating, and picks the size back up.
        let reopened = Writer::open(&path, 64).expect("reopen");
        assert_eq!(reopened.size, current.len() as u64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn push_value_escapes_control_and_bidi_characters() {
        let out = format_line(
            Level::Warn,
            "watch.error",
            &[("msg", &"bad\x1b[31m\r\n\t\0\x07\x7f\u{009b}\u{202e}end")],
        );
        assert_eq!(out.lines().count(), 1, "{out}");
        assert!(!out.contains('\x1b'), "{out}");
        assert!(!out.contains('\r'), "{out}");
        assert!(!out.contains('\0'), "{out}");
        assert!(!out.contains('\x07'), "{out}");
        assert!(!out.contains('\x7f'), "{out}");
        assert!(!out.contains('\u{009b}'), "{out}");
        assert!(!out.contains('\u{202e}'), "{out}");
        assert!(
            out.contains(
                r#"msg="bad\u{001b}[31m\r\n\t\u{0000}\u{0007}\u{007f}\u{009b}\u{202e}end""#
            ),
            "{out}"
        );
    }

    #[test]
    fn flush_sink_drains_full_queue_and_respects_grace() {
        let dir = std::env::temp_dir().join(format!(
            "sofka-applog-full-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("sofka.log");
        let mut writer = Writer::open(&path, 1024 * 1024).unwrap();
        let (tx, rx) = sync_channel(2);
        let pending_flushes = Arc::new(Mutex::new(Vec::new()));
        let worker_flushes = Arc::clone(&pending_flushes);
        let (gate_tx, gate_rx) = sync_channel::<()>(1);
        let sink = Sink {
            tx,
            pending_flushes,
            path: path.clone(),
            written: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        };
        // Fill the bounded queue to capacity BEFORE the writer starts draining.
        sink.tx.try_send(Entry::Line("first\n".into())).unwrap();
        sink.tx.try_send(Entry::Line("second\n".into())).unwrap();
        assert!(sink.tx.try_send(Entry::Wake).is_err(), "queue must be full");

        let handle = std::thread::spawn(move || {
            let _ = gate_rx.recv();
            run_writer(&mut writer, rx, &worker_flushes);
        });
        // While blocked behind the gate, flush_sink returns false at the grace bound.
        assert!(!flush_sink(&sink, Duration::from_millis(30)));
        // Release the writer while the queue is still full: flush_sink must wait
        // for both lines to hit disk instead of giving up on TrySendError::Full.
        let _ = gate_tx.send(());
        assert!(flush_sink(&sink, Duration::from_secs(2)));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\nsecond\n");
        drop(sink);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_init_is_ignored_without_creating_a_second_file() {
        const CHILD_ENV: &str = "SOFKA_APPLOG_DOUBLE_INIT_CHILD";
        if let Ok(dir) = std::env::var(CHILD_ENV) {
            let dir = PathBuf::from(dir);
            let first = dir.join("first.log");
            let second = dir.join("second.log");
            init(Level::Info, first.clone(), 1024 * 1024).unwrap();
            init(Level::Debug, second.clone(), 1024 * 1024).unwrap();
            assert_eq!(level(), Level::Info);
            assert_eq!(status().path.as_deref(), Some(first.as_path()));
            assert!(
                !second.exists(),
                "second init must not create a second log file"
            );
            emit(Level::Info, "hello", &[("k", &"v")]);
            shutdown();
            let text = std::fs::read_to_string(&first).unwrap();
            assert!(text.contains("event=hello k=v"), "{text}");
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "sofka-applog-double-init-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "applog::tests::second_init_is_ignored_without_creating_a_second_file",
                "--nocapture",
            ])
            .env(CHILD_ENV, &dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
