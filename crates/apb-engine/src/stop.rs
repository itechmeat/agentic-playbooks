//! Stopping a run for real.
//!
//! Posting `Control::Abort` to `runs/<id>/control.jsonl` used to be the whole
//! story, and it was not enough in two ways:
//!
//!   * The drive loop only reads control at the boundary BETWEEN nodes, so an
//!     abort could not touch an agent that was already running. A supervisor
//!     watching an agent burn through a doomed retry loop had no way to stop
//!     it short of killing the driver process. `StopWatcher` fixes that: every
//!     drive spawns one, it polls control.jsonl a few times a second, and on a
//!     pending Abort it sets the run-level cancel flag that `run_cancellable`
//!     already honors - which kills the in-flight agent's process tree. The
//!     drive loop then applies the Abort at the boundary exactly as it always
//!     has. The watcher NEVER touches the persisted control cursor: cursor
//!     advancement is effect-first and drive-owned, and the abort is applied
//!     once, by the drive loop.
//!
//!   * A run whose driver has crashed reads `running` forever, because the
//!     only thing that ever writes a terminal event is the drive loop that no
//!     longer exists. `stop_run` closes that hole: when nothing is driving the
//!     run any more, it appends `RunAborted` itself.
//!
//! `StopWatcher` produces two outputs, and they are deliberately two separate
//! flags rather than one:
//!
//!   * `cancel` - set on Abort only. It is the kill signal (`run_cancellable`,
//!     `run_script` and `wait_backoff` all poll it to tear down in-flight
//!     work) and it is also read by `control_apply.rs` as "an Abort is
//!     pending": seeing it set there appends `RunAborted`. Both readings
//!     require the flag to mean Abort and only Abort.
//!   * `halt` - set on Abort OR Pause. It means "admit no new work" (stop
//!     picking up further chunks of a batch) without claiming the run is
//!     aborting. A Pause must never touch `cancel`: latching it on a pause
//!     would make `control_apply` treat a pause as an abort-in-progress and
//!     terminate the run, which is exactly the bug a single shared flag would
//!     cause.
//!
//! A batch member cannot poll `cancel`/`halt` directly: it only ever sees a
//! batch-local `&AtomicBool` (handed down as a bare pointer into
//! `adapter.run_cancellable`, `run_script` and `wait_backoff`, four agent
//! impls, `proc.rs` and `script.rs`), so the run-level `cancel` has no way to
//! reach it by itself. `CancelFanout` fixes that from the setter's side: every
//! batch-local flag registers itself with the fanout, and `fire()` latches
//! every registered flag through one code path, including a flag registered
//! after the fire already happened.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::control::{Control, post_control, read_control_after, write_control_cursor};
use crate::error::EngineError;
use crate::event::{Event, EventLog, EventPayload, read_all_for_stop};
use crate::pause::interrupt::Graceful;
use crate::pause::kind::PauseBy;
use crate::state::{RunState, RunStatus};

/// The reason recorded for an abort that came through `stop_run`, so an
/// operator reading the journal can tell it from a supervisor abort.
const STOP_REASON: &str = "stop requested";

/// The reason `abort_children` journals on every child of an aborted
/// parent (the interventions fold counts it as an engine action, not an
/// operator action of the child). Public so the interventions test can pin
/// its spelling to this constant without an import between the modules.
pub const PARENT_ABORTED_REASON: &str = "parent aborted";

/// Serializes `stop_run`'s read-check-append over the run journal against
/// another `stop_run` racing it: without it two concurrent stops of the same
/// dead run could both observe a non-terminal state and both append
/// `RunAborted`. Defined in the leaf [`crate::run_lock`].
pub use crate::run_lock::EVENT_LOCK;

/// What a `stop_run` call actually did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// A live driver owns this run. The abort is posted; that driver's watcher
    /// interrupts the in-flight node and its drive loop writes the terminal
    /// event.
    SignaledLiveDriver,
    /// Nothing was driving the run any more, so this call wrote the terminal
    /// `RunAborted` itself.
    FinalizedDeadRun,
    /// The run was already terminal, so this call wrote no terminal event.
    ///
    /// Note that this does NOT always mean nothing happened. On the common
    /// path the run was terminal on entry and the call is a pure no-op. It is
    /// also returned when the run turned terminal under us - a driver
    /// finalizing between our first journal read and the re-check we do
    /// immediately before finalizing - and on that path the abort has already
    /// been posted to control.jsonl and propagated to sub-playbook children.
    /// What the variant promises is only this: no terminal event was written
    /// by us, because the run already had one.
    AlreadyTerminal,
    /// The stop's condition ([`StopRequest::due`]) did not hold on the
    /// journal read under the event lock: nothing was posted or written.
    NotDue,
}

/// The condition of an engine stop, checked on the journal under the event
/// lock ([`StopRequest::due`]).
pub type StopDue<'a> = &'a dyn Fn(&[Event]) -> bool;

/// What a stop says and how it treats the attempts in flight.
pub struct StopRequest<'a> {
    /// Who stopped the run; journaled on its `run_aborted`.
    pub by: PauseBy,
    /// The reason journaled on the `run_aborted`.
    pub reason: &'a str,
    /// Kill the attempts in flight with SIGTERM and a grace period, as a
    /// `--now` pause does, instead of at once. The attempts still close as
    /// aborted.
    pub graceful: bool,
    /// Checked on the journal read under the event lock, before anything is
    /// posted; `false` is [`StopOutcome::NotDue`] and nothing is written.
    /// `None` for a person's stop. With it set the event lock is required.
    pub due: Option<StopDue<'a>>,
}

impl StopOutcome {
    /// Stable machine-facing name, for the MCP tool and the CLI.
    pub fn as_str(self) -> &'static str {
        match self {
            StopOutcome::SignaledLiveDriver => "signaled_live_driver",
            StopOutcome::FinalizedDeadRun => "finalized_dead_run",
            StopOutcome::AlreadyTerminal => "already_terminal",
            StopOutcome::NotDue => "not_due",
        }
    }
}

fn is_terminal(status: RunStatus) -> bool {
    status.is_terminal()
}

/// Stops a run: posts `Control::Abort`, and - only when no process is driving
/// the run any more - finalizes it on the spot.
///
/// The two halves are deliberately exclusive. If a driver is alive, IT owns the
/// terminal event: writing one here as well would double-apply the abort and
/// race the driver's own journal writes. If no driver is alive, nobody else
/// ever will, so this call has to do it or the run stays `running` forever.
///
/// A run that is terminal on entry short-circuits before anything is posted.
/// A run that BECOMES terminal while we work returns `AlreadyTerminal` too,
/// but by then the abort has been posted and propagated to children - see the
/// variant's own documentation.
pub fn stop_run(root: &Path, run_id: &str) -> Result<StopOutcome, EngineError> {
    stop_run_by(root, run_id, PauseBy::Operator)
}

/// [`stop_run`] journaled as made `by` someone other than a person: the
/// engine stopping an eval repetition past its limit. A stop a person did
/// not make is news to whoever is notified about the run's end.
pub fn stop_run_by(root: &Path, run_id: &str, by: PauseBy) -> Result<StopOutcome, EngineError> {
    stop_run_with(
        root,
        run_id,
        &StopRequest {
            by,
            reason: STOP_REASON,
            graceful: false,
            due: None,
        },
    )
}

/// [`stop_run_by`] with its own reason and kill: the one stop path.
pub fn stop_run_with(
    root: &Path,
    run_id: &str,
    req: &StopRequest<'_>,
) -> Result<StopOutcome, EngineError> {
    let by = req.by;
    if !apb_core::registry::is_safe_segment(run_id) {
        return Err(EngineError::NotFound(format!("run `{run_id}`")));
    }
    let run_dir = root.join(".apb/runs").join(run_id);
    if !run_dir.is_dir() {
        return Err(EngineError::NotFound(format!("run `{run_id}`")));
    }

    // A person's stop is best effort, like every other lock_dir caller in
    // the tree: a lock we could not take must not stop an operator from
    // stopping a run. A stop decided on the journal (`due`) needs the lock:
    // without it a resume could commit between the decision and the stop;
    // it tries again on its next poll.
    #[cfg(any(test, feature = "testing"))]
    if req.due.is_some() {
        crate::deadline_hooks::at(crate::deadline_hooks::Hook::StopBeforeLock, &run_dir);
    }
    let _lock = match req.due {
        Some(_) => Some(apb_core::fsutil::lock_dir(&run_dir, EVENT_LOCK)?),
        None => apb_core::fsutil::lock_dir(&run_dir, EVENT_LOCK).ok(),
    };

    // An event a newer apb wrote does not block a stop (see
    // `read_all_for_stop`): this first read warns about it, the later ones
    // stay quiet.
    let events = read_all_for_stop(&run_dir, true)?;
    if is_terminal(RunState::fold(&events).run_status) {
        return Ok(StopOutcome::AlreadyTerminal);
    }
    if let Some(due) = req.due {
        if !due(&events) {
            return Ok(StopOutcome::NotDue);
        }
        #[cfg(any(test, feature = "testing"))]
        crate::deadline_hooks::at(crate::deadline_hooks::Hook::StopDecided, &run_dir);
    }

    let seq = post_control(
        &run_dir,
        Control::Abort {
            reason: req.reason.into(),
            by: Some(by),
            graceful: req.graceful,
        },
    )?;
    // An operator stop of a parent must reach the children that are blocking
    // it, exactly as `run_cancel` does.
    abort_children(root, run_id, by, req.graceful)?;

    // The same drive-claim answer every status surface reports: a sub-playbook
    // child is driven in-process by its parent and owns no `driver.pid`, so a
    // bare pid check would call it driverless and write over a live drive.
    // A parked run is driven only by a drive that claims it: a child whose
    // drive returned to its parent is not driven by that live parent.
    let driven = if crate::pause::clock::parked(&events).is_some() {
        crate::liveness::drive_claimed(&run_dir, run_id)
    } else {
        crate::liveness::driver_alive(&run_dir, run_id) == Some(true)
    };
    if driven {
        return Ok(StopOutcome::SignaledLiveDriver);
    }

    // Nothing is driving this run. Re-read the journal before writing to it:
    // the drive loop does not take this lock, and it appends its terminal
    // event just BEFORE dropping `driver.pid`. A stop that read the journal
    // ahead of that append and the pid file after the removal would otherwise
    // stamp a redundant `RunAborted` onto a run that had in fact just
    // finished cleanly.
    if is_terminal(RunState::fold(&read_all_for_stop(&run_dir, false)?).run_status) {
        // The abort we just posted has nothing left to do, and the driver that
        // just finalized this run owns the cursor for everything it applied.
        // Mark our own entry consumed so a later resume of a run that finished
        // on its own does not trip over a stale stop command.
        write_control_cursor(&run_dir, seq)?;
        return Ok(StopOutcome::AlreadyTerminal);
    }

    // Apply the abort ourselves: the terminal event, and NOTHING else.
    //
    // This is the replay option of the scalar-cursor trade-off documented on
    // `write_control_cursor`. Advancing the cursor here would mark every entry
    // queued ahead of our Abort applied, and on this path the driver died
    // without applying any of them - so a crashed driver plus `apb note` plus
    // `apb stop` plus `apb resume` silently lost the note. The replay is
    // self-limiting: the next drive re-reads the abort through the drive
    // loop's own Abort arm, which advances the cursor, so it happens once.
    let mut log = EventLog::open_for_stop(&run_dir)?;
    log.append(EventPayload::RunAborted {
        reason: req.reason.into(),
        by: Some(by),
    })?;
    crate::run_end::record(&run_dir);
    // A run paused with `--keep-lock` (issue #200) gives its lock back.
    crate::workdir::release_paused(root, run_id);
    Ok(StopOutcome::FinalizedDeadRun)
}

/// Posts Abort to every non-terminal sub-playbook child of `run_id`, recursively
/// (spec C). Best-effort per child; a child that no longer exists is skipped.
/// This is how an operator abort of the parent reaches a child that is blocking
/// the parent (e.g. a child paused on human_review): the child's own drive loop
/// scans its control.jsonl at every iteration boundary and returns Aborted, which
/// the parent maps to a failed node. Each child's abort is journaled as made
/// `by` whoever stopped the parent, so a person's stop is not news to them
/// in the children either.
/// A graceful parent stop is graceful in its children too.
pub(crate) fn abort_children(
    root: &Path,
    run_id: &str,
    by: PauseBy,
    graceful: bool,
) -> Result<(), EngineError> {
    let run_dir = root.join(".apb/runs").join(run_id);
    let events = read_all_for_stop(&run_dir, false)?;
    for e in &events {
        if let EventPayload::ChildRunStarted { run_id: child, .. } = &e.payload {
            let child_dir = root.join(".apb/runs").join(child);
            if !child_dir.is_dir() {
                continue;
            }
            let child_events = read_all_for_stop(&child_dir, false)?;
            if is_terminal(RunState::fold(&child_events).run_status) {
                continue;
            }
            // A parked child (a quota pause handed back to its parent, a
            // released drive) has no driver to apply a posted abort, and
            // `apb resume --all` never wakes a child: it is ended through
            // the one stop path, decided under its event lock while it is
            // still parked (a resume that committed first is signalled
            // instead), and its own children with it.
            if crate::pause::clock::parked(&child_events).is_some() {
                let still_parked =
                    |ev: &[crate::event::Event]| crate::pause::clock::parked(ev).is_some();
                match stop_run_with(
                    root,
                    child,
                    &StopRequest {
                        by,
                        reason: PARENT_ABORTED_REASON,
                        graceful,
                        due: Some(&still_parked),
                    },
                ) {
                    Ok(StopOutcome::NotDue) => {}
                    Ok(_) => continue,
                    Err(e) => {
                        eprintln!("apb: warning: failed to stop parked child run `{child}`: {e}")
                    }
                }
            }
            {
                // Best-effort per child (a child that raced to terminal or lost
                // its dir must not block the parent abort), but no longer
                // silent: a failed post is logged with the child run id so an
                // operator can tell an un-propagated abort from a clean one
                // (review I7/R1-I9). apb-engine has no tracing facility, so this
                // is an eprintln, matching the progress/snapshot warnings.
                if let Err(e) = crate::control::post_control(
                    &child_dir,
                    Control::Abort {
                        reason: PARENT_ABORTED_REASON.into(),
                        by: Some(by),
                        graceful,
                    },
                ) {
                    eprintln!("apb: warning: failed to post abort to child run `{child}`: {e}");
                }
                abort_children(root, child, by, graceful)?;
            }
        }
    }
    Ok(())
}

/// How long the watcher waits between control.jsonl reads. Fast enough that an
/// operator perceives the stop as immediate, slow enough that a long run costs
/// a handful of file reads per second.
const WATCH_INTERVAL: Duration = Duration::from_millis(200);
/// The interval is slept in slices this size so a finishing drive never waits
/// a full interval for the watcher to notice it should stop.
const WATCH_SLICE: Duration = Duration::from_millis(25);

/// Sleeps `d` in [`WATCH_SLICE`]s: `false` as soon as `stop` is set.
fn nap(stop: &AtomicBool, d: Duration) -> bool {
    let mut slept = Duration::ZERO;
    while slept < d {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(WATCH_SLICE);
        slept += WATCH_SLICE;
    }
    true
}

/// How long a test holds a watcher's first poll back, so a stop reaches the
/// drive only through its own reads in that time
/// (`APB_TEST_STOP_WATCH_DELAY_MS`). Zero outside test builds.
fn first_poll_held_back() -> Duration {
    #[cfg(any(test, feature = "testing"))]
    {
        crate::env_duration::millis("APB_TEST_STOP_WATCH_DELAY_MS").unwrap_or_default()
    }
    #[cfg(not(any(test, feature = "testing")))]
    {
        Duration::ZERO
    }
}

/// Flags that must all latch the moment the run-level stop fires.
///
/// A batch member polls ONE flag, the batch-local `cancel` its siblings share,
/// because that flag travels all the way into `adapter.run_cancellable`,
/// `run_script` and `wait_backoff` as a bare `&AtomicBool`. Rather than ripple a
/// token type through the adapter trait and every agent impl, the SETTER fans
/// out: the watcher fires once and every registered flag latches through one
/// code path.
///
/// Registration is race-free: a flag registered after the stop already fired
/// latches on registration, which is exactly the window a batch formed during
/// an abort would otherwise fall into.
#[derive(Default)]
pub(crate) struct CancelFanout {
    inner: std::sync::Mutex<FanoutInner>,
    /// The `--now` pause fanout (issue #200) and the graceful abort fanout:
    /// every flag it latches is marked graceful of this kind
    /// (`pause::interrupt`), so its kill site terminates the work with
    /// SIGTERM and a grace period instead of a bare SIGKILL.
    graceful: Option<Graceful>,
    /// The pause and graceful abort fanouts a stop fanout hands node kill
    /// flags to as well, via [`CancelFanout::register_pausable`].
    pausable: Vec<Arc<CancelFanout>>,
}

#[derive(Default)]
struct FanoutInner {
    fired: bool,
    flags: Vec<Arc<AtomicBool>>,
}

impl CancelFanout {
    pub(crate) fn register(self: &Arc<Self>, flag: &Arc<AtomicBool>) -> FanoutGuard {
        let mut inner = self.inner.lock().expect("cancel fanout mutex poisoned");
        if inner.fired {
            self.latch(flag);
        }
        inner.flags.push(Arc::clone(flag));
        drop(inner);
        FanoutGuard {
            fanout: Arc::clone(self),
            flag: Arc::clone(flag),
            also: Vec::new(),
        }
    }

    /// Registers the kill flag of ONE node's execution with this stop fanout
    /// and with its `--now` pause fanout (issue #200), so both an Abort and a
    /// `--now` pause kill that node. A batch-wide flag must not use this: a
    /// pause latching it would read as a won `join: any` and write the queued
    /// members off as cancelled.
    pub(crate) fn register_pausable(self: &Arc<Self>, flag: &Arc<AtomicBool>) -> FanoutGuard {
        let mut guard = self.register(flag);
        for other in &self.pausable {
            guard.also.push(other.register(flag));
        }
        guard
    }

    fn latch(&self, flag: &AtomicBool) {
        if let Some(kind) = self.graceful {
            crate::pause::interrupt::mark_graceful(flag, kind);
        }
        flag.store(true, Ordering::SeqCst);
    }

    fn fire(&self) {
        let mut inner = self.inner.lock().expect("cancel fanout mutex poisoned");
        inner.fired = true;
        for f in &inner.flags {
            self.latch(f);
        }
    }

    #[cfg(test)]
    fn registered_len(&self) -> usize {
        self.inner
            .lock()
            .expect("cancel fanout mutex poisoned")
            .flags
            .len()
    }
}

/// Unregisters on drop, so a long run does not accumulate one dead flag per
/// batch.
pub(crate) struct FanoutGuard {
    fanout: Arc<CancelFanout>,
    flag: Arc<AtomicBool>,
    /// The same flag's registrations with the pause and graceful abort
    /// fanouts.
    also: Vec<FanoutGuard>,
}

impl Drop for FanoutGuard {
    fn drop(&mut self) {
        let mut inner = self
            .fanout
            .inner
            .lock()
            .expect("cancel fanout mutex poisoned");
        inner.flags.retain(|f| !Arc::ptr_eq(f, &self.flag));
        if self.fanout.graceful.is_some() {
            crate::pause::interrupt::unmark_graceful(&self.flag);
        }
    }
}

/// Watches `control.jsonl` for a pending `Control::Pause` or `Control::Abort`
/// while a drive is in progress.
///
/// On a pending Pause it sets `halt` and keeps polling - a Pause is not
/// terminal, and an Abort may still arrive later in the same drive. On a
/// pending Abort it sets `halt`, fires the fanout (which latches the run-level
/// `cancel` and every batch-local flag registered with it - which is what
/// kills an in-flight agent's process tree), and returns: an Abort is
/// terminal, so there is nothing left to watch.
///
/// The watcher OBSERVES only. It does not consume the entry and never writes
/// the control cursor: the drive loop still applies the command and owns the
/// cursor, so it takes effect exactly once.
///
/// It cannot outlive the drive: the guard is dropped when `drive` returns, and
/// dropping it stops and joins the thread (bounded by one `WATCH_SLICE`).
pub(crate) struct StopWatcher {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    fanout: Arc<CancelFanout>,
    /// The polls the watcher completed, for the tests to wait on one.
    #[cfg(test)]
    polls: Arc<std::sync::atomic::AtomicU64>,
}

/// The flags a [`StopWatcher`] latches.
pub(crate) struct StopFlags {
    /// Abort only (see the module docs).
    pub cancel: Arc<AtomicBool>,
    /// Abort or Pause: admit no new work.
    pub halt: Arc<AtomicBool>,
    /// A `--now` pause (issue #200) fired the pause fanout: a node that ends
    /// `cancelled` while this is set and `cancel` is not was interrupted by
    /// the pause, not stopped.
    pub pause_now: Arc<AtomicBool>,
}

impl StopWatcher {
    /// `after` is the drive's starting control cursor: entries at or below it
    /// have already been applied by an earlier drive and must not re-fire.
    /// `cancel` is registered with the returned fanout at construction, so a
    /// batch-local flag registered later through [`Self::fanout`] latches
    /// through the exact same call that latches `cancel` itself.
    pub(crate) fn spawn(run_dir: &Path, after: Option<u64>, flags: StopFlags) -> Self {
        let StopFlags {
            cancel,
            halt,
            pause_now,
        } = flags;
        let pause_fanout = Arc::new(CancelFanout {
            graceful: Some(Graceful::Pause),
            ..CancelFanout::default()
        });
        // A graceful abort (an engine stop such as a run's deadline) kills
        // the node flags the pause fanout knows the same graceful way, but
        // marks them as an abort: the attempts close aborted.
        let abort_fanout = Arc::new(CancelFanout {
            graceful: Some(Graceful::Abort),
            ..CancelFanout::default()
        });
        let fanout = Arc::new(CancelFanout {
            pausable: vec![Arc::clone(&pause_fanout), Arc::clone(&abort_fanout)],
            ..CancelFanout::default()
        });
        let _cancel_guard = fanout.register(&cancel);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let dir = run_dir.to_path_buf();
        let fanout_thread = Arc::clone(&fanout);
        #[cfg(test)]
        let polls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        #[cfg(test)]
        let polls_c = Arc::clone(&polls);
        let held_back = first_poll_held_back();
        let handle = std::thread::spawn(move || {
            // Keeps `cancel` registered with the fanout for the life of the
            // watcher thread; the drop that would unregister it never runs
            // until the thread itself exits.
            let _cancel_guard = _cancel_guard;
            if !nap(&stop_c, held_back) {
                return;
            }
            loop {
                if stop_c.load(Ordering::Relaxed) {
                    return;
                }
                // A read error (a torn line being appended right now) is not
                // fatal: the next poll re-reads the file.
                if let Ok(entries) = read_control_after(&dir, after) {
                    if entries
                        .iter()
                        .any(|e| matches!(e.cmd, Control::Abort { .. }))
                    {
                        // A graceful abort marks the node kill flags before
                        // the stop fanout latches them; never the pause
                        // fanout and never `pause_now`: the attempts close
                        // as aborted, only their kill is graceful.
                        if entries
                            .iter()
                            .any(|e| matches!(e.cmd, Control::Abort { graceful: true, .. }))
                        {
                            abort_fanout.fire();
                        }
                        halt.store(true, Ordering::SeqCst);
                        fanout_thread.fire();
                        // Abort is terminal for the drive; the drive loop
                        // finalizes from here, so there is nothing left to
                        // watch.
                        return;
                    }
                    // A park is not a pause in progress (design D6): the
                    // scan alone decides it, and a discarded park halts
                    // nothing. A park is posted only when nothing else runs,
                    // so the watcher has nothing to halt for it.
                    if entries
                        .iter()
                        .any(|e| matches!(&e.cmd, Control::Pause(r) if !r.is_park()))
                    {
                        halt.store(true, Ordering::SeqCst);
                        // A `--now` pause (issue #200) also interrupts the
                        // work in flight, through its own fanout: `cancel`
                        // stays untouched, so nothing reads it as an Abort.
                        let now = entries.iter().any(|e| {
                            matches!(&e.cmd, Control::Pause(r) if r.mode == crate::pause::PauseMode::Now)
                        });
                        if now && !pause_now.swap(true, Ordering::SeqCst) {
                            pause_fanout.fire();
                        }
                        // A Pause is not terminal: keep polling, because an
                        // Abort may still be posted later in the same drive.
                    }
                }
                #[cfg(test)]
                polls_c.fetch_add(1, Ordering::SeqCst);
                if !nap(&stop_c, WATCH_INTERVAL) {
                    return;
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
            fanout,
            #[cfg(test)]
            polls,
        }
    }

    /// Waits until the watcher completed a whole poll that began after
    /// this call (two more polls than it had), to a bound.
    #[cfg(test)]
    fn wait_for_a_poll(&self) {
        let target = self.polls.load(Ordering::SeqCst) + 2;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while self.polls.load(Ordering::SeqCst) < target {
            assert!(
                std::time::Instant::now() < deadline,
                "the watcher did not poll"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The fanout the watcher fires on Abort. A batch registers its
    /// batch-local cancel flag with it so a run-level Abort reaches
    /// in-flight batch members too.
    pub(crate) fn fanout(&self) -> Arc<CancelFanout> {
        Arc::clone(&self.fanout)
    }
}

impl Drop for StopWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_outcome_names_are_stable() {
        assert_eq!(
            StopOutcome::SignaledLiveDriver.as_str(),
            "signaled_live_driver"
        );
        assert_eq!(StopOutcome::FinalizedDeadRun.as_str(), "finalized_dead_run");
        assert_eq!(StopOutcome::AlreadyTerminal.as_str(), "already_terminal");
    }

    /// The race the registry closes: a batch created AFTER the abort already
    /// fired must still see the cancel. Registration latches an
    /// already-fired fanout under the same lock that fires it, so there is no
    /// window in which a fresh batch-local flag reads false. Pure, no timing.
    #[test]
    fn a_flag_registered_after_the_stop_fired_latches_on_registration() {
        let fanout = Arc::new(CancelFanout::default());
        let early = Arc::new(AtomicBool::new(false));
        let _g1 = fanout.register(&early);
        fanout.fire();
        assert!(
            early.load(Ordering::SeqCst),
            "a registered flag latches on fire"
        );

        let late = Arc::new(AtomicBool::new(false));
        let _g2 = fanout.register(&late);
        assert!(
            late.load(Ordering::SeqCst),
            "a flag registered after the fire must latch on registration"
        );
    }

    /// A park pending in the control file does not latch `halt` (design D6,
    /// the stop watcher): the scan alone decides a park, and a discarded one
    /// would otherwise stop every later batch and list of the same drive.
    /// An operator's pause still sets it.
    #[test]
    fn a_park_does_not_halt_the_drive() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("r");
        std::fs::create_dir_all(&run_dir).unwrap();
        let halt = Arc::new(AtomicBool::new(false));
        let watcher = StopWatcher::spawn(
            &run_dir,
            None,
            StopFlags {
                cancel: Arc::new(AtomicBool::new(false)),
                halt: Arc::clone(&halt),
                pause_now: Arc::new(AtomicBool::new(false)),
            },
        );
        post_control(
            &run_dir,
            Control::Pause(crate::pause::PauseRequest {
                reason: Some(crate::pause::cause::wait_reason("pause")),
                by: Some(crate::pause::kind::PauseBy::Engine),
                mode: crate::pause::PauseMode::Drain,
                until: Some(1_000),
                keep_lock: false,
            }),
        )
        .unwrap();
        // A whole poll of the watcher read the posted park.
        watcher.wait_for_a_poll();
        assert!(!halt.load(Ordering::SeqCst), "a park halts nothing");
        drop(watcher);
        let halt = Arc::new(AtomicBool::new(false));
        let watcher = StopWatcher::spawn(
            &run_dir,
            None,
            StopFlags {
                cancel: Arc::new(AtomicBool::new(false)),
                halt: Arc::clone(&halt),
                pause_now: Arc::new(AtomicBool::new(false)),
            },
        );
        post_control(
            &run_dir,
            Control::Pause(crate::pause::PauseRequest {
                reason: Some("looking".into()),
                by: Some(crate::pause::kind::PauseBy::Operator),
                ..crate::pause::PauseRequest::default()
            }),
        )
        .unwrap();
        // The positive half waits on the flag itself, to a bound.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !halt.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(halt.load(Ordering::SeqCst), "an operator's pause halts");
        drop(watcher);
    }

    /// A long run must not accumulate one dead flag per batch.
    #[test]
    fn dropping_the_guard_unregisters_the_flag() {
        let fanout = Arc::new(CancelFanout::default());
        let gone = Arc::new(AtomicBool::new(false));
        {
            let _g = fanout.register(&gone);
        }
        assert_eq!(fanout.registered_len(), 0, "the guard unregisters on drop");
        fanout.fire();
        assert!(
            !gone.load(Ordering::SeqCst),
            "an unregistered flag is not touched by a later fire"
        );
    }
}
