//! One answer to "is this still alive?", for every caller that needs it.
//!
//! Three separate questions live here because they share one hazard and must
//! share one bias:
//!
//!   * is OS process `pid` running (`pid_alive`, `pid_is_live`);
//!   * is a process really driving run `<id>` right now (`driver_alive`);
//!   * what does the run journal say about attempts that never closed
//!     (`open_attempts`, `node_times`, `lost_nodes`).
//!
//! The hazard is that a wrong "dead" is far worse than a wrong "alive". A
//! false "dead" lets a caller write a terminal event over work that is still
//! going on, or report a healthy node as `lost`; a false "alive" only leaves a
//! run that a later stop (or `apb doctor --run`) can still finalize. So every
//! rule here is biased toward "alive", and only a probe that positively
//! answers "there is no such process" may conclude otherwise.
//!
//! This module exists so that bias is written once. It previously lived
//! half in `stop.rs` (the `ps`-based probe) and half in `workdir.rs` (the raw
//! `kill -0`), and a second copy would have been the natural way to add
//! liveness to `run_status`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use serde::Serialize;

use crate::event::{Event, EventPayload};
use crate::state::{NodeStatus, RunState};

// ---------------------------------------------------------------------------
// Process liveness
// ---------------------------------------------------------------------------

/// A pid that could actually name a process, as the `i32` `kill(2)` wants.
///
/// `None` for values that cannot name one, and the distinction matters far
/// more than it looks: to `kill(2)`, the out-of-range values are not invalid,
/// they are WILDCARDS. `pid 0` means "every process in my group" and `-1`
/// means "every process I may signal". A `u32` pid above `i32::MAX` becomes
/// negative when narrowed - `u32::MAX` becomes exactly `-1` - so probing a
/// garbage pid asked "may I signal EVERYTHING?", got yes, and reported the
/// garbage pid as a running process.
///
/// A pid file holding an out-of-range or corrupt value therefore read as
/// permanently held, wedging the workdir with no way to reclaim it, which is
/// the bug this rejects. It is also why the narrowing must never be done
/// silently anywhere near a signal: with a real signal instead of the 0 used
/// here, the same truncation would have killed every process the user owns.
fn probeable_pid(pid: u32) -> Option<i32> {
    match i32::try_from(pid) {
        Ok(p) if p > 0 => Some(p),
        _ => None,
    }
}

/// The raw primitive: does process `pid` exist? Cheaper than `process_probe`
/// and enough where a pid cannot have been reused (the workdir lock, held for
/// the lifetime of one process). Anything that must survive pid reuse wants
/// `driver_alive` instead.
///
/// This is the `kill(pid, 0)` syscall, not a `kill -0` subprocess. The
/// subprocess form was both a portability hazard (BSD and procps-ng `kill`
/// disagree about argument parsing, as `proc.rs` and `detect.rs` record) and
/// unable to tell the module's three cases apart, because an exit code cannot
/// distinguish "no such process" from "could not ask".
///
/// The bias is the module's: only `ESRCH`, a positive "there is no such
/// process", counts as dead. `EPERM` means the process is there but not ours
/// to signal, which is alive; anything else is unknown, which is also alive.
/// Note this direction is a CHANGE - the old code's `.unwrap_or(false)` on a
/// failed spawn meant a host without a usable `kill` binary reported every pid
/// as dead, which is precisely the wrong-"dead" this module exists to prevent.
///
/// One caveat, so the bias is not oversold as strictly safer. On a NON-UNIX
/// host there is no probe at all, so every probeable pid resolves to "alive",
/// and for the workdir-lock caller that trades one permanent failure mode for
/// another: `workdir::acquire` would then refuse the workdir for any lock file
/// holding any positive number, with no self-healing path as the process it
/// names comes and goes. The escape is `--allow-shared-workdir`, which skips
/// the lock entirely. This is unreachable today - the release matrix is
/// aarch64/x86_64-darwin plus linux-gnu/linux-musl, with no Windows target -
/// and it is recorded here so that adding one is a deliberate decision rather
/// than a surprise.
pub fn pid_alive(pid: u32) -> bool {
    // Ahead of the platform split on purpose: a pid that cannot name a process
    // is dead everywhere, and the non-unix arm's "unknown means alive" must
    // not swallow that and hand back a permanently-held lock.
    let Some(pid) = probeable_pid(pid) else {
        return false;
    };
    #[cfg(unix)]
    {
        // SAFETY: `kill` takes no pointers and is async-signal-safe; signal 0
        // performs the existence and permission checks without delivering
        // anything. `pid` is known positive, so no wildcard can be reached.
        if unsafe { libc::kill(pid, 0) } == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        // No probe available: unknown, and unknown means alive.
        let _ = pid;
        true
    }
}

/// The answer to "what is process `pid`?". Deliberately three-valued: "the
/// probe says there is no such process" and "the probe could not tell us
/// anything" are very different facts, and collapsing them into `None` is what
/// would make a missing `ps` read as a dead driver.
pub(crate) enum Probe {
    Running(String),
    NotFound,
    Unknown,
}

/// What one `ps` invocation returned, reduced to what the shape judgment
/// needs. `None` from a `PsRun` means `ps` could not be spawned at all.
struct PsOutput {
    success: bool,
    stdout: String,
}

/// How a probe actually asks the OS. A parameter rather than a hard-coded
/// call so `classify`'s shape judgment and the self-probe guard can be tested
/// against a deliberately broken `ps` without mutating this process's `PATH`
/// (these tests run as threads of one binary, so an env change would leak
/// into every other test that spawns a process).
type PsRun<'a> = &'a dyn Fn(u32) -> Option<PsOutput>;

/// Runs the real `ps` named by `program`. Split from `run_ps` so a test can
/// point it at a stub binary that reproduces a reduced `ps`.
fn run_ps_program(program: &str, pid: u32) -> Option<PsOutput> {
    // A read-only or scenario process starts no program: the probe could
    // not ask, which is `Unknown`.
    if apb_core::process_mode::guard_program_start().is_err() {
        return None;
    }
    let out = Command::new(program)
        .args(["-o", "stat=", "-o", "args=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    Some(PsOutput {
        success: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
    })
}

fn run_ps(pid: u32) -> Option<PsOutput> {
    run_ps_program("ps", pid)
}

/// The shape judgment: what one `ps` answer means. Pure, and the fragile part
/// of this module - the "no such process" and "this ps rejected my arguments"
/// answers are genuinely indistinguishable here, which is what the self-probe
/// guard in `guarded_probe` exists to compensate for.
fn classify(out: Option<PsOutput>) -> Probe {
    // `ps` is missing or could not be spawned at all.
    let Some(out) = out else {
        return Probe::Unknown;
    };
    if !out.success {
        // The ordinary "no such process" answer: a non-zero exit with nothing
        // on stdout (the diagnostic goes to stderr). A non-zero exit that DID
        // print something is some other failure, and we do not guess.
        return if out.stdout.is_empty() {
            Probe::NotFound
        } else {
            Probe::Unknown
        };
    }
    // A successful probe that printed nothing also means no such process.
    if out.stdout.is_empty() {
        return Probe::NotFound;
    }
    let Some((stat, argv)) = out.stdout.split_once(char::is_whitespace) else {
        // Output we cannot parse: unknown, not dead.
        return Probe::Unknown;
    };
    // A zombie (`Z`) or a dead process (`X`, shown for an instant as it
    // goes) runs nothing any more.
    if stat.starts_with(['Z', 'X']) {
        return Probe::NotFound;
    }
    Probe::Running(argv.trim().to_string())
}

/// The shape judgment plus the self-probe guard.
///
/// The guard answers "is the `ps` on this host one we can believe?" by probing
/// a pid whose liveness we are certain of: our own. A `ps` that cannot see the
/// process asking the question cannot see anything.
///
/// It exists because of a specific failure mode. A busybox (or otherwise
/// reduced) `ps` rejects the `-o stat= -o args= -p <pid>` invocation outright:
/// it prints its usage to stderr and exits non-zero with an EMPTY stdout,
/// which is bit-for-bit the shape of the ordinary "no such process" answer.
/// Without this guard such a host classifies EVERY pid as dead, and a false
/// dead is the error that writes a terminal event over live work.
///
/// The guard is only consulted on the `NotFound` branch, which is an
/// optimization and not a change in meaning: `Running` and `Unknown` are
/// already safe verdicts (neither concludes "dead"), so a broken `ps` cannot
/// turn either of them into a harmful answer. `NotFound` is the only verdict
/// worth paying a second `ps` to double-check, and on a healthy host that
/// second call happens only for pids that really are gone.
fn guarded_probe(pid: u32, run: PsRun<'_>) -> Probe {
    // An impossible pid is `NotFound` without asking anyone. This is the same
    // rejection `pid_alive` makes, kept here so both probes classify a corrupt
    // pid file identically rather than inheriting whatever a given `ps` does
    // with an out-of-range argument. It cannot mask a live process: no such
    // value can name one.
    if probeable_pid(pid).is_none() {
        return Probe::NotFound;
    }
    match classify(run(pid)) {
        Probe::NotFound if !matches!(classify(run(std::process::id())), Probe::Running(_)) => {
            Probe::Unknown
        }
        other => other,
    }
}

pub(crate) fn process_probe(pid: u32) -> Probe {
    guarded_probe(pid, &run_ps)
}

/// Single-pid liveness with the module's bias: only a probe that positively
/// reports "no such process" counts as dead.
///
/// Unlike `driver_pid_is_live` this does NOT defend against pid reuse - it cannot,
/// because a bare pid carries no identity. Callers that hold a pid recorded
/// long ago and would take a destructive action on "dead" want the argv-aware
/// check; callers that only report a fact (`run_status`, `doctor --run`) want
/// this one.
pub fn pid_is_live(pid: u32) -> bool {
    // Our own pid needs no probing and cannot be a reused number.
    if pid == std::process::id() {
        return true;
    }
    !matches!(process_probe(pid), Probe::NotFound)
}

/// Whether `pid` is a live `apb` process. For a record naming an apb process
/// (the dashboard's `serve.lock`): a pid that was reused by an unrelated
/// program reads as gone. Biased toward "live" when the probe cannot tell.
pub fn apb_pid_is_live(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    match process_probe(pid) {
        Probe::NotFound => false,
        Probe::Unknown => true,
        Probe::Running(argv) => argv_program_is_apb(&argv),
    }
}

// ---------------------------------------------------------------------------
// Driver liveness
// ---------------------------------------------------------------------------

/// Is the process `pid`, read from `driver.pid`, really driving this run?
///
/// `driver.pid` alone cannot answer this. Drivers lead their own process group
/// and are reaped promptly, so their pids are released and REUSED: a bare
/// `kill -0` would happily succeed for a completely unrelated process that
/// inherited the number, and we would leave a dead run unfinalized forever.
/// The disambiguator is free: a detached driver's argv carries
/// `--run-id <id>`. Around that definitive signal the rule keeps the module's
/// bias toward "live".
///
/// Takes the pid the caller has ALREADY read: reading the file a second time
/// would let a drive that finishes cleanly between the two reads (and removes
/// the file) read as "there is a driver, and it is dead". Callers that want
/// the run's whole drive claim, parent-driven children included, use
/// [`driver_alive`].
pub fn driver_pid_is_live(pid: u32, run_id: &str) -> bool {
    // A drive running on a thread of THIS process (the CLI's synchronous run,
    // the in-process background drive) needs no probing and cannot be a
    // reused pid.
    if pid == std::process::id() {
        return true;
    }
    driver_verdict(run_id, process_probe(pid))
}

/// The driver rule applied to an already-obtained probe result. Separated from
/// the probing so the argv reasoning - and in particular the bias that an
/// unusable probe means "live" - is testable without a real process.
fn driver_verdict(run_id: &str, probe: Probe) -> bool {
    let argv = match probe {
        // The probe worked and the process is gone (or is a zombie, which
        // holds a pid but drives nothing). The only branch that may conclude
        // "dead" without knowing what the process is.
        Probe::NotFound => return false,
        // The probe itself did not work: no `ps` on this host, an unreadable
        // answer, a `ps` that failed its own self-probe. We know nothing, so
        // we assume the driver is alive.
        Probe::Unknown => return true,
        Probe::Running(argv) => argv,
    };
    if driver_argv_names_run(&argv, run_id) {
        // Definitive: this process is the detached driver of this very run.
        return true;
    }
    if argv.split_whitespace().any(|t| t == "__drive-run") {
        // A driver, but of some other run: our pid was reused.
        return false;
    }
    // Not a detached driver. Any other `apb` process may still be driving this
    // run on a thread (`apb run`, `apb mcp`), so we do not finalize behind its
    // back. Anything that is not `apb` at all is a reused pid.
    argv_program_is_apb(&argv)
}

/// Driver liveness as a three-valued answer for reporting: `None` when there
/// is no drive claim at all (nothing claims to be driving, which is the
/// normal state of a finished run), otherwise whether that claim holds.
///
/// `run_status` needs the distinction: "no drive in progress" and "the drive
/// that claimed this run is gone" look identical under a plain bool, and only
/// the second one is a problem.
///
/// Parent-driven children (issue #45 finding 10): a sub-playbook run driven
/// in-process by its parent does not own a dedicated driver process. Its
/// liveness follows the parent's drive (via `driven_by` and/or
/// `run.yaml`'s `parent_run`), so doctor/status never report a healthy child
/// as dead just because `driver.pid` named the parent process.
pub fn driver_alive(run_dir: &Path, run_id: &str) -> Option<bool> {
    // One read, then the verdict against that pid: see `driver_pid_is_live`
    // for why reading `driver.pid` twice reports a cleanly finished drive as a
    // dead one.
    if let Some(pid) = crate::driver::read_driver_pid(run_dir) {
        if driver_pid_is_live(pid, run_id) {
            return Some(true);
        }
        // Stale-looking pid on a parent-driven child: the file often names the
        // parent's process (legacy claim) or a reused number. Fall through to
        // the parent-drive check before calling the claim false.
        if let Some(v) = parent_driven_alive(run_dir) {
            return Some(v);
        }
        return Some(false);
    }
    parent_driven_alive(run_dir)
}

/// Whether a drive claims this run right now: a live `driver.pid`, or the
/// `driven_by` marker a parent's in-process drive of it holds, with that
/// parent live. Unlike [`driver_alive`], the `parent_run` of its run config
/// alone does not count: a parked child (its drive returned to the parent,
/// which drives on) is driven by nobody while its parent is live.
pub(crate) fn drive_claimed(run_dir: &Path, run_id: &str) -> bool {
    if crate::driver::read_driver_pid(run_dir).is_some_and(|pid| driver_pid_is_live(pid, run_id)) {
        return true;
    }
    let Some(parent_id) = crate::driver::read_driven_by(run_dir) else {
        return false;
    };
    let Some(parent_dir) = run_dir.parent().map(|p| p.join(&parent_id)) else {
        return false;
    };
    parent_dir.is_dir() && driver_alive(&parent_dir, &parent_id) == Some(true)
}

/// Whether this run is driven in-process by a live parent drive.
///
/// `Some(true)` / `Some(false)` when a parent relationship is known;
/// `None` when this run has no parent (top-level, or no claim either way).
fn parent_driven_alive(run_dir: &Path) -> Option<bool> {
    let parent_id = crate::driver::read_driven_by(run_dir).or_else(|| {
        crate::run_config::read_run_config(run_dir)
            .ok()
            .and_then(|c| c.parent_run)
    })?;
    let parent_dir = run_dir.parent()?.join(&parent_id);
    if !parent_dir.is_dir() {
        // Parent run directory gone: the relationship is recorded but nothing
        // can be driving through it.
        return Some(false);
    }
    // Recurse: a nested child of a nested child follows the same rule. Depth
    // is bounded by MAX_SUBPLAYBOOK_DEPTH, so this cannot stack overflow on a
    // well-formed tree.
    match driver_alive(&parent_dir, &parent_id) {
        // Parent has an active drive claim.
        Some(v) => Some(v),
        // Parent has no claim of its own either. A finished parent cannot be
        // driving this child; report dead rather than "no claim" so a
        // non-terminal orphaned child is not invisible.
        None => Some(false),
    }
}

/// Does this command line belong to the detached driver of `run_id`?
///
/// Compared token by token rather than as a substring: `--run-id stopflow-12`
/// is a prefix of `--run-id stopflow-123456`, so a substring test would let a
/// stop of the short run mistake the long run's driver for its own and report
/// a live driver that is in fact driving something else. Both the
/// `--run-id X` and `--run-id=X` spellings are accepted; the engine only ever
/// spawns the former, but reading argv is a loose contract.
fn driver_argv_names_run(argv: &str, run_id: &str) -> bool {
    let mut tokens = argv.split_whitespace();
    while let Some(tok) = tokens.next() {
        if tok == "--run-id" {
            return tokens.next() == Some(run_id);
        }
        if let Some(value) = tok.strip_prefix("--run-id=") {
            return value == run_id;
        }
    }
    false
}

fn argv_program_is_apb(argv: &str) -> bool {
    argv.split_whitespace()
        .next()
        .and_then(|p| p.rsplit('/').next())
        .is_some_and(|name| name == "apb" || name.starts_with("apb-") || name.starts_with("apb."))
}

// ---------------------------------------------------------------------------
// Attempt liveness, read off the journal
// ---------------------------------------------------------------------------

/// An attempt journaled as started that never wrote a matching
/// `attempt_finished`. On a healthy run the newest node has exactly one of
/// these while its agent works; on a crashed run it is the fingerprint of the
/// work that was in flight when the process died.
#[derive(Debug, Clone)]
pub struct OpenAttempt {
    pub node: String,
    /// The list item the attempt runs, for an item of a list node.
    pub item: Option<String>,
    pub attempt: u32,
    /// The agent pid captured at spawn. `None` for old journals and for paths
    /// that do not journal the spawn, in which case liveness is unknowable.
    pub pid: Option<u32>,
    /// Epoch milliseconds of the `attempt_started` event.
    pub started_ms: u128,
    /// Monotonic journal sequence of the `attempt_started` event. Preferred
    /// over `started_ms` for ordering against later journal entries: two
    /// events can share a wall-clock millisecond, but seq never ties.
    pub started_seq: u64,
    /// The drive journaled `attempt_exited`: it saw the process exit and is
    /// finishing the attempt (issue #107).
    pub exited: bool,
}

/// Every attempt still open at the end of the journal, ordered by node,
/// item, then attempt number. Mirrors the `open` set inside `RunState::fold`; kept
/// separate because the fold deliberately throws away the pid and the
/// timestamp, which are exactly what liveness needs.
pub fn open_attempts(events: &[Event]) -> Vec<OpenAttempt> {
    type Key = (String, Option<String>, u32);
    let key = |k: crate::exec_key::ExecKey<'_>, attempt: u32| -> Key {
        (k.node.to_string(), k.item_owned(), attempt)
    };
    let mut open: BTreeMap<Key, OpenAttempt> = BTreeMap::new();
    for e in events {
        match &e.payload {
            p @ EventPayload::AttemptStarted { attempt, pid, .. } => {
                let k = crate::exec_key::ExecKey::of_started(p).expect("an attempt_started");
                open.insert(
                    key(k, *attempt),
                    OpenAttempt {
                        node: k.node.to_string(),
                        item: k.item_owned(),
                        attempt: *attempt,
                        pid: *pid,
                        started_ms: e.ts,
                        started_seq: e.seq,
                        exited: false,
                    },
                );
            }
            p @ EventPayload::AttemptExited { attempt, .. } => {
                let k = crate::exec_key::ExecKey::of_exited(p).expect("an attempt_exited");
                if let Some(a) = open.get_mut(&key(k, *attempt)) {
                    a.exited = true;
                }
            }
            p @ EventPayload::AttemptFinished { attempt, .. } => {
                let k = crate::exec_key::ExecKey::of_finished(p).expect("an attempt_finished");
                open.remove(&key(k, *attempt));
            }
            // A node that reported a verdict closes every attempt it had: the
            // fold does the same, and an `attempt_finished` can be missing on
            // paths that only journal the node-level outcome.
            EventPayload::NodeFinished { node, .. } => {
                open.retain(|(n, _, _), _| n != node);
            }
            _ => {}
        }
    }
    open.into_values().collect()
}

/// Per-node timings surfaced by `run_status`. Without these "is it stuck or
/// working?" is unanswerable from the API: the journal carries the timestamps,
/// but nothing exposed them.
#[derive(Debug, Clone, Serialize)]
pub struct NodeTimes {
    /// Epoch milliseconds of the node's most recent `node_started`.
    pub started_ms: u64,
    /// How long the node's currently open attempt has been running. `None`
    /// when the node has no open attempt (it finished, or never spawned one).
    pub attempt_age_ms: Option<u64>,
    /// The pid of that open attempt. `None` when there is no open attempt, or
    /// when the journal recorded none.
    pub attempt_pid: Option<u32>,
    /// True when the node's currently open attempt has been flagged as running
    /// past its `expected_duration` (a stall anomaly was journaled for it, spec
    /// 2026-07-21). Lets a `run_status` caller tell a normally-slow attempt from
    /// one the engine already considers anomalously overrun. `false` when there
    /// is no open attempt or none was flagged.
    pub past_estimate: bool,
}

/// Timings for every node the journal has ever started, keyed by node id.
///
/// `attempt_age_ms` is measured against wall-clock now, so it grows between
/// two reads of a live run - which is the whole point: a caller polling
/// `run_status` can see progress without any heartbeat mechanism.
pub fn node_times(events: &[Event]) -> BTreeMap<String, NodeTimes> {
    let now = apb_core::clock::now_ms();
    let mut started: BTreeMap<String, u128> = BTreeMap::new();
    for e in events {
        if let EventPayload::NodeStarted { node, .. } = &e.payload {
            started.insert(node.clone(), e.ts);
        }
    }
    // The highest-numbered open attempt per node wins. `open_attempts` yields
    // `(node, attempt)` in ascending order, so the last insert for a node is
    // its highest attempt number. A node has one open attempt at a time in
    // practice (a retry closes the previous one), and where a journal ever
    // showed two, the higher attempt number is the later work.
    let mut latest: BTreeMap<String, &OpenAttempt> = BTreeMap::new();
    let opens = open_attempts(events);
    for a in &opens {
        latest.insert(a.node.clone(), a);
    }
    started
        .into_iter()
        .map(|(node, ts)| {
            let open = latest.get(&node);
            // Past-estimate flag (spec 2026-07-21): a stall anomaly the drive
            // journaled during THIS open attempt, i.e. a `SupervisorAction` with
            // the stall action after the attempt's start. Scope by journal seq
            // (not wall-clock ms): a retry can share a millisecond with the
            // prior attempt's stall action, and that stale anomaly must never
            // mark the fresh open attempt.
            let past_estimate = open.is_some_and(|a| {
                events.iter().any(|e| {
                    if let EventPayload::SupervisorAction {
                        action,
                        node: Some(n),
                        ..
                    } = &e.payload
                    {
                        action.as_str() == crate::stall::STALL_ACTION
                            && *n == node
                            && e.seq > a.started_seq
                    } else {
                        false
                    }
                })
            });
            let times = NodeTimes {
                started_ms: clamp_ms(ts),
                attempt_age_ms: open.map(|a| clamp_ms(now.saturating_sub(a.started_ms))),
                attempt_pid: open.and_then(|a| a.pid),
                past_estimate,
            };
            (node, times)
        })
        .collect()
}

/// Epoch/duration milliseconds narrowed to the `u64` the API reports. The
/// journal stores `u128`; saturating rather than wrapping keeps a corrupt or
/// absurd timestamp from presenting as a small, plausible number.
fn clamp_ms(ms: u128) -> u64 {
    u64::try_from(ms).unwrap_or(u64::MAX)
}

/// The status string reported for a node whose attempt pid is provably gone.
/// Deliberately not a `NodeStatus` variant: the fold is pure and replayable
/// from the journal alone, while this verdict depends on the machine's process
/// table at read time and would not survive a replay.
///
/// The reaper is how that verdict becomes replayable when it matters: a drive
/// starting over a run dir writes the process-table judgment into the journal
/// once, as an `attempt_finished { status: "interrupted" }`, and from then on
/// every reader folds the same fact without probing anything (spec 2026-08-05
/// section 2.4). `lost` remains what a run that nobody is driving reports.
pub const LOST: &str = "lost";

/// Every open attempt whose process is provably gone while its node has not
/// reported a verdict: the work no process is doing any more, however the
/// journal reads.
///
/// This is the ONE rule behind two answers. [`lost_nodes`] reports it (which
/// nodes are lost), and the drive's entry reaper acts on it (which attempts to
/// journal closed as interrupted, spec 2026-08-05 section 2.4), which needs the
/// attempt NUMBER as well as the node. Two copies of the predicate would be two
/// places for the module's bias to drift, and the reaper is the consumer that
/// writes to the journal - the one that must never be more eager than the
/// reporter.
///
/// The three ways an attempt escapes this set, in the module's bias order:
///
///   * its node already reported a verdict - a finished node is not lost or
///     reapable whatever its old pids are doing;
///   * it carries NO pid (`pid: None`) - old journals and paths that do not
///     journal the spawn, where death is simply unknowable, and unknown is not
///     dead;
///   * its pid reads live, including every "the probe could not tell us"
///     answer (see [`pid_is_live`]). A live agent pid also means another driver
///     may still own this run, so the reaper must leave it alone and let the
///     workdir lock and the driver claim decide ownership.
pub fn dead_open_attempts(events: &[Event]) -> Vec<OpenAttempt> {
    let state = RunState::fold(events);
    open_attempts(events)
        .into_iter()
        .filter(|a| {
            // Only nodes the journal still shows as in flight. A node that
            // reported a verdict is not lost whatever its old pids are doing.
            !state
                .nodes
                .get(&a.node)
                .copied()
                .unwrap_or(NodeStatus::Pending)
                .is_finished()
        })
        .filter(|a| a.pid.is_some_and(|pid| !pid_is_live(pid)))
        .collect()
}

/// Nodes whose journaled attempt pid is dead while the node has not reported a
/// verdict: work that no process is doing any more, however the journal reads.
///
/// This is what the production incident needed and did not have. An attempt
/// that crashes without writing `attempt_finished` leaves the node reading as
/// in-flight forever, and the only way to tell that apart from a long-running
/// agent was `ps` and transcript forensics.
///
/// An attempt with no journaled pid is never reported lost: unknown is not
/// dead. Neither is one whose pid the probe cannot resolve. See
/// [`dead_open_attempts`] for the full rule.
pub fn lost_nodes(events: &[Event]) -> BTreeSet<String> {
    dead_open_attempts(events)
        .into_iter()
        .map(|a| a.node)
        .collect()
}

/// Nodes whose open attempt's process is gone but whose drive journaled the
/// exit itself (`attempt_exited`) and is finishing the attempt: reading its
/// status file, running its `success_check` (issue #107). Under a live drive
/// these are in flight, not lost; the reporting functions below apply that
/// only when the caller knows the drive claim holds. The entry reaper still
/// sees them in [`dead_open_attempts`]: a new drive only starts once the old
/// one is gone, and then nothing will finish them.
pub fn finishing_nodes(events: &[Event]) -> BTreeSet<String> {
    dead_open_attempts(events)
        .into_iter()
        .filter(|a| a.exited)
        .map(|a| a.node)
        .collect()
}

/// [`lost_nodes`] as a reader with the run's drive claim should report them:
/// under a live drive, an attempt the drive itself saw exit is being finished,
/// not lost.
fn reported_lost_nodes(events: &[Event], driver_alive: Option<bool>) -> BTreeSet<String> {
    let mut lost = lost_nodes(events);
    if driver_alive == Some(true) {
        let finishing = finishing_nodes(events);
        lost.retain(|n| !finishing.contains(n));
    }
    lost
}

/// Nodes whose currently open attempt process is still alive. The pure fold
/// maps an open `attempt_started` to `interrupted` (crash-shape for offline
/// readers); live reporting must re-promote those nodes to running so an
/// healthy in-flight agent never flaps to interrupted (issue #45 finding 9).
pub fn live_open_nodes(events: &[Event]) -> BTreeSet<String> {
    let lost = lost_nodes(events);
    open_attempts(events)
        .into_iter()
        .filter(|a| !lost.contains(&a.node))
        .filter(|a| a.pid.is_some_and(pid_is_live))
        .map(|a| a.node)
        .collect()
}

/// Run status for live reporting: pure fold plus the process-table overlay.
///
/// Deliberately pure - a plain fold over `events` plus the two facts the
/// caller already had to compute to answer any liveness question at all.
/// Callers that only need the finding-9 repair may pass `waiting: false` and
/// `driver_alive: None`, since neither is consulted unless the first repair
/// already failed to explain a pure `Interrupted`.
///
/// An open attempt with a live pid forces `running` even when the pure fold
/// said `interrupted` (issue #45 finding 9). Terminal and paused pure-fold
/// outcomes are left alone.
///
/// A second repair (issue #102.4 cause B) covers a run parked on a wait/signal
/// park - a `wait_for` node, a pending `human_review`, a pending question, or a
/// supervisor wake. None of those has a live open attempt for `live_open_nodes`
/// to point at (an agent-driven park's own attempt, if it had one, already
/// journaled its finish before the park began), so the finding-9 repair above
/// can never fire for them: whatever left the pure fold `Interrupted` (an open
/// attempt elsewhere in the run whose pid was never journaled, and so is never
/// reaped - see `only_a_provably_dead_attempt_is_reapable`) stands forever,
/// even while the run is legitimately parked and being actively driven. When
/// the caller reports the run is currently `waiting` on a node and nothing
/// else in the journal is provably dead (`lost_nodes` empty) and `driver_alive`
/// is `Some(true)`, that open work IS the park, not a crash, so this also
/// re-promotes to `running`. `lost_nodes` itself is unchanged by this - a
/// genuinely dead attempt still blocks the repair, and so does an absent or
/// dead driver claim (`driver_alive` other than `Some(true)`).
///
/// `driver_alive` must be the caller's own `liveness::driver_alive(run_dir,
/// run_id)` result (or the equivalent computed elsewhere), NOT
/// `driver_pid_is_live`: a sub-playbook child never writes
/// its own `driver.pid` (it writes `driven_by`, and follows its parent's
/// drive claim - see `driver_alive`'s own doc), so a plain pid check reads a
/// perfectly healthy, parent-driven child as driverless and this repair would
/// never fire for it.
///
/// A third repair (issue #107) covers the window between an agent process
/// exiting and the drive journaling its `AttemptFinished`, while the drive
/// reads the status file and runs `success_check`. The pid is gone, so the
/// attempt is in `lost_nodes`; but the drive journaled `AttemptExited` when it
/// saw the exit, so under a live drive claim (`driver_alive == Some(true)`)
/// that attempt is being finished and the run reads `running`. An exited pid
/// without that event, or under a claim that is absent or dead, is still
/// reported as it was: real information about a crash.
///
/// A provably dead drive claim (`driver_alive == Some(false)`) wins over both
/// repairs and over a pure `running`: the only process that could ever write
/// this run's next event is gone, so whatever the journal last said, the run
/// is `interrupted` until someone resumes it. Without this, a driver that died
/// between two nodes left no open attempt behind, the fold kept reading
/// `running`, and every wait on the run blocked until its own timeout.
pub fn reported_run_status(
    events: &[Event],
    waiting: bool,
    driver_alive: Option<bool>,
) -> crate::state::RunStatus {
    use crate::state::RunStatus;
    let state = RunState::fold(events);
    let pure = state.run_status;
    if pure.is_terminal() || pure == RunStatus::Paused {
        return pure;
    }
    // A released driver let go on purpose: the run waits for its deferred
    // retry, it was not interrupted.
    if state.released.is_some() && driver_alive != Some(true) {
        return RunStatus::Running;
    }
    if driver_alive == Some(false) {
        return RunStatus::Interrupted;
    }
    if !matches!(pure, RunStatus::Interrupted) {
        return pure;
    }
    if !live_open_nodes(events).is_empty() {
        return RunStatus::Running;
    }
    // Issue #107: the agent exited and the live drive is finishing the attempt.
    if driver_alive == Some(true) && !finishing_nodes(events).is_empty() {
        return RunStatus::Running;
    }
    let parked_on_wait = waiting
        && reported_lost_nodes(events, driver_alive).is_empty()
        && matches!(driver_alive, Some(true));
    if parked_on_wait {
        return RunStatus::Running;
    }
    pure
}

/// Per-node status string for live reporting: pure fold, with `lost` for a
/// dead attempt pid and `running` for a live open attempt that the pure fold
/// would otherwise call `interrupted` (issue #45 finding 9).
///
/// `driver_alive` is the run's drive claim, as for [`reported_run_status`].
/// When it is provably dead, a node still reading `running` becomes
/// `interrupted`, like the run: no process will journal its verdict. Without
/// this, a node whose work never journaled a pid (a script node, a spawn that
/// recorded none) read `running` forever under an `interrupted` run, because
/// only a journaled pid can make a node `lost`.
pub fn reported_node_statuses(
    events: &[Event],
    driver_alive: Option<bool>,
) -> BTreeMap<String, String> {
    let state = RunState::fold(events);
    let lost = reported_lost_nodes(events, driver_alive);
    let mut live = live_open_nodes(events);
    if driver_alive == Some(true) {
        live.extend(finishing_nodes(events));
    }
    let driver_dead = driver_alive == Some(false);
    state
        .nodes
        .iter()
        .map(|(k, v)| {
            let status = if lost.contains(k) {
                LOST
            } else if driver_dead && (live.contains(k) || *v == NodeStatus::Running) {
                NodeStatus::Interrupted.as_str()
            } else if live.contains(k) {
                NodeStatus::Running.as_str()
            } else {
                v.as_str()
            };
            (k.clone(), status.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // A scenario process starts no program: the process probe could not
    // ask, which reads as no answer, and the stub `ps` never runs.
    #[cfg(unix)]
    apb_core::scenario_test! {
        fn a_scenario_process_probes_no_process() at Quick, root => {
            use std::os::unix::fs::PermissionsExt as _;
            let ps = root.join("ps");
            let ran = root.join("ps.ran");
            std::fs::write(&ps, format!("#!/bin/sh\n: > '{}'\necho 'S sleep'\n", ran.display())).unwrap();
            std::fs::set_permissions(&ps, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(run_ps_program(ps.to_str().unwrap(), std::process::id()).is_none());
            assert!(!ran.exists(), "ps ran");
        }
    }

    fn ev(seq: u64, ts: u128, payload: EventPayload) -> Event {
        Event { seq, ts, payload }
    }

    fn attempt_started(node: &str, attempt: u32, pid: Option<u32>) -> EventPayload {
        EventPayload::AttemptStarted {
            item: None,
            node: node.into(),
            attempt,
            agent: "stub".into(),
            soul_delivery: None,
            skills_mode: None,
            pid,
            spawn_ms: None,
            model: None,
            workdir: None,
            transcript: None,
            token: None,
            isolation: None,
            exec: None,
            cloud: None,
        }
    }

    #[test]
    fn only_an_apb_program_counts_as_a_possible_driver() {
        assert!(argv_program_is_apb("/usr/local/bin/apb run demo"));
        assert!(argv_program_is_apb("apb mcp"));
        assert!(!argv_program_is_apb("/bin/zsh -l"));
        assert!(!argv_program_is_apb("apbx run demo"));
        assert!(!argv_program_is_apb(""));
    }

    #[test]
    fn the_current_process_is_always_a_live_driver() {
        let dir = tempfile::tempdir().unwrap();
        apb_core::fsutil::atomic_write(
            &crate::driver::driver_pid_path(dir.path()),
            std::process::id().to_string().as_bytes(),
        )
        .unwrap();
        assert_eq!(driver_alive(dir.path(), "any-run"), Some(true));
    }

    #[test]
    fn run_id_is_matched_as_a_token_not_a_prefix() {
        assert!(driver_argv_names_run(
            "/usr/bin/apb __drive-run --root /w --run-id stopflow-12",
            "stopflow-12"
        ));
        assert!(driver_argv_names_run(
            "/usr/bin/apb __drive-run --run-id=stopflow-12 --resume",
            "stopflow-12"
        ));
        // The bug this guards: a prefix must not pass for the longer id.
        assert!(!driver_argv_names_run(
            "/usr/bin/apb __drive-run --root /w --run-id stopflow-123456",
            "stopflow-12"
        ));
        assert!(!driver_argv_names_run("/usr/bin/apb mcp", "stopflow-12"));
    }

    #[test]
    fn a_probe_that_cannot_answer_never_concludes_dead() {
        // A live pid this test certainly owns.
        assert!(matches!(
            process_probe(std::process::id()),
            Probe::Running(_)
        ));
        // `ps` answering "no such process" is the one case that means dead.
        assert!(matches!(process_probe(u32::MAX), Probe::NotFound));
    }

    #[test]
    fn a_zombie_or_dead_process_is_not_running() {
        let answer = |stdout: &str| {
            classify(Some(PsOutput {
                success: true,
                stdout: stdout.to_string(),
            }))
        };
        assert!(matches!(answer("Z+ [apb] <defunct>"), Probe::NotFound));
        assert!(matches!(answer("X apb __drive-run"), Probe::NotFound));
        assert!(matches!(answer("Ss apb __drive-run"), Probe::Running(_)));
    }

    #[test]
    fn the_self_probe_guard_trusts_a_working_ps() {
        // The guard's premise: on any host where these tests run, `ps` can see
        // the process asking. If this ever fails, every `NotFound` on this host
        // degrades to `Unknown` and nothing is ever declared dead - which is
        // the safe direction, and exactly what the guard is for.
        assert!(matches!(
            classify(run_ps(std::process::id())),
            Probe::Running(_)
        ));
    }

    /// Writes an executable stub that reproduces a reduced (busybox-style)
    /// `ps`: it rejects the invocation, prints its usage to stderr, and exits
    /// non-zero with an EMPTY stdout.
    ///
    /// A stub binary rather than a `PATH` shadow on purpose. These tests run
    /// as threads of a single binary, so mutating `PATH` would leak into every
    /// other test that spawns a process and make the suite flaky; passing the
    /// program path explicitly exercises the same real spawn with no global
    /// state.
    #[cfg(unix)]
    fn broken_ps_stub(dir: &Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("ps");
        std::fs::write(
            &path,
            "#!/bin/sh\necho \"usage: ps [-aAdefjlmrSTvwXx]\" >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[cfg(unix)]
    #[test]
    fn a_reduced_ps_is_indistinguishable_from_no_such_process() {
        // The fragile judgment, stated as a test: on its own, one answer from a
        // broken `ps` reads exactly like "this pid is dead". Everything the
        // guard does is justified by this assertion holding.
        let dir = tempfile::tempdir().unwrap();
        let stub = broken_ps_stub(dir.path());
        assert!(matches!(
            classify(run_ps_program(&stub, std::process::id())),
            Probe::NotFound
        ));
    }

    #[cfg(unix)]
    #[test]
    fn the_self_probe_guard_downgrades_a_broken_ps_to_unknown() {
        // The guard's engaged branch. With a `ps` that answers "not found" for
        // every pid - including the live one asking - the guard must refuse to
        // believe the verdict and degrade to Unknown.
        let dir = tempfile::tempdir().unwrap();
        let stub = broken_ps_stub(dir.path());
        let run = |pid: u32| run_ps_program(&stub, pid);

        // Our own pid: certainly alive, and a broken `ps` must not call it dead.
        assert!(matches!(
            guarded_probe(std::process::id(), &run),
            Probe::Unknown
        ));
        // An arbitrary other pid gets the same protection.
        assert!(matches!(guarded_probe(4242, &run), Probe::Unknown));
    }

    #[test]
    fn an_unusable_probe_leaves_the_driver_live() {
        // The consequence that matters: Unknown must resolve to "live", so a
        // host with a reduced `ps` never finalizes a run that is still working.
        assert!(driver_verdict("any-run", Probe::Unknown));
        // A working probe still concludes dead when the process is really gone.
        assert!(!driver_verdict("any-run", Probe::NotFound));
        // And a working probe that finds another run's driver rejects it.
        assert!(!driver_verdict(
            "mine",
            Probe::Running("/usr/bin/apb __drive-run --run-id other".into())
        ));
    }

    #[test]
    fn a_healthy_probe_still_reports_a_dead_pid_dead() {
        // The guard must not blunt the real verdict on a working host: an
        // impossible pid is still NotFound through the full guarded path.
        assert!(matches!(guarded_probe(u32::MAX, &run_ps), Probe::NotFound));
    }

    #[test]
    fn the_pid_taking_rule_never_consults_the_pid_file() {
        // The fix behind `driver_pid_is_live`: a caller that has already read
        // `driver.pid` gets its verdict from the pid it holds, so a drive that
        // finishes and removes the file mid-check cannot flip a live verdict
        // into "stale pid file". Here the file does not exist at all and the
        // verdict is still driven purely by the pid.
        let dir = tempfile::tempdir().unwrap();
        assert!(driver_pid_is_live(std::process::id(), "any-run"));
        // The file-reading entry point, on the same directory, correctly says
        // there is no driver - which is what a second read would have returned.
        assert_eq!(driver_alive(dir.path(), "any-run"), None);
    }

    #[test]
    fn a_missing_pid_file_means_no_driver() {
        let dir = tempfile::tempdir().unwrap();
        // Reported as "nothing claims this run", not as "the claim is false".
        assert_eq!(driver_alive(dir.path(), "any-run"), None);
    }

    #[test]
    fn our_own_pid_is_live_and_an_impossible_pid_is_not() {
        assert!(pid_is_live(std::process::id()));
        assert!(!pid_is_live(u32::MAX));
        assert!(pid_alive(std::process::id()));
    }

    /// A pid that cannot name a process must read as DEAD, through both
    /// probes, for every impossible value.
    ///
    /// This is the regression test for a bug that wedged the workdir. A pid
    /// file holding a corrupt or out-of-range value read as "held by a running
    /// process" forever, and there was no way to reclaim it. The cause is that
    /// the out-of-range values are not rejected by `kill(2)` - they are
    /// WILDCARDS. `u32::MAX` narrows to `-1`, "every process I may signal",
    /// which succeeds; `0` means "my own process group", which also succeeds.
    /// So the probe asked "may I signal everything?", got yes, and called the
    /// garbage pid alive.
    ///
    /// It was invisible on macOS, where BSD `kill(1)` rejected the argument
    /// before it ever reached the syscall, and only surfaced on Linux, where
    /// procps-ng `kill(1)` passed it through to be narrowed. Probing by
    /// syscall makes the behaviour identical on both, which is exactly why the
    /// range check has to be explicit rather than delegated to a `kill` binary.
    #[test]
    fn a_pid_that_cannot_name_a_process_is_dead_not_alive() {
        for pid in [0, u32::MAX, u32::MAX - 1, (i32::MAX as u32) + 1] {
            assert!(
                !pid_alive(pid),
                "pid {pid} cannot name a process, so pid_alive must not report it running"
            );
            assert!(
                !pid_is_live(pid),
                "pid {pid} cannot name a process, so pid_is_live must not report it running"
            );
            assert!(
                matches!(process_probe(pid), Probe::NotFound),
                "pid {pid} cannot name a process, so the probe must answer NotFound"
            );
        }
        // The largest pid that IS representable stays probeable: the rejection
        // must be of impossible values, not of large ones.
        assert!(probeable_pid(i32::MAX as u32).is_some());
        assert!(probeable_pid(1).is_some());
    }

    /// The rejection must not have broadened into "unknown means dead", which
    /// is the failure mode this whole module is biased against: a pid that is
    /// merely unreadable, or a probe that cannot answer, still resolves to
    /// alive.
    #[test]
    fn an_unanswerable_probe_still_resolves_to_alive() {
        // `Unknown` is never a "dead" verdict for the driver rule ...
        assert!(driver_verdict("any-run", Probe::Unknown));
        // ... and a real, live, foreign pid is reported alive by the raw
        // primitive even though it is not ours and carries no identity.
        //
        // Reaped through a guard rather than by a `kill` after the assertion:
        // a failing assertion unwinds straight past that line and leaks the
        // `sleep` for its full 30 seconds.
        struct Reaped(std::process::Child);
        impl Drop for Reaped {
            fn drop(&mut self) {
                let _ = self.0.kill();
                // Bounded: the child has just been SIGKILLed.
                let _ = self.0.wait();
            }
        }

        // `sleep` itself, not `sh -c "sleep 30"`: dash forks the command
        // instead of replacing itself, so killing the shell left the
        // `sleep` holding the test's output pipes (nextest's LEAK).
        let child = Reaped(
            std::process::Command::new("sleep")
                .arg("30")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn a live child"),
        );
        assert!(
            pid_alive(child.0.id()),
            "a live foreign pid must read as alive"
        );
    }

    #[test]
    fn an_attempt_is_open_until_it_or_its_node_finishes() {
        let events = vec![
            ev(0, 100, attempt_started("a", 1, Some(7))),
            ev(1, 200, attempt_started("b", 1, Some(8))),
            ev(
                2,
                300,
                EventPayload::AttemptFinished {
                    item: None,
                    rejected_for: None,
                    rejection_fingerprint: None,
                    stalled: false,
                    output_truncated: Vec::new(),
                    transcript_incomplete: false,
                    node: "a".into(),
                    attempt: 1,
                    status: "succeeded".into(),
                    duration_ms: None,
                    session: None,
                    summary: None,
                    rejected_output: None,
                    partial_output: None,
                    failure_kind: None,
                    usage: None,
                },
            ),
        ];
        let open = open_attempts(&events);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].node, "b");
        assert_eq!(open[0].pid, Some(8));
        assert_eq!(open[0].started_ms, 200);
    }

    #[test]
    fn a_node_verdict_closes_its_attempts_even_without_attempt_finished() {
        // The finish-answer path journals no `attempt_finished`; a node that
        // reported a verdict must not keep an attempt open forever.
        let events = vec![
            ev(0, 100, attempt_started("a", 1, Some(7))),
            ev(
                1,
                200,
                EventPayload::node_finished("a", "succeeded", 1, String::new()),
            ),
        ];
        assert!(open_attempts(&events).is_empty());
    }

    #[test]
    fn node_times_carry_the_last_start_and_a_growing_age() {
        let now = apb_core::clock::now_ms();
        let events = vec![
            ev(
                0,
                1_000,
                EventPayload::NodeStarted {
                    node: "a".into(),
                    attempt: 1,
                },
            ),
            // A loop re-entry: the LAST start is the one that matters.
            ev(
                1,
                5_000,
                EventPayload::NodeStarted {
                    node: "a".into(),
                    attempt: 2,
                },
            ),
            ev(2, now.saturating_sub(50), attempt_started("a", 2, Some(9))),
        ];
        let times = node_times(&events);
        let a = times.get("a").expect("a started, so it has times");
        assert_eq!(a.started_ms, 5_000);
        assert_eq!(a.attempt_pid, Some(9));
        assert!(
            a.attempt_age_ms.is_some_and(|age| age >= 50),
            "an attempt opened 50ms ago must report at least that age"
        );
    }

    #[test]
    fn a_node_without_an_open_attempt_has_null_attempt_fields() {
        let events = vec![ev(
            0,
            1_000,
            EventPayload::NodeStarted {
                node: "a".into(),
                attempt: 1,
            },
        )];
        let a = node_times(&events).remove("a").expect("a started");
        assert_eq!(a.attempt_age_ms, None);
        assert_eq!(a.attempt_pid, None);
    }

    #[test]
    fn a_dead_attempt_pid_makes_the_node_lost() {
        let events = vec![
            ev(
                0,
                1_000,
                EventPayload::NodeStarted {
                    node: "a".into(),
                    attempt: 1,
                },
            ),
            ev(1, 2_000, attempt_started("a", 1, Some(u32::MAX))),
        ];
        assert!(lost_nodes(&events).contains("a"));
    }

    #[test]
    fn an_attempt_without_a_pid_is_never_lost() {
        // Unknown is not dead: old journals carry no pid, and reporting those
        // nodes as lost would be a false terminal verdict on every legacy run.
        let events = vec![
            ev(
                0,
                1_000,
                EventPayload::NodeStarted {
                    node: "a".into(),
                    attempt: 1,
                },
            ),
            ev(1, 2_000, attempt_started("a", 1, None)),
        ];
        assert!(lost_nodes(&events).is_empty());
    }

    /// A pid that was genuinely valid and is now free: spawn, wait, reap, and
    /// use that number (`docs/TESTING-GUIDELINES.md`). The impossible values
    /// used by the tests above exercise the range rejection instead, which is a
    /// different code path in both `kill(2)` and `ps`.
    fn reaped_child_pid() -> u32 {
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn a throwaway child to borrow a pid from");
        let pid = child.id();
        // Bounded by construction: `exit 0` cannot fail to exit.
        child.wait().expect("reap the throwaway child");
        pid
    }

    /// The reap decision, on the three boundaries that matter (spec 2026-08-05
    /// section 2.4). Only a plausible-but-absent pid is reapable; the two
    /// unprovable cases are left alone, and the reapable answer carries the
    /// attempt NUMBER the reaper needs to close it.
    #[test]
    fn only_a_provably_dead_attempt_is_reapable() {
        let started = |node: &str, pid: Option<u32>| {
            vec![
                ev(
                    0,
                    1_000,
                    EventPayload::NodeStarted {
                        node: node.into(),
                        attempt: 3,
                    },
                ),
                ev(1, 2_000, attempt_started(node, 3, pid)),
            ]
        };

        // Dead pid: reapable, with the attempt number carried through.
        let dead = started("a", Some(reaped_child_pid()));
        let reapable = dead_open_attempts(&dead);
        assert_eq!(reapable.len(), 1);
        assert_eq!(reapable[0].node, "a");
        assert_eq!(reapable[0].attempt, 3);

        // No pid: death cannot be proven, so the attempt stays open.
        assert!(dead_open_attempts(&started("a", None)).is_empty());

        // A live pid: never reaped - another driver may still own this run.
        assert!(
            dead_open_attempts(&started("a", Some(std::process::id()))).is_empty(),
            "a live attempt pid must never be reaped"
        );

        // The reporter and the reaper answer the same question.
        assert_eq!(
            lost_nodes(&dead).into_iter().collect::<Vec<_>>(),
            vec!["a".to_string()]
        );
    }

    #[test]
    fn a_live_attempt_pid_is_never_lost() {
        let events = vec![
            ev(
                0,
                1_000,
                EventPayload::NodeStarted {
                    node: "a".into(),
                    attempt: 1,
                },
            ),
            ev(1, 2_000, attempt_started("a", 1, Some(std::process::id()))),
        ];
        assert!(lost_nodes(&events).is_empty());
    }

    #[test]
    fn a_finished_node_is_never_lost() {
        // Its old attempt pid is certainly gone, but the node reported a
        // verdict, so there is nothing lost about it.
        let events = vec![
            ev(0, 1_000, attempt_started("a", 1, Some(u32::MAX))),
            ev(
                1,
                2_000,
                EventPayload::node_finished("a", "succeeded", 1, String::new()),
            ),
        ];
        assert!(lost_nodes(&events).is_empty());
    }

    /// A retry whose `AttemptStarted` lands in the same millisecond as the
    /// prior attempt's stall action must not inherit that stall as
    /// `past_estimate`. Ordering must use journal seq, not wall-clock ms.
    #[test]
    fn past_estimate_keys_on_seq_not_same_millisecond_timestamp() {
        let same_ms = 10_000_u128;
        let events = vec![
            ev(
                0,
                1_000,
                EventPayload::NodeStarted {
                    node: "a".into(),
                    attempt: 1,
                },
            ),
            ev(1, 2_000, attempt_started("a", 1, Some(11))),
            // Prior attempt stalls; timestamp collides with the retry start.
            ev(
                2,
                same_ms,
                EventPayload::SupervisorAction {
                    action: crate::stall::STALL_ACTION.into(),
                    node: Some("a".into()),
                    detail: "attempt 1 past estimate".into(),
                },
            ),
            ev(
                3,
                3_000,
                EventPayload::AttemptFinished {
                    item: None,
                    rejected_for: None,
                    rejection_fingerprint: None,
                    stalled: false,
                    output_truncated: Vec::new(),
                    transcript_incomplete: false,
                    node: "a".into(),
                    attempt: 1,
                    status: "failed".into(),
                    duration_ms: None,
                    session: None,
                    summary: None,
                    rejected_output: None,
                    partial_output: None,
                    failure_kind: None,
                    usage: None,
                },
            ),
            // Fresh retry shares the stall action's millisecond.
            ev(4, same_ms, attempt_started("a", 2, Some(12))),
        ];
        let a = node_times(&events).remove("a").expect("node a");
        assert!(
            !a.past_estimate,
            "stale stall from a prior attempt must not mark a same-ms retry"
        );

        // A stall journaled after the new AttemptStarted still flags it.
        let mut with_fresh_stall = events;
        with_fresh_stall.push(ev(
            5,
            same_ms + 1,
            EventPayload::SupervisorAction {
                action: crate::stall::STALL_ACTION.into(),
                node: Some("a".into()),
                detail: "attempt 2 past estimate".into(),
            },
        ));
        let a = node_times(&with_fresh_stall).remove("a").expect("node a");
        assert!(
            a.past_estimate,
            "a stall after the open AttemptStarted must mark past_estimate"
        );
    }

    /// Issue #45 finding 9: pure fold says interrupted for an open attempt,
    /// but a live pid must report as running at the status surface.
    #[test]
    fn live_open_attempt_reports_running_not_interrupted() {
        let live = std::process::id();
        let events = vec![
            ev(
                0,
                1000,
                EventPayload::RunStarted {
                    playbook: "p".into(),
                    version: "1.0.0".into(),
                    definition: None,
                    external_data: false,
                },
            ),
            ev(
                1,
                2000,
                EventPayload::NodeStarted {
                    node: "a".into(),
                    attempt: 1,
                },
            ),
            ev(2, 3000, attempt_started("a", 1, Some(live))),
        ];
        // Pure fold still captures the crash shape for offline readers.
        assert_eq!(
            RunState::fold(&events).run_status,
            crate::state::RunStatus::Interrupted
        );
        assert_eq!(
            RunState::fold(&events).nodes.get("a"),
            Some(&NodeStatus::Interrupted)
        );
        // Live reporting re-promotes. `waiting`/`driver_alive` are never
        // consulted for this path: the live-open-attempt repair returns
        // before either is read, which is exactly why the function takes them
        // as plain facts rather than a run dir - a caller with neither on
        // hand yet can still ask the question honestly.
        assert_eq!(
            reported_run_status(&events, false, None),
            crate::state::RunStatus::Running
        );
        assert_eq!(
            reported_node_statuses(&events, None)
                .get("a")
                .map(String::as_str),
            Some("running")
        );
        assert!(live_open_nodes(&events).contains("a"));
        assert!(!lost_nodes(&events).contains("a"));
    }

    /// Writes a minimal run snapshot (`playbook.yaml`) so `progress::from_run_dir`
    /// can resolve a `wait` node's status, plus - when `driver_pid` is `Some` -
    /// a `driver.pid` naming that pid as the run's driver claim. `None` leaves
    /// no `driver.pid` at all, the "nothing claims to drive this run" shape.
    fn write_wait_run_snapshot(run_dir: &Path, driver_pid: Option<u32>) {
        std::fs::create_dir_all(run_dir).unwrap();
        std::fs::write(
            run_dir.join("playbook.yaml"),
            r#"
schema: 2
id: p
name: p
version: 1.0.0
defaults: { profile: x }
nodes:
  - { id: a, type: agent_task, profile: x, prompt: "go" }
  - { id: w, type: wait, wait_for: { type: webhook, key: k }, timeout_seconds: 3600 }
edges:
  - { from: a, to: w }
"#,
        )
        .unwrap();
        if let Some(pid) = driver_pid {
            apb_core::fsutil::atomic_write(
                &crate::driver::driver_pid_path(run_dir),
                pid.to_string().as_bytes(),
            )
            .unwrap();
        }
    }

    /// The event shape shared by every wait-park test below: node `a`'s
    /// attempt is left open with an unknowable pid (the shape a spawn path
    /// that never journals a pid leaves behind - never reaped, per
    /// `only_a_provably_dead_attempt_is_reapable`), while the run has
    /// genuinely moved on to node `w`, parked waiting for its webhook.
    fn wait_park_events() -> Vec<Event> {
        vec![
            ev(
                0,
                1000,
                EventPayload::RunStarted {
                    playbook: "p".into(),
                    version: "1.0.0".into(),
                    definition: None,
                    external_data: false,
                },
            ),
            ev(
                1,
                2000,
                EventPayload::NodeStarted {
                    node: "a".into(),
                    attempt: 1,
                },
            ),
            ev(2, 2500, attempt_started("a", 1, None)),
            ev(
                3,
                3000,
                EventPayload::NodeStarted {
                    node: "w".into(),
                    attempt: 1,
                },
            ),
            ev(
                4,
                3100,
                EventPayload::WaitStarted {
                    node: "w".into(),
                    kind: "webhook".into(),
                },
            ),
        ]
    }

    /// Issue #102.4 cause B: a run whose only open work is a wait/signal park
    /// has no live open attempt for `live_open_nodes` to point at, so the
    /// finding-9 repair above never fires for it and the pure `Interrupted`
    /// used to stand. The widened repair must read this as `Running`.
    ///
    /// This is the exact predicate `reported_run_status` implements, pinned
    /// directly against the pure `(waiting, driver_alive)` facts - the
    /// disk-reading glue that PRODUCES those facts for a live driver is
    /// pinned separately below (`a_run_parked_on_a_wait_reads_waiting_and_a_live_driver_from_disk`).
    #[test]
    fn a_run_parked_on_a_wait_with_a_live_driver_reports_running() {
        let events = wait_park_events();
        // Pure fold: an unresolved, unreapable open attempt on `a` still forces
        // the whole run Interrupted, even though the drive has moved on to `w`.
        assert_eq!(
            RunState::fold(&events).run_status,
            crate::state::RunStatus::Interrupted
        );
        // No live pid anywhere in the journal: the finding-9 repair cannot fire.
        assert!(live_open_nodes(&events).is_empty());
        assert!(lost_nodes(&events).is_empty());

        assert_eq!(
            reported_run_status(&events, true, Some(true)),
            crate::state::RunStatus::Running,
            "a run parked on a wait with a live driver must report running, not interrupted"
        );
    }

    /// The glue a real caller runs: `progress::from_run_dir` must actually
    /// report `waiting_on` for the parked `w` node, and `liveness::driver_alive`
    /// (the parent-aware check every call site is required to use - NOT
    /// a bare pid check) must actually report the live driver claim as
    /// `Some(true)`, so the facts fed into the pure predicate above are the
    /// real ones a caller would compute.
    #[test]
    fn a_run_parked_on_a_wait_reads_waiting_and_a_live_driver_from_disk() {
        let events = wait_park_events();
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        write_wait_run_snapshot(&run_dir, Some(std::process::id()));

        let waiting = crate::progress::from_run_dir(&run_dir, &events)
            .is_some_and(|p| p.waiting_on.is_some());
        assert!(waiting, "progress must report the run waiting on `w`");
        let driver = driver_alive(&run_dir, "r1");
        assert_eq!(driver, Some(true));

        assert_eq!(
            reported_run_status(&events, waiting, driver),
            crate::state::RunStatus::Running
        );
    }

    /// Companion: no regression of driverless discovery when NOTHING claims
    /// to be driving the run at all (`driver.pid` absent, `driver_alive`
    /// returns `None`). The widened repair must not fire: this is exactly the
    /// driverless run `driver_alive`/`driver_dead` exists to surface.
    #[test]
    fn a_run_parked_on_a_wait_with_no_driver_claim_still_reports_interrupted() {
        let events = wait_park_events();
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        write_wait_run_snapshot(&run_dir, None);

        // No driver.pid at all: nothing claims to be driving this run.
        let driver = driver_alive(&run_dir, "r1");
        assert_eq!(driver, None);
        let waiting = crate::progress::from_run_dir(&run_dir, &events)
            .is_some_and(|p| p.waiting_on.is_some());

        assert_eq!(
            reported_run_status(&events, waiting, driver),
            crate::state::RunStatus::Interrupted,
            "a wait park with no driver claim at all must not be repaired to running"
        );
    }

    /// Companion: no regression of driverless discovery when a driver DID
    /// claim this run and that claim is now provably dead - the arm the
    /// pid-absent test above does not exercise. `u32::MAX` is a pid
    /// `probeable_pid` rejects deterministically (out of `i32` range), so
    /// `driver_alive` resolves it to `Some(false)`, not `None`.
    #[test]
    fn a_run_parked_on_a_wait_with_a_dead_driver_still_reports_interrupted() {
        let events = wait_park_events();
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        write_wait_run_snapshot(&run_dir, Some(u32::MAX));

        let driver = driver_alive(&run_dir, "r1");
        assert_eq!(
            driver,
            Some(false),
            "an impossible pid must resolve to a provably dead driver claim"
        );
        let waiting = crate::progress::from_run_dir(&run_dir, &events)
            .is_some_and(|p| p.waiting_on.is_some());

        assert_eq!(
            reported_run_status(&events, waiting, driver),
            crate::state::RunStatus::Interrupted,
            "a wait park with a dead driver must not be repaired to running"
        );
    }

    /// Issue #45 finding 10: a child with no driver.pid but a live parent
    /// drive must report driver_alive true (parent-driven, not dead).
    #[test]
    fn parent_driven_child_follows_parent_driver_liveness() {
        let tmp = tempfile::tempdir().unwrap();
        let runs = tmp.path().join(".apb/runs");
        let parent_dir = runs.join("parent-1");
        let child_dir = runs.join("child-1");
        std::fs::create_dir_all(&parent_dir).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();

        // Parent owns a live driver.pid (this process).
        apb_core::fsutil::atomic_write(
            &crate::driver::driver_pid_path(&parent_dir),
            std::process::id().to_string().as_bytes(),
        )
        .unwrap();
        // Child is nested: driven_by + parent_run, no driver.pid of its own.
        apb_core::fsutil::atomic_write(&crate::driver::driven_by_path(&child_dir), b"parent-1")
            .unwrap();
        crate::run_config::write_run_config(
            &child_dir,
            &crate::run_config::RunConfig {
                parent_run: Some("parent-1".into()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(driver_alive(&child_dir, "child-1"), Some(true));
        assert_eq!(driver_alive(&parent_dir, "parent-1"), Some(true));
    }

    /// Issue #45 finding 10 transitional: child still has parent pid in
    /// driver.pid (legacy claim) but parent_run is set and parent is live.
    #[test]
    fn legacy_child_driver_pid_naming_parent_still_reads_alive_via_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let runs = tmp.path().join(".apb/runs");
        let parent_dir = runs.join("parent-2");
        let child_dir = runs.join("child-2");
        std::fs::create_dir_all(&parent_dir).unwrap();
        std::fs::create_dir_all(&child_dir).unwrap();

        apb_core::fsutil::atomic_write(
            &crate::driver::driver_pid_path(&parent_dir),
            std::process::id().to_string().as_bytes(),
        )
        .unwrap();
        // Legacy shape: child driver.pid holds an impossible/stale pid that
        // fails the own-run argv check. parent_run still saves the verdict.
        apb_core::fsutil::atomic_write(
            &crate::driver::driver_pid_path(&child_dir),
            u32::MAX.to_string().as_bytes(),
        )
        .unwrap();
        crate::run_config::write_run_config(
            &child_dir,
            &crate::run_config::RunConfig {
                parent_run: Some("parent-2".into()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(driver_alive(&child_dir, "child-2"), Some(true));
    }

    /// Issue #107: an attempt whose pid is gone reads `running` only when the
    /// drive journaled `attempt_exited` for it AND the drive claim holds. The
    /// same exit without that event, or under a claim that is absent or dead,
    /// is still a crash to report; and the entry reaper still sees the
    /// attempt, since a new drive only starts once the old one is gone.
    #[test]
    fn an_exited_attempt_reads_running_only_under_a_live_drive_that_journaled_it() {
        use crate::state::RunStatus;
        let started = vec![
            ev(
                0,
                1_000,
                EventPayload::NodeStarted {
                    node: "a".into(),
                    attempt: 1,
                },
            ),
            ev(1, 2_000, attempt_started("a", 1, Some(u32::MAX))),
        ];
        let mut exited = started.clone();
        exited.push(ev(
            2,
            3_000,
            EventPayload::AttemptExited {
                item: None,
                node: "a".into(),
                attempt: 1,
            },
        ));
        let cases = [
            (&exited, Some(true), RunStatus::Running, "running"),
            (&exited, None, RunStatus::Interrupted, LOST),
            (&exited, Some(false), RunStatus::Interrupted, LOST),
            (&started, Some(true), RunStatus::Interrupted, LOST),
        ];
        for (events, driver, run, node) in cases {
            assert_eq!(
                reported_run_status(events, false, driver),
                run,
                "{driver:?} exited={}",
                events.len() == 3
            );
            assert_eq!(
                reported_node_statuses(events, driver)
                    .get("a")
                    .map(String::as_str),
                Some(node),
                "{driver:?} exited={}",
                events.len() == 3
            );
        }
        assert_eq!(dead_open_attempts(&exited).len(), 1, "still reapable");
    }
}
