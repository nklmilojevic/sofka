use super::*;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout, Command};

use crate::pvcexplore as pvc;

const SIZE_TIMEOUT: Duration = Duration::from_secs(20);

// How long to wait for a closed watcher to exit before letting
// `kill_on_drop` take the local process. Generous, because killing it
// before the API server has passed the stdin close through is the leak
// this design exists to prevent, and nothing waits on the result.
const WATCH_STOP: Duration = Duration::from_secs(120);

const BASELINE_WAIT: Duration = Duration::from_secs(3);

fn rest_after(cost: Duration) -> Duration {
    cost * 3
}

const WALK_LIMIT: Duration = Duration::from_secs(20);

const LOCAL_SAMPLE: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferAnchor {
    pub pane: Pane,
    pub claim: String,
    pub dir: String,
    pub name: String,
}

pub struct TransferProgress {
    pub(crate) claim: StatusClaim,
    label: String,
    shown: String,
    generation: u64,
    pub anchor: Option<TransferAnchor>,
    pub done: u64,
    pub total: Option<u64>,
}

impl TransferProgress {
    #[cfg(test)]
    pub(crate) fn fake(generation: u64, anchor: TransferAnchor, done: u64, total: u64) -> Self {
        Self {
            claim: StatusClaim(0),
            label: String::new(),
            shown: String::new(),
            generation,
            anchor: Some(anchor),
            done,
            total: Some(total),
        }
    }
}

pub(super) struct TransferJob {
    pub cp: Vec<String>,
    pub exec: Vec<String>,
    pub upload: bool,
    pub src: String,
    pub dest: String,
    pub known: Option<u64>,
    pub claim: StatusClaim,
    pub generation: u64,
    pub tx: Sender<Msg>,
}

impl App {
    pub(super) fn register_transfer(
        &mut self,
        claim: StatusClaim,
        label: String,
        upload: bool,
        src: &str,
    ) -> Option<u64> {
        self.transfers.retain(|t| t.generation == self.generation);
        let anchor = self.transfer_anchor(upload, src);
        let known = anchor
            .as_ref()
            .filter(|a| a.pane == Pane::Remote)
            .and_then(|a| self.anchored_size(a));
        self.transfers.push(TransferProgress {
            shown: format!("{label}…"),
            claim,
            label,
            generation: self.generation,
            anchor,
            done: 0,
            total: None,
        });
        known
    }

    pub(super) fn update_transfer(&mut self, claim: StatusClaim, done: u64, total: Option<u64>) {
        let Some(transfer) = self.transfers.iter_mut().find(|t| t.claim == claim) else {
            return;
        };
        transfer.done = done;
        transfer.total = total;
        let progress = match total {
            Some(total) => format!("{}%", pvc::progress_pct(done, total)),
            None => pvc::human_size(done),
        };
        let text = format!("{} ({progress})…", transfer.label);
        let shown = transfer.shown.clone();
        let shown = self.set_claimed_progress(claim, &shown, text);
        if let Some(transfer) = self.transfers.iter_mut().find(|t| t.claim == claim) {
            transfer.shown = shown;
        }
    }

    pub(super) fn end_transfer(&mut self, claim: StatusClaim) {
        self.transfers.retain(|t| t.claim != claim);
        self.release_pvc_helper_transfer(claim);
    }

    pub fn pane_transfers(&self, pane: Pane, dir: &str) -> Vec<(&str, u64, u64)> {
        let want_dir = normalize_anchor_dir(dir);
        self.transfers
            .iter()
            .filter_map(|t| {
                let anchor = t.anchor.as_ref()?;
                let total = t.total?;
                (t.generation == self.generation
                    && anchor.claim == self.pvc_key()
                    && anchor.pane == pane
                    && normalize_anchor_dir(&anchor.dir) == want_dir)
                    .then_some((anchor.name.as_str(), t.done, total))
            })
            .collect()
    }

    fn transfer_anchor(&self, upload: bool, src: &str) -> Option<TransferAnchor> {
        if !self.pvc.active {
            return None;
        }
        if upload {
            let path = Path::new(src);
            let name = path.file_name()?.to_string_lossy().into_owned();
            if path.parent() != Some(self.pvc.local_path.as_path()) {
                return None;
            }
            let local_dir = self.pvc.local_path.to_string_lossy();
            return Some(TransferAnchor {
                pane: Pane::Local,
                claim: self.pvc_key(),
                dir: normalize_anchor_dir(&local_dir).to_string(),
                name,
            });
        }
        let (dir, name) = src.rsplit_once('/')?;
        let dir = if dir.is_empty() && src.starts_with('/') {
            "/"
        } else {
            normalize_anchor_dir(dir)
        };
        let shown = normalize_anchor_dir(self.pvc.current_dir());
        (dir == shown).then(|| TransferAnchor {
            pane: Pane::Remote,
            claim: self.pvc_key(),
            dir: shown.to_string(),
            name: name.to_string(),
        })
    }

    fn pvc_key(&self) -> String {
        format!("{}/{}", self.pvc.namespace, self.pvc.claim)
    }

    fn anchored_size(&self, anchor: &TransferAnchor) -> Option<u64> {
        let entries = match anchor.pane {
            Pane::Local => &self.pvc.local,
            Pane::Remote => &self.pvc.remote,
        };
        entries.iter().find(|e| e.name == anchor.name)?.size
    }
}

fn normalize_anchor_dir(dir: &str) -> &str {
    let trimmed = dir.trim_end_matches('/');
    if trimmed.is_empty() && dir.starts_with('/') {
        "/"
    } else {
        trimmed
    }
}

pub(super) async fn run_transfer(job: TransferJob) {
    let TransferJob {
        cp,
        exec,
        upload,
        src,
        dest,
        known,
        claim,
        generation,
        tx,
    } = job;

    let from = cp[cp.len() - 2].clone();
    let to = cp[cp.len() - 1].clone();

    let mut sampler = Sampler::start(upload, &exec, &dest).await;
    let mut baseline = sampler.baseline().await;

    let mut command = Command::new(&cp[0]);
    // No `kill_on_drop`: a copy is the user's data moving, and quitting
    // sofka has always let an in-flight one finish rather than leaving a
    // truncated file. Null stdin, like every child here — sofka's own is a
    // terminal in raw mode and `output()` does not close it for the child.
    command.args(&cp[1..]).stdin(std::process::Stdio::null());
    let copy = command.output();
    tokio::pin!(copy);

    // Behind the copy, not ahead of it: sizing first would leave the child
    // spawned but unpolled for as long as a `du` over a whole tree takes,
    // its result unobserved and its stderr pipe filling unread.
    let sizing = resolve_total(&exec, upload, &src, known);
    tokio::pin!(sizing);
    let mut sized = false;

    let mut total: Option<u64> = None;
    let mut done = 0;
    let mut blind = matches!(sampler, Sampler::Idle);
    let report = |done: u64, total: Option<u64>| {
        let tx = tx.clone();
        async move {
            let _ = tx
                .send(Msg::TransferProgress {
                    generation,
                    claim,
                    done,
                    total,
                })
                .await;
        }
    };
    let out = loop {
        tokio::select! {
            finished = &mut copy => break finished,
            measured = &mut sizing, if !sized => {
                // Polled to the end even when the destination has already
                // proven unmeasurable: the result costs nothing to throw
                // away, and a future dropped mid-poll leaves its `du` to
                // the container-side `timeout` rather than to anything
                // here.
                sized = true;
                if !blind {
                    total = measured;
                    report(done, total).await;
                }
            }
            sampled = sampler.sample() => {
                if let Some(sampled) = sampled {
                    let moved = moved(sampled, &mut baseline);
                    if moved > done {
                        done = moved;
                        report(done, total).await;
                    }
                } else if matches!(sampler, Sampler::Idle) && !blind {
                    blind = true;
                    report(done, None).await;
                }
            }
        }
    };
    sampler.close();

    let result = match out {
        Ok(o) if o.status.success() => Ok(format!("copied {from} → {to}")),
        Ok(o) => Err(cp_error(&String::from_utf8_lossy(&o.stderr), &o.status)),
        Err(e) => Err(format!("kubectl cp failed to start: {e}")),
    };
    let _ = tx
        .send(Msg::TransferDone {
            generation,
            claim,
            result,
        })
        .await;
    sampler.reap().await;
}

fn moved(sampled: u64, baseline: &mut Option<u64>) -> u64 {
    let base = baseline.get_or_insert(sampled);
    *base = (*base).min(sampled);
    sampled - *base
}

// The line of `kubectl cp`'s stderr worth flashing. The actual cause (a
// tar/exec error) comes before kubectl's generic "command terminated with
// exit code" trailer, so the trailer is only used when it is all there is.
fn cp_error(stderr: &str, status: &std::process::ExitStatus) -> String {
    let line = |skip_trailer: bool| {
        stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !(l.is_empty() || skip_trailer && l.starts_with("command terminated")))
            .unwrap_or_default()
            .to_string()
    };
    match line(true) {
        e if e.is_empty() => match line(false) {
            e if e.is_empty() => format!("kubectl cp exited with {status}"),
            e => e,
        },
        e => e,
    }
}

async fn resolve_total(
    exec: &[String],
    upload: bool,
    src: &str,
    known: Option<u64>,
) -> Option<u64> {
    if known.is_some() {
        return known.filter(|&bytes| bytes > 0);
    }
    let measured = if upload {
        // Timed out like the remote probe: `read_dir` on a hung network mount
        // never returns, and the copy is already running behind this.
        let walk = local_size(PathBuf::from(src), pvc::MAX_SIZE_ENTRIES);
        match tokio::time::timeout(SIZE_TIMEOUT, walk).await.ok()? {
            pvc::Measure::Bytes(bytes) => Some(bytes),
            pvc::Measure::Absent | pvc::Measure::TooBig => None,
        }
    } else {
        let argv = size_argv(exec, &pvc::size_probe(), src);
        let run = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(SIZE_TIMEOUT, run).await.ok()?.ok()?;
        if !out.status.success()
            && let Some(line) = String::from_utf8_lossy(&out.stderr)
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
        {
            crate::log_warn!("pvc.size", error = line);
        }
        pvc::parse_size(&String::from_utf8_lossy(&out.stdout))
    };
    measured.filter(|&bytes| bytes > 0)
}

fn size_argv(exec: &[String], script: &str, path: &str) -> Vec<String> {
    let mut argv = exec.to_vec();
    argv.extend([
        "sh".to_string(),
        "-c".to_string(),
        script.to_string(),
        "sh".to_string(),
        path.to_string(),
    ]);
    argv
}

// Blocking work, so it runs off the runtime — and blocking work the
// runtime waits for at shutdown, so giving up on the future is not enough.
// The flag is how the thread is told, and it is raised whether this returns
// or is dropped mid-flight.
async fn local_size(path: PathBuf, cap: usize) -> pvc::Measure {
    let stop = Arc::new(AtomicBool::new(false));
    let _raised = Stop(stop.clone());
    tokio::task::spawn_blocking(move || pvc::local_size_capped(&path, cap, &stop))
        .await
        .unwrap_or(pvc::Measure::TooBig)
}

struct Stop(Arc<AtomicBool>);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

struct Watcher {
    stdin: Option<ChildStdin>,
    child: tokio::process::Child,
    lines: Lines<BufReader<ChildStdout>>,
}

enum Sampler {
    Local {
        path: PathBuf,
        tick: tokio::time::Interval,
        owed: Duration,
        cap: usize,
        limit: Duration,
    },
    Remote(Box<Watcher>),

    Idle,
}

impl Sampler {
    async fn start(upload: bool, exec: &[String], dest: &str) -> Self {
        if !upload {
            let mut tick = tokio::time::interval(LOCAL_SAMPLE);
            // Skip, not the default Burst: a walk of a large destination can
            // take longer than the interval, and burst ticking would then run
            // walks back to back with no pause for the rest of the copy.
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            return Sampler::Local {
                path: PathBuf::from(dest),
                tick,
                owed: Duration::ZERO,
                cap: pvc::MAX_SIZE_ENTRIES,
                limit: WALK_LIMIT,
            };
        }
        let argv = size_argv(exec, &pvc::size_watch(), dest);
        let child = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        match child {
            Ok(mut child) => {
                if let Some(stderr) = child.stderr.take() {
                    tokio::spawn(async move {
                        // The first line says why a watcher is not working —
                        // an RBAC denial, a container with no shell — and
                        // the rest is drained rather than read. Dropping the
                        // reader would close the pipe, and kubectl's next
                        // write to a closed stderr takes it down with
                        // SIGPIPE: a kubectl killed rather than closed
                        // abandons the exec instead of ending it, and the
                        // loop keeps running in the pod. `copy` keeps the
                        // pipe open to EOF whatever the bytes are, which
                        // `lines()` would not for invalid UTF-8.
                        let mut lines = BufReader::new(stderr).lines();
                        if let Ok(Some(line)) = lines.next_line().await
                            && !line.trim().is_empty()
                        {
                            crate::log_warn!("pvc.watch", error = line.trim());
                        }
                        let mut reader = lines.into_inner();
                        let mut sink = tokio::io::sink();
                        let _ = tokio::io::copy(&mut reader, &mut sink).await;
                    });
                }
                match child.stdout.take() {
                    Some(stdout) => Sampler::Remote(Box::new(Watcher {
                        stdin: child.stdin.take(),
                        child,
                        lines: BufReader::new(stdout).lines(),
                    })),
                    None => Sampler::Idle,
                }
            }
            Err(e) => {
                crate::log_warn!("pvc.watch", error = e.to_string());
                Sampler::Idle
            }
        }
    }

    async fn baseline(&mut self) -> Option<u64> {
        match self {
            Sampler::Local { path, cap, .. } => {
                let walk = local_size(path.clone(), *cap);
                match tokio::time::timeout(BASELINE_WAIT, walk).await {
                    Ok(pvc::Measure::Bytes(bytes)) => Some(bytes),
                    Ok(pvc::Measure::Absent) => Some(0),
                    Ok(pvc::Measure::TooBig) | Err(_) => None,
                }
            }
            Sampler::Remote(watcher) => {
                let lines = &mut watcher.lines;
                let first = async {
                    while let Ok(Some(line)) = lines.next_line().await {
                        if let Some(bytes) = pvc::parse_size_sample(&line) {
                            return Some(bytes);
                        }
                    }
                    None
                };
                match tokio::time::timeout(BASELINE_WAIT, first).await {
                    Ok(Some(bytes)) => Some(bytes),
                    Ok(None) => {
                        *self = Sampler::Idle;
                        None
                    }
                    Err(_) => None,
                }
            }
            Sampler::Idle => None,
        }
    }

    // End the watcher the only way the container can see: by closing its
    // stdin, which is the end-of-input [`pvc::size_watch`] explains. On the
    // paths that never get here — a cancelled task, a killed session —
    // nothing carries the close and the loop runs to its own bound.
    fn close(&mut self) {
        if let Sampler::Remote(watcher) = self {
            drop(watcher.stdin.take());
        }
    }

    async fn reap(&mut self) {
        if let Sampler::Remote(watcher) = self {
            let _ = tokio::time::timeout(WATCH_STOP, watcher.child.wait()).await;
        }
    }

    async fn sample_local_with(
        &mut self,
        walk: impl std::future::Future<Output = pvc::Measure>,
    ) -> Option<u64> {
        let Sampler::Local {
            tick, owed, limit, ..
        } = self
        else {
            return None;
        };
        if *owed > Duration::ZERO {
            tokio::time::sleep(*owed).await;
            *owed = Duration::ZERO;
        }
        tick.tick().await;
        let started = std::time::Instant::now();
        let measured = match tokio::time::timeout(*limit, walk).await {
            Ok(measured) => measured,
            Err(_) => pvc::Measure::TooBig,
        };
        *owed = rest_after(started.elapsed());
        match measured {
            pvc::Measure::Bytes(bytes) => Some(bytes),
            pvc::Measure::Absent => None,
            pvc::Measure::TooBig => {
                *self = Sampler::Idle;
                None
            }
        }
    }

    async fn sample(&mut self) -> Option<u64> {
        match self {
            Sampler::Local { path, cap, .. } => {
                let walk = local_size(path.clone(), *cap);
                self.sample_local_with(walk).await
            }
            Sampler::Remote(watcher) => loop {
                let lines = &mut watcher.lines;
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        if let Some(bytes) = pvc::parse_size_sample(&line) {
                            return Some(bytes);
                        }
                    }
                    _ => {
                        *self = Sampler::Idle;
                        return None;
                    }
                }
            },
            Sampler::Idle => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sofka-xfer-{}-{name}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn local_job(cp: &str, upload: bool, src: &Path, dest: &Path, tx: Sender<Msg>) -> TransferJob {
        TransferJob {
            cp: vec!["sh".into(), "-c".into(), cp.into()],
            exec: Vec::new(),
            upload,
            src: src.display().to_string(),
            dest: dest.display().to_string(),
            known: None,
            claim: StatusClaim(1),
            generation: 0,
            tx,
        }
    }

    #[cfg(unix)]
    async fn drain(mut rx: tokio::sync::mpsc::Receiver<Msg>) -> (Vec<(u64, Option<u64>)>, String) {
        let mut seen = Vec::new();
        let mut outcome = String::new();
        while let Some(msg) = rx.recv().await {
            match msg {
                Msg::TransferProgress { done, total, .. } => seen.push((done, total)),
                Msg::TransferDone { result, .. } => {
                    outcome = match result {
                        Ok(summary) => summary,
                        Err(e) => format!("FAILED: {e}"),
                    };
                }
                _ => {}
            }
        }
        (seen, outcome)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_sizes_its_source_and_follows_its_destination() {
        let dir = scratch("run");
        let src = dir.join("src.bin");
        std::fs::write(&src, vec![7u8; 8192]).unwrap();
        let dest = dir.join("dest.bin");
        let cp = format!(
            "i=0; while [ $i -lt 8 ]; do printf '%1024s' '' >> '{}'; i=$((i+1)); sleep 0.1; done",
            dest.display()
        );
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        run_transfer(local_job(&cp, false, &src, &dest, tx)).await;
        let (seen, outcome) = drain(rx).await;

        assert!(outcome.starts_with("copied"), "{outcome}");
        let total = seen
            .iter()
            .find_map(|(_, total)| *total)
            .expect("no total: the size probe produced nothing");
        assert!(total >= 8192, "{total} is less than the source");
        assert!(
            seen.windows(2).all(|w| w[1].0 >= w[0].0),
            "progress went backwards: {seen:?}"
        );
        assert!(
            seen.iter().any(|(done, _)| *done >= 4096),
            "nothing was ever reported as moved: {seen:?}"
        );
        assert!(
            seen.last().is_some_and(|(done, _)| *done <= total),
            "more was reported than the source holds: {seen:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn what_was_already_at_the_destination_is_not_progress() {
        let dir = scratch("baseline");
        let src = dir.join("src.bin");
        std::fs::write(&src, vec![7u8; 4096]).unwrap();
        let dest = dir.join("dest.bin");
        std::fs::write(&dest, vec![1u8; 65536]).unwrap();
        let cp = format!(
            "sleep 0.6; i=0; while [ $i -lt 4 ]; do printf '%1024s' '' >> '{}'; i=$((i+1)); sleep 0.1; done; sleep 0.4",
            dest.display()
        );
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        run_transfer(local_job(&cp, false, &src, &dest, tx)).await;
        let (seen, outcome) = drain(rx).await;

        assert!(outcome.starts_with("copied"), "{outcome}");
        let moved: Vec<u64> = seen.iter().map(|(done, _)| *done).collect();
        assert_eq!(moved[0], 0, "the copy opened part-done: {moved:?}");
        assert!(
            moved.iter().all(|done| *done <= 4096),
            "the file that was already there was counted as progress: {moved:?}"
        );
        assert_eq!(
            moved.last(),
            Some(&4096),
            "the bytes that were added were not all counted: {moved:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_copy_that_cannot_be_watched_draws_no_bar_at_all() {
        let dir = scratch("unwatched");
        let src = dir.join("src.bin");
        std::fs::write(&src, vec![7u8; 4096]).unwrap();
        let dest = dir.join("dest.bin");
        let cp = format!("sleep 0.2; printf '%2048s' '' > '{}'", dest.display());
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let mut job = local_job(&cp, true, &src, &dest, tx);
        job.exec = vec!["sofka-no-such-binary".to_string()];
        run_transfer(job).await;
        let (seen, outcome) = drain(rx).await;

        assert!(outcome.starts_with("copied"), "{outcome}");
        assert!(
            seen.iter().all(|(_, total)| total.is_none()),
            "a bar was drawn against a destination nothing can measure: {seen:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_bar_that_was_drawn_and_then_cannot_be_kept_is_taken_away() {
        let dir = scratch("collapse-run");
        let src = dir.join("src.bin");
        std::fs::write(&src, vec![7u8; 8192]).unwrap();
        let dest = dir.join("dest.bin");
        let cp = format!("sleep 1.2; printf '%2048s' '' > '{}'", dest.display());
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let mut job = local_job(&cp, true, &src, &dest, tx);
        job.exec = vec![
            "sh".into(),
            "-c".into(),
            "printf 'sofka-size:1:0\n'; sleep 0.4; printf 'sofka-size:1:2048\n'; sleep 0.2".into(),
        ];
        run_transfer(job).await;
        let (seen, outcome) = drain(rx).await;

        assert!(outcome.starts_with("copied"), "{outcome}");
        assert!(
            seen.iter().any(|(_, total)| total.is_some()),
            "the bar was never drawn, so this proves nothing: {seen:?}"
        );
        assert_eq!(
            seen.last().map(|(_, total)| *total),
            Some(None),
            "the bar was left frozen instead of taken away: {seen:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_does_not_end_before_it_has_closed_its_watcher() {
        let dir = scratch("closed");
        let src = dir.join("src.bin");
        std::fs::write(&src, vec![7u8; 4096]).unwrap();
        let dest = dir.join("dest.bin");
        let cp = format!("sleep 0.2; printf '%2048s' '' > '{}'", dest.display());
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let job = local_job(&cp, true, &src, &dest, tx);
        tokio::time::timeout(Duration::from_secs(15), run_transfer(job))
            .await
            .expect("the run never returned: its watcher was not closed");
        let (_, outcome) = drain(rx).await;
        assert!(outcome.starts_with("copied"), "{outcome}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_upload_measures_its_destination_before_the_copy_touches_it() {
        let dir = scratch("remote-baseline");
        let dest = dir.join("dest.bin");
        std::fs::write(&dest, vec![1u8; 65536]).unwrap();
        let mut sampler = Sampler::start(true, &[], &dest.display().to_string()).await;
        let baseline = tokio::time::timeout(Duration::from_secs(10), sampler.baseline())
            .await
            .expect("the baseline never arrived");
        assert!(
            baseline.is_some_and(|held| held >= 65536),
            "{baseline:?} does not measure what was already there"
        );
        sampler.close();
        sampler.reap().await;
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_destination_too_big_to_measure_collapses_the_bar() {
        let dir = scratch("collapse");
        let dest = dir.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        for i in 0..8 {
            std::fs::write(dest.join(format!("f{i}")), b"x").unwrap();
        }
        let mut sampler = Sampler::Local {
            path: dest.clone(),
            tick: tokio::time::interval(Duration::from_millis(10)),
            owed: Duration::ZERO,
            cap: 3,
            limit: WALK_LIMIT,
        };
        assert_eq!(sampler.sample().await, None, "an over-cap walk gave a size");
        assert!(matches!(sampler, Sampler::Idle), "the sampler kept walking");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_destination_too_slow_to_walk_loses_its_bar_too() {
        let mut sampler = Sampler::Local {
            path: PathBuf::from("/slow"),
            tick: tokio::time::interval(Duration::from_millis(1)),
            owed: Duration::ZERO,
            cap: pvc::MAX_SIZE_ENTRIES,
            limit: Duration::from_millis(5),
        };
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_flag = stopped.clone();
        let slow_walk = async move {
            let _raised = Stop(stop_flag);
            std::future::pending::<pvc::Measure>().await
        };
        assert_eq!(sampler.sample_local_with(slow_walk).await, None);
        assert!(
            stopped.load(Ordering::Relaxed),
            "timeout must drop the walk and raise the stop flag"
        );
        assert!(
            matches!(sampler, Sampler::Idle),
            "a walk that cannot finish was left to be started again"
        );
    }

    #[tokio::test]
    async fn a_walk_that_cost_more_than_the_interval_is_slept_off_first() {
        let dir = scratch("owed");
        let mut sampler = Sampler::Local {
            path: dir.clone(),
            tick: tokio::time::interval(Duration::from_millis(1)),
            owed: Duration::from_millis(300),
            cap: pvc::MAX_SIZE_ENTRIES,
            limit: WALK_LIMIT,
        };
        let started = std::time::Instant::now();
        assert!(sampler.sample().await.is_some());
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "the rest owed was skipped: {:?}",
            started.elapsed()
        );
        let Sampler::Local { owed, .. } = &sampler else {
            unreachable!()
        };
        assert!(
            *owed > Duration::ZERO && *owed < Duration::from_millis(300),
            "the rest owed is not this walk's own: {owed:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_destination_that_shrinks_does_not_walk_the_bar_backwards() {
        let dir = scratch("shrink");
        let src = dir.join("src.bin");
        std::fs::write(&src, vec![7u8; 8192]).unwrap();
        let dest = dir.join("dest.bin");
        let cp = format!(
            "printf '%4096s' '' > '{0}'; sleep 1.2; printf '%1s' '' > '{0}'; sleep 1.2",
            dest.display()
        );
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        run_transfer(local_job(&cp, false, &src, &dest, tx)).await;
        let (seen, outcome) = drain(rx).await;
        assert!(outcome.starts_with("copied"), "{outcome}");
        let moved: Vec<u64> = seen.iter().map(|(done, _)| *done).collect();
        assert!(
            moved.iter().any(|done| *done >= 4096),
            "the first write was never measured: {moved:?}"
        );
        assert!(
            moved.windows(2).all(|w| w[1] >= w[0]),
            "the bar went backwards when the file shrank: {moved:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_watcher_script_samples_a_growing_destination_and_stops_on_close() {
        let dir = scratch("watch");
        let dest = dir.join("grows.bin");
        std::fs::write(&dest, vec![0u8; 4096]).unwrap();
        let mut sampler = Sampler::start(true, &[], &dest.display().to_string()).await;
        assert!(matches!(sampler, Sampler::Remote(_)), "no watcher started");

        let first = tokio::time::timeout(Duration::from_secs(10), sampler.sample())
            .await
            .expect("no sample arrived")
            .expect("the sample carried no size");
        assert!(first >= 4096, "{first} does not measure the destination");
        std::fs::write(&dest, vec![0u8; 4096 * 8]).unwrap();
        let grown = tokio::time::timeout(Duration::from_secs(10), sampler.sample())
            .await
            .expect("the watcher stopped sampling")
            .expect("the sample carried no size");
        assert!(
            grown > first,
            "{grown} did not follow the file: was {first}"
        );

        sampler.close();
        tokio::time::timeout(Duration::from_secs(10), sampler.reap())
            .await
            .expect("the watcher outlived its close");
        let Sampler::Remote(watcher) = &mut sampler else {
            unreachable!()
        };
        assert!(
            watcher.child.try_wait().unwrap().is_some(),
            "the watcher is still running after its stdin closed"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_size_already_known_skips_the_probe_but_not_the_zero_check() {
        let nowhere = vec!["definitely-not-a-binary".to_string()];
        assert_eq!(
            resolve_total(&nowhere, false, "/srv/x", Some(4096)).await,
            Some(4096)
        );
        assert_eq!(
            resolve_total(&nowhere, false, "/srv/x", Some(0)).await,
            None
        );
        let dir = scratch("empty");
        let empty = dir.join("nothing");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            resolve_total(&[], true, &empty.display().to_string(), None).await,
            None
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn progress_is_measured_from_what_was_already_there() {
        let step = |baseline: &mut Option<u64>, sampled| moved(sampled, baseline);

        let mut fresh = None;
        assert_eq!(step(&mut fresh, 0), 0);
        assert_eq!(step(&mut fresh, 4096), 4096);

        let mut overwrite = None;
        assert_eq!(step(&mut overwrite, 5_000), 0);
        assert_eq!(step(&mut overwrite, 0), 0);
        assert_eq!(step(&mut overwrite, 2_000), 2_000);
        assert_eq!(step(&mut overwrite, 9_000), 9_000);

        let mut retree = None;
        assert_eq!(step(&mut retree, 10_000), 0);
        assert_eq!(step(&mut retree, 9_900), 0);
        assert_eq!(step(&mut retree, 10_400), 500);
        assert_eq!(step(&mut retree, 9_800), 0);
        assert_eq!(step(&mut retree, 10_600), 800);
    }

    #[tokio::test]
    async fn a_destination_too_big_to_measure_stops_being_measured() {
        let dir = scratch("cap");
        for i in 0..8 {
            std::fs::write(dir.join(format!("f{i}")), b"x").unwrap();
        }
        let go = AtomicBool::new(false);
        assert_eq!(pvc::local_size_capped(&dir, 3, &go), pvc::Measure::TooBig);

        let mut sampler = Sampler::Local {
            path: dir.clone(),
            tick: tokio::time::interval(Duration::from_millis(1)),
            owed: Duration::ZERO,
            cap: 3,
            limit: WALK_LIMIT,
        };
        assert_eq!(sampler.sample().await, None);
        assert!(
            matches!(sampler, Sampler::Idle),
            "a tree that will never fit kept being walked"
        );

        let mut waiting = Sampler::Local {
            path: dir.join("not-yet"),
            tick: tokio::time::interval(Duration::from_millis(1)),
            owed: Duration::ZERO,
            cap: pvc::MAX_SIZE_ENTRIES,
            limit: WALK_LIMIT,
        };
        assert_eq!(waiting.sample().await, None);
        assert!(
            matches!(waiting, Sampler::Local { .. }),
            "the sampler gave up on a destination that was merely late"
        );
        assert_eq!(waiting.baseline().await, Some(0));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nothing_is_reported_after_the_result() {
        let dir = scratch("order");
        let src = dir.join("src.bin");
        std::fs::write(&src, vec![7u8; 4096]).unwrap();
        let dest = dir.join("dest.bin");
        let cp = format!(
            "i=0; while [ $i -lt 3 ]; do printf '%1024s' '' >> '{}'; i=$((i+1)); sleep 0.1; done",
            dest.display()
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        run_transfer(local_job(&cp, false, &src, &dest, tx)).await;

        let mut ended = false;
        while let Some(msg) = rx.recv().await {
            match msg {
                Msg::TransferDone { .. } => ended = true,
                Msg::TransferProgress { .. } => {
                    assert!(!ended, "progress arrived after the result");
                }
                _ => {}
            }
        }
        assert!(ended, "no result was ever sent");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_slow_walk_earns_a_rest_three_times_its_own_length() {
        assert_eq!(
            rest_after(Duration::from_millis(200)),
            Duration::from_millis(600)
        );
        assert_eq!(rest_after(Duration::ZERO), Duration::ZERO);
        assert_eq!(rest_after(WALK_LIMIT), WALK_LIMIT * 3);
    }

    #[test]
    fn a_walk_that_nobody_is_waiting_for_is_told_to_stop() {
        let flag = Arc::new(AtomicBool::new(false));
        {
            let _raised = Stop(flag.clone());
            assert!(!flag.load(Ordering::Relaxed));
        }
        assert!(
            flag.load(Ordering::Relaxed),
            "an abandoned walk was never told to stop"
        );
    }

    #[test]
    fn a_script_argv_keeps_the_path_out_of_the_script() {
        let exec = ["kubectl", "exec", "-i", "--"].map(String::from).to_vec();
        let argv = size_argv(&exec, "echo hi", "/pvc/a b'c\n");
        assert_eq!(&argv[..4], exec.as_slice());
        // `sh -c <script> sh <path>`: the path is $1, never text in $0's
        // script, so no name on a volume can close a quote in it.
        assert_eq!(&argv[4..7], ["sh", "-c", "echo hi"]);
        assert_eq!(argv[7], "sh");
        assert_eq!(argv[8], "/pvc/a b'c\n");
    }

    fn status() -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            std::os::unix::process::ExitStatusExt::from_raw(1 << 8)
        }
        #[cfg(windows)]
        {
            std::os::windows::process::ExitStatusExt::from_raw(1)
        }
    }

    #[test]
    fn a_copy_failure_reports_the_cause_not_kubectls_trailer() {
        // What kubectl actually prints when tar cannot write: the reason
        // first, then its own generic trailer.
        let stderr = "tar: can't open '/pvc/x': Read-only file system\n\
                      command terminated with exit code 2\n";
        assert_eq!(
            cp_error(stderr, &status()),
            "tar: can't open '/pvc/x': Read-only file system"
        );
        assert_eq!(
            cp_error("command terminated with exit code 2\n", &status()),
            "command terminated with exit code 2"
        );
        assert!(cp_error("  \n\n", &status()).contains("exited with"));
    }
}
