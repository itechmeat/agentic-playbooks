use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::EngineError;

mod deferral_guard;
mod run_guard;
pub(crate) use deferral_guard::close as close_deferrals;
use deferral_guard::{Change, DeferralTracker};
use run_guard::RunGuardTracker;
mod survey;
pub use survey::{BadLine, DeferralGuardState, JournalSurvey, survey};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeTrigger {
    NodeFailed,
    NodeTimeout,
    Anomaly,
}

/// `skip_serializing_if` helper for additive `bool` payload fields: a false
/// flag stays off the wire, so an event that does not use it serializes exactly
/// as it did before the field existed.
fn is_false(b: &bool) -> bool {
    !*b
}

/// Fingerprint of the profile used, for run provenance (spec 6.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileProvenance {
    pub scope: String,
    pub name: String,
    pub bundle_digest: String,
}

/// A limit of the run as it started, from the profiles it resolved: what
/// the run cannot do as well as the playbook intends. Today the one code is
/// `same_agent_reviewer` (`apb_core::bundled::same_agent_reviewer`), with
/// its fixed detail sentence. Recorded once at start: a later
/// `supervisor_rebind_profile` does not update it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLimit {
    pub code: String,
    pub detail: String,
}

/// What `run.previous_success.*` renders in this run, read once at start
/// (`crate::previous_success`). Data, never instructions.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviousSuccess {
    /// The earlier run's id; absent when no earlier run succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub run_id: Option<String>,
    /// RFC 3339; from the earlier run, else from `when_none`, else absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub started_at: Option<String>,
    /// RFC 3339; from the earlier run, with `when_none` over it, else
    /// absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub finished_at: Option<String>,
    /// The rendered text of every `nodes.<id>.output[.<field>]` reference
    /// the start definition reads, keyed by `apb_core::previous_success::key`
    /// (`nodes.a.output`), redacted and clipped. A node the earlier run did
    /// not run is absent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<BTreeMap<String, String>>", optional))]
    pub outputs: BTreeMap<String, String>,
    /// Keys left out because the earlier run's secrets could not be read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub withheld: Vec<String>,
    /// The times came from `previous_success.when_none`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
}

/// The run's concurrency key, as `run_provenance` carries it: the slot's
/// identity for ownership and a display text for people.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConcurrencyRecord {
    /// `apb_core::run_origin::tag(apb_core::concurrency::KEY_DOMAIN,
    /// rendered)`: the slot's identity, never shown.
    pub key_digest: String,
    /// The rendered key scrubbed with the run's scrubber and clipped to
    /// `DISPLAY_MAX_CHARS` characters: shown, never compared.
    pub display: String,
    pub on_busy: String,
    /// Whether the start waited for the key: the run then reads its
    /// `run.previous_success` window once it got the key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub queued: bool,
}

/// A follower that renders untrusted text, as the start definition says
/// (display only, like `RunLimit`).
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UntrustedNode {
    pub node: String,
    pub sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub outward: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub secrets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub accepted: Option<String>,
}

/// The `action` names of [`EventPayload::SupervisorAction`] that more than
/// one site writes or reads: the drive writes them, the progress fold and the
/// context assembler read them, so each is spelled once.
pub mod supervisor_action {
    /// A supervisor restarted a failed node.
    pub const NODE_RETRY: &str = "node_retry";
    /// A supervisor moved the run on from another node.
    pub const RUN_CONTINUE_FROM: &str = "run_continue_from";
    /// A note appended to the run context.
    pub const CONTEXT_APPEND: &str = "context_append";
    /// A `node_retry` or `run_continue_from` the engine refused because it
    /// would skip a person-only or approving gate (`approval_weakened`);
    /// `node` is the directive's target, `detail` the refusal. The run
    /// stays where it was.
    pub const DIRECTIVE_REFUSED: &str = "directive_refused";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventPayload {
    RunStarted {
        playbook: String,
        version: String,
        /// The digest of the exact `playbook.yaml` bytes this start
        /// executes (`crate::run_definitions`; the bytes are stored under
        /// `runs/<id>/definitions/<digest>.yaml` when the store succeeds).
        /// The journal's own evidence of the definition in force from here
        /// on. Absent in logs written before it existed and on a start that
        /// failed before it ran anything. Additive; read leniently.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        definition: Option<String>,
        /// The run processes external data and keeps nothing for learning
        /// (see [`crate::external_data`]); the manifest is the authority,
        /// this is the journal's own record of the start. Absent (false)
        /// for every other run, so their journals read and write as before.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        external_data: bool,
    },
    /// Origin and execution location of the run (spec 3). Written right
    /// after `RunStarted`. A separate event (rather than fields on
    /// `RunStarted`) so that old logs without provenance read unchanged, and
    /// existing matches on `RunStarted` remain untouched. All fields are
    /// Option: for local project runs `RunStarted` alone is enough,
    /// provenance fills in the picture for global and cross-workspace runs.
    RunProvenance {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_root: Option<String>,
        /// The content digest of the run directory's `scripts/` copy as the
        /// start verified it (`none` without scripts). Goal `script`
        /// criteria run only while the copy still matches it (C1).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scripts_digest: Option<String>,
        /// Profiles used by the run (spec 6.5). Empty for playbooks without
        /// profiles (the executor path).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        profiles: Vec<ProfileProvenance>,
        /// The param names (and `instruction`) this start took from the
        /// project's remembered input.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        remembered: Vec<String>,
        /// The version of the apb binary that started the run (display
        /// only: `apb doctor --run` and the run detail name the binaries
        /// that drove a run). Absent in older journals. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        apb: Option<String>,
        /// The limits of the run from the profiles it resolved at start
        /// ([`RunLimit`]; display only). A later profile rebind does not
        /// update them. Absent in older journals. Additive.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        limits: Vec<RunLimit>,
        /// What `run.previous_success.*` renders in this run, read once at
        /// start. Present exactly when the start definition reads the
        /// namespace. Additive.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        previous_success: Option<PreviousSuccess>,
        /// The nodes that render untrusted text, as the start definition
        /// says (display only). Additive.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        untrusted: Vec<UntrustedNode>,
        /// The run's deadline at start (`crate::run_deadline`). Additive.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        deadline: Option<RunDeadline>,
        /// The first 12 hex characters of the start key's MAC when the run
        /// was started with one (display and pruning only; never the key).
        /// Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_key: Option<String>,
        /// The run's concurrency key, when its playbook has a
        /// `concurrency:` block and the run is a top-level production run.
        /// Additive.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        concurrency: Option<ConcurrencyRecord>,
        /// Whether the run is a doubled eval run: its eval settings carry
        /// connector doubles, so every connector call of it is answered
        /// from them. The run then carries the `eval_doubles` guard,
        /// written with this event. Additive.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        eval_doubles: bool,
    },
    /// The `run.previous_success` window of a run that waited for its
    /// concurrency key, read once it got the key and before its first
    /// node. Display and templates read it like
    /// `run_provenance.previous_success`. Not a checkpoint: safe to skip,
    /// and a run that has it carries the `concurrency` guard, so an older
    /// apb never continues it.
    PreviousSuccessSet {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        previous_success: Option<PreviousSuccess>,
    },
    /// The skip set of one list node (`list.skip`), read once at start
    /// (or once a queued run got its concurrency key, or at the first
    /// drive that found none). Every visit of the run reads this record,
    /// never the history. One line per list node with `skip`, all of a
    /// run's lines in one write, bounded by `LIST_SKIP_MAX_ENTRIES` and
    /// `LIST_SKIP_MAX_BYTES`. Not a checkpoint: safe to skip up to the
    /// first `node_finished`; a run that has it carries the `list_skip`
    /// guard.
    ListSkipRead {
        node: String,
        #[serde(default)]
        set: crate::list::skip_record::SkipSet,
    },
    NodeStarted {
        node: String,
        attempt: u32,
    },
    AttemptStarted {
        node: String,
        attempt: u32,
        agent: String,
        /// Actual SOUL delivery method used in this attempt (spec 6.3).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        soul_delivery: Option<String>,
        /// Actual method of providing skills in this attempt (completion-plan
        /// Task 3): `materialized` - skill copies in the node's isolated
        /// workdir; `advisory` - a pointer string with names in the shared workdir.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skills_mode: Option<String>,
        /// OS process id of the spawned agent, captured at spawn time (from
        /// `child.id()`). Written when the attempt is journaled at spawn so a
        /// mid-attempt crash leaves an identifiable open attempt. `None` only
        /// for old logs: every path that spawns an agent - including the
        /// finish-answer composition - journals the attempt at spawn.
        #[serde(default)]
        pid: Option<u32>,
        /// Wall-clock milliseconds the process spawn itself took, measured
        /// around `adapter::command::spawn_agent` and before any of the child's work runs.
        /// `duration_ms` on the matching `AttemptFinished` covers the whole
        /// attempt and cannot separate a slow agent from an OS that took tens of
        /// seconds just to start the process (a first-exec security scan is the
        /// case this exists for). `None` only for old logs, and for a spawn that
        /// failed before the callback could run.
        #[serde(default)]
        spawn_ms: Option<u64>,
        /// The model of the executor this attempt ran (issue #67 item 1): with
        /// `agent`, the binding a later node's `continue_session` must match to
        /// continue this attempt's session. `None` for old logs and for
        /// attempts journaled outside an agent_task.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The directory the attempt's process ran in (issue #67 items 1 and
        /// 4): the node's resolved `workdir`, an isolated node's own directory,
        /// or the execution root. `None` for old logs and for attempts
        /// journaled outside an agent_task.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workdir: Option<String>,
        /// The run-relative directory holding this attempt's raw output
        /// (issue #67 item 10): `stdout.log` and `stderr.log` as the agent
        /// printed them and, for claude, `session.jsonl`, the CLI's own
        /// transcript of the session with every tool call. `None` for old
        /// logs and for attempts journaled outside an agent_task.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transcript: Option<String>,
        /// The random token the attempt's processes carry as
        /// `APB_ATTEMPT_TOKEN`: a connector call names it to prove which
        /// attempt it belongs to, since attempt numbers restart with every
        /// execution of a node. Not a secret, an identity. `None` for old
        /// logs and for attempts that make no connector calls.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
        /// The list item this belongs to, for an item of a list node
        /// (`list:`). Absent everywhere else. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<String>,
        /// What the attempt's isolation held and did not (a node with
        /// `isolation` other than `none`). `None` for every other attempt
        /// and old logs; a shape a newer apb wrote reads as absent.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        isolation: Option<AttemptIsolation>,
        /// Where in its executor binding the attempt ran: the binding
        /// snapshot, the chain step and how the step was reached
        /// (`crate::execution_identity`). `None` for old logs and for
        /// attempts outside an agent_task's chain; a shape a newer apb wrote
        /// reads as absent.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        exec: Option<crate::execution_identity::ExecStep>,
        /// The cloud catalog model the attempt ran on, with its privacy
        /// class, from the run's catalog row (`apb_core::cloud_models`).
        /// `None` for any other model and old logs; a shape a newer apb
        /// wrote reads as absent.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        cloud: Option<AttemptCloud>,
    },
    /// The attempt's agent process has exited and the drive is finishing the
    /// attempt: reading its status file, capturing its session, running the
    /// node's `success_check`. The matching `AttemptFinished` follows (issue
    /// #107). Until then the attempt is still open and its pid is gone, and
    /// this event is what tells a reader that the drive saw the exit itself,
    /// so a live drive's attempt reads as running, not lost. Written only for
    /// an attempt whose spawn was journaled with a pid.
    AttemptExited {
        node: String,
        attempt: u32,
        /// The list item this belongs to, for an item of a list node
        /// (`list:`). Absent everywhere else. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<String>,
    },
    AttemptFinished {
        node: String,
        attempt: u32,
        status: String,
        /// Wall-clock milliseconds from the agent spawn to this attempt's
        /// return, measured from the spawn instant. `None` only for old logs:
        /// every path that spawns an agent - including the finish-answer
        /// composition - measures the attempt from its own spawn instant.
        #[serde(default)]
        duration_ms: Option<u64>,
        /// Agent session id captured from a finished attempt, for the
        /// `resume` transport (spec 2026-07-20-interactive-nodes, Transport:
        /// resume). `None` when the agent surfaced no session id or the
        /// transport does not resume. Additive.
        #[serde(default)]
        session: Option<String>,
        /// Display-only one-line summary the agent self-reported in its report
        /// block (spec 6.2, issue #42 finding 1). Kept here for humans; it is
        /// NEVER used as the node output (the reply body is - see
        /// `AgentReport::output`). `None` when the agent gave no summary or the
        /// attempt did not finish through a report. Additive.
        #[serde(default)]
        summary: Option<String>,
        /// The agent's raw report text that a `success_check` rejected
        /// (spec field-report-robustness). A rejected success report is
        /// recorded as a `failed` attempt - it consumes a retry and advances
        /// the fallback chain like any other failure - but the discarded text
        /// is preserved here and folded into `RunState.rejected_outputs`, so a
        /// downstream node can read it via `nodes.<id>.rejected_output`.
        /// `None` for every attempt not rejected by a success_check, and for
        /// old logs. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rejected_output: Option<String>,
        /// Whatever the attempt produced before it ended without recording a
        /// verdict (spec 2026-08-05 section 2.2): the agent's mid-work text on
        /// an `interrupted` attempt, or the adapter's failure detail when the
        /// process died. Kept so an interruption is observable and the work is
        /// not silently dropped; the next attempt is told to look for work
        /// already done rather than being handed this text. `None` for every
        /// attempt that recorded a verdict or a report, and for old logs.
        /// Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_output: Option<String>,
        /// How the attempt's failure was classified (spec 2026-08-05 section
        /// 2.3): `transient` (infrastructure, retried on the same executor
        /// after a backoff), `auth`, `budget` (both non-transient: no further
        /// retry on this step, same-agent fallback steps suppressed), or
        /// `agent`. `None` for a successful attempt, for a failure the agent
        /// itself reported through a verdict or a report block (a written
        /// verdict decides the attempt, so nothing is classified), for an
        /// attempt a supervisor interrupted, and for old logs. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure_kind: Option<String>,
        /// Token usage the agent CLI reported for this attempt in its machine
        /// output (issue #167, see `apb_core::agent_output`). `None` when the
        /// output reported none (plain-text agents, custom invocation forms,
        /// an attempt that ended without a parsable result), and for old
        /// logs: never an estimate made by apb. Additive. Read leniently: a
        /// usage block this binary cannot decode (a newer apb's shape) reads
        /// as `None` rather than failing the journal.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_usage"
        )]
        usage: Option<apb_core::agent_output::AgentUsage>,
        /// What was cut from this attempt's captured output when a size limit
        /// hit (bounded agent output): one entry per truncated stream. Empty
        /// when everything fit; additive, old logs read unchanged. Read
        /// leniently like `usage`: a list this binary cannot decode (a newer
        /// apb's shape) reads as empty.
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "lenient_default"
        )]
        output_truncated: Vec<OutputLoss>,
        /// True when the attempt's final agent record could not be read whole
        /// (it fell into a dropped span, the line was over the tail limit, or
        /// the stream ended mid-record), so the attempt must not count as a
        /// success. Additive, old logs read unchanged.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        transcript_incomplete: bool,
        /// Why apb rejected a report the agent called a success, scrubbed and at
        /// most 500 characters. Set only for a non-fatal rejection. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rejected_for: Option<String>,
        /// `rejection::fingerprint` of `rejected_for`; set exactly when it is.
        /// Additive, old logs read unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rejection_fingerprint: Option<String>,
        /// This rejection made the same fingerprint repeat `stall_after`
        /// times in a row, so the node stopped retrying. Additive.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stalled: bool,
        /// The list item this belongs to, for an item of a list node
        /// (`list:`). Absent everywhere else. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<String>,
    },
    NodeFinished {
        node: String,
        status: String,
        attempt: u32,
        output: String,
        /// Declared node artifacts captured on execution (or replayed from the
        /// cache record on a hit). Additive to existing logs: old events carry
        /// no artifacts and deserialize with an empty list.
        #[serde(default)]
        artifacts: Vec<apb_core::cache::ArtifactRef>,
        /// The result snapshot taken for this settlement (see
        /// [`apb_core::result_store`]); absent when none was taken. Display
        /// and storage only, read leniently. Additive.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        result: Option<apb_core::result_store::ResultStamp>,
    },
    RetryStarted {
        node: String,
        attempt: u32,
    },
    FallbackTriggered {
        node: String,
        from: String,
        to: String,
        /// The node's profile (`<scope>/<name>`) within which the fallback occurred.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
        /// Model of the chain step that just failed, and model of the step taken
        /// instead (spec 2026-08-05 section 2.3, issue #74 finding 2). Without
        /// them a claude -> claude fallback that only changed the model reads
        /// like a pointless retry of the identical binding in the journal.
        /// `None` only for old logs. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_model: Option<String>,
        /// Why the chain moved on: how the step before closed
        /// ([`crate::execution_identity::CloseReason`]), `routing` for a
        /// tier-routing cascade (issue #165 Part 14.5), when an agent failure
        /// on a routed lower tier goes up a tier before the profile's own
        /// fallbacks. A plain string on the wire, read from any string, so a
        /// reason a newer apb names never fails the journal. `None` for old
        /// logs. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<crate::execution_identity::CloseReason>,
        /// Who ran the steps: `cli`, `host` or `scenario`
        /// (`crate::execution_identity`). In host mode `from` and `to` are
        /// `host` and the models are the profile's hints. `None` for old
        /// logs. Additive; an older apb drops it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        executed_by: Option<String>,
    },
    RunPaused {
        reason: String,
        /// Who paused the run (issue #200). Absent in older journals; the
        /// views read a missing `by` as `supervisor`, the journal is never
        /// rewritten. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<crate::pause::kind::PauseBy>,
        /// `drain` or `now`; absent in older journals (read as `drain`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<crate::pause::kind::PauseMode>,
        /// When the run resumes on its own, epoch milliseconds. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<u64>,
        /// The workdir busy lock stays held while paused. Additive.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        keep_lock: bool,
    },
    /// The run was ADMITTED while another write-run held the shared workdir
    /// lock, and its first node cannot start until that holder releases it.
    ///
    /// Not a `RunPaused`: paused is a resting state a human or a supervisor
    /// has to act on, and every observer that watches for it (`apb runs`, the
    /// supervisor wait, the dashboard) would report the run as stopped. A
    /// queued run is running as far as its caller is concerned - it simply has
    /// not reached node one yet - so this folds to nothing and leaves the
    /// status at `Running`. The wait ends at the next event in the journal:
    /// the first `NodeStarted` when the lock is granted, or `RunError` +
    /// `RunFinished` when the queue wait runs out. `reason` carries the
    /// blocking holder verbatim. Additive: old logs never carry the variant.
    RunQueued {
        #[serde(default)]
        reason: String,
    },
    /// The run's working tree was resolved (issue #67 item 8): from here on
    /// every agent_task and script without its own `workdir` runs in `path`
    /// (absolute, canonical), and the run's busy lock covers that tree.
    /// `source` says where it came from: `caller` (passed at start),
    /// `playbook` (the `worktree` template over params, at start) or `node`
    /// (the template over `node`'s output, when that node succeeded). Written
    /// once per run; the fold keeps the first. Additive: old logs never carry
    /// the variant, and a run without it runs in the execution root.
    WorktreeResolved {
        path: String,
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
    },
    /// A resume restarted the run from `from_node` (Task 3: resume rework).
    /// Folds to `Running`, replacing the old `RunPaused { reason: "resume
    /// from X" }` marker that used to leave the folded status stuck on paused
    /// for the rest of the run. Old journals that still carry that legacy
    /// `RunPaused` marker fold unchanged.
    RunResumed {
        from_node: String,
        /// Who resumed the run (issue #200). Absent in older journals.
        /// Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<crate::pause::kind::PauseBy>,
        /// The resume named its start node (`--from-node`): no session a
        /// `--now` pause kept carries over into the nodes it re-runs.
        /// Absent (false) in older journals and for every other resume.
        /// Additive.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        explicit: bool,
        /// The launch authorization this resume admitted the run with (see
        /// `crate::gate::launch`): present only on the resume of a run that
        /// had none, which from then on counts as authorized. Never a nonce.
        /// Absent in older journals. Additive; read leniently.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        launch: Option<apb_core::launch::LaunchRecord>,
        /// The digest of the exact `playbook.yaml` bytes this resume
        /// executes (`crate::run_definitions`), stored before it is
        /// journaled when the store succeeds. Absent in older journals.
        /// Additive; read leniently.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        definition: Option<String>,
        /// The version of the apb binary that resumed the run (display
        /// only, like `RunProvenance.apb`). Absent in older journals.
        /// Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        apb: Option<String>,
        /// The deadline a person granted at this resume
        /// (`crate::run_deadline`): the clock's total from here on. Absent
        /// for a resume that granted none. Additive.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        deadline: Option<RunDeadline>,
    },
    RunFinished {
        outcome: String,
    },
    WakeRaised {
        trigger: WakeTrigger,
        node: String,
        detail: String,
        /// The decision model's recommendation for a park wake (issue #165
        /// Part 10), present only when `supervisor_triage` is in advise or
        /// enforce for the run and the model answered. Advisory unless
        /// `applied`. Additive: old logs and every other wake carry none, and
        /// a shape this binary cannot read is dropped.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        triage: Option<WakeTriage>,
    },
    SupervisorAction {
        action: String,
        node: Option<String>,
        detail: String,
    },
    RunAborted {
        reason: String,
        /// Who stopped the run: `operator` for `apb stop` and the run_stop
        /// tool, `supervisor` for the supervisor's abort, `engine` for an
        /// eval deadline. Absent in older journals and for a stop that
        /// propagated from a parent. Additive.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        by: Option<crate::pause::kind::PauseBy>,
    },
    SupervisorLost {
        detail: String,
    },
    PatchApplied {
        version: String,
        classification: String,
        continue_from: String,
        /// The digest of the definition the patch put in force, stored
        /// before `playbook.yaml` was replaced when the store succeeds
        /// (`crate::run_definitions`). Read by surfaces only; absent when an
        /// older apb applied the patch. Read leniently.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        definition: Option<String>,
    },
    PatchRejected {
        reason: String,
    },
    /// A supervisor rebound a node's executor profile mid-run (issue #45
    /// finding 5). The node's EFFECTIVE binding becomes `profile`
    /// (`<scope>/<name>`) for every future attempt, recorded in the journaled
    /// rebind overlay - the immutable run manifest stays intact as the record of
    /// what the run started with. `bundle` is the profile bundle digest that the
    /// policy gate trust-verified and that was re-verified from the run snapshot
    /// at apply time (anti-TOCTOU pinning). `reason` carries the supervisor's
    /// optional note, empty when none. Fields default so old logs read unchanged.
    ProfileRebound {
        #[serde(default)]
        node: String,
        #[serde(default)]
        profile: String,
        #[serde(default)]
        bundle: String,
        #[serde(default)]
        reason: String,
    },
    /// A mid-run profile rebind was refused at apply time (issue #45 finding 5):
    /// the new profile no longer resolves, or its bundle drifted from the digest
    /// the policy gate verified between gate and apply (TOCTOU). Non-terminal -
    /// the node keeps its existing binding, mirroring `PatchRejected`. Fields
    /// default so old logs read unchanged.
    RebindRejected {
        #[serde(default)]
        node: String,
        #[serde(default)]
        reason: String,
    },
    RunMigrated {
        from_version: String,
        to_version: String,
        continue_from: String,
    },
    VersionPromoted {
        version: String,
    },
    // --- candidate trials (issue #192) ---
    /// This run was a trial of the playbook's candidate version (a forward
    /// patch) and its success promoted the candidate per
    /// `promote_supervisor_patches`: `current` now points at `version`.
    /// `successes` counts the trial runs it passed. Written right before
    /// `run_finished`, so it is safe to skip up to that checkpoint.
    CandidatePromoted {
        #[serde(default)]
        version: String,
        #[serde(default)]
        run_id: String,
        #[serde(default)]
        successes: u32,
        /// What promoted it: `successes` (the trial count of
        /// `promote_supervisor_patches`) or `quality` (the comparison with
        /// `current`). Absent in older journals, which read as `successes`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        basis: Option<String>,
    },
    /// This trial run of the candidate `version` failed (or a goal criterion
    /// did not hold): the candidate pointer was dropped, so the next runs use
    /// `current` again. Written right before `run_finished`, safe to skip up
    /// to that checkpoint.
    CandidateRejected {
        #[serde(default)]
        version: String,
        #[serde(default)]
        run_id: String,
        #[serde(default)]
        reason: String,
    },
    /// The candidate trial `version` was compared with `current` by
    /// quality and is still undecided: `verdict` is `wait` (more trials
    /// needed) or `needs_person` (the trials are spent; a person decides).
    /// Written right before `run_finished`, safe to skip up to that
    /// checkpoint.
    CandidateHeld {
        #[serde(default)]
        version: String,
        #[serde(default)]
        run_id: String,
        #[serde(default)]
        verdict: String,
        #[serde(default)]
        reason: String,
    },
    // --- end candidate trials ---
    // --- run quality ---
    /// The rules grader graded the run as it ended: the stored grade
    /// (`runs/<id>/grades/<grade_id>.json`) and each criterion's level.
    /// Written after the last `node_finished` and right before
    /// `run_finished`, so it is safe to skip up to that checkpoint. An end
    /// replayed after a crash between this event and `run_finished` grades
    /// nothing again (the inline grade looks for this event first). Grades
    /// made after the run ended are not journaled.
    RunGraded {
        #[serde(default)]
        grade_id: String,
        #[serde(default)]
        grader: String,
        #[serde(default)]
        levels: BTreeMap<String, String>,
    },
    // --- end run quality ---
    ReviewRequested {
        node: String,
        options: Vec<String>,
        /// The gate node's title, copied from the playbook so a reader of the
        /// log alone can name the gate without the snapshot (issue #42 finding
        /// 4). `None` for a titleless node and for old logs. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Owner-facing pending instruction (issue #42 finding 4): a single
        /// self-contained line naming the gate, its options, and how to decide
        /// (apb review CLI / review_decide MCP tool). A supervising agent
        /// relays this verbatim so the owner is never left waiting without
        /// knowing an action is expected. Empty for old logs. Additive.
        #[serde(default)]
        instruction: String,
        /// The gate node's optional `prompt:` field, copied from the playbook
        /// (issue #102.9): free-form guidance for the reviewer, already
        /// folded into `instruction` but also carried on its own so a reader
        /// (the web review panel) can render it separately, above the
        /// options. `None` for a promptless node and for old logs. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        /// The decision model's advisory recommendation for this visit
        /// (issue #165 Part 11), present only when `review_triage` is in
        /// advise or enforce for the run and the model answered. Never
        /// preselected and never applied by itself. Additive.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        recommendation: Option<ReviewRecommendation>,
        /// The digest of the plan a `publish` gate asks about (see
        /// [`EventPayload::PublishPlanned`]); `None` for every `human_review`
        /// request. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_digest: Option<String>,
        /// The result snapshots a gate with `approves:` bound this request
        /// to; an approving decision must carry its nonce. `None` for a gate
        /// without `approves:` and for old logs; a shape this binary cannot
        /// read is dropped. An older apb drops it too, which the run's
        /// `run_guard` answers. Additive.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        binding: Option<crate::approval::ReviewBinding>,
        /// The gate takes a decision only from a person's channel
        /// ([`crate::decision_channel::DecisionChannel::is_person_channel`]).
        /// Additive; guarded by `run_guard` like `binding`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        person_only: bool,
    },
    ReviewDecided {
        node: String,
        decision: String,
        note: String,
        /// The digest of exactly the plan a `publish` decision answered;
        /// `None` for every `human_review` decision. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_digest: Option<String>,
        /// Who decided when it was not a person through a review channel:
        /// `unattended` for the gate's declared `unattended: { decide }`
        /// outcome, `model` for an enforced recommendation. `None` for a person's decision and old logs; a value
        /// this binary does not know reads as `unknown`, never as a
        /// person ([`lenient_decided_by`]).
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_decided_by"
        )]
        decided_by: Option<DecidedBy>,
        /// The binding nonce the decision answered, for a bound request.
        /// Display only. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding: Option<String>,
        /// The surface the decision came through. `None` for the engine's
        /// own decisions (they carry `decided_by`) and old logs; a name this
        /// binary does not know reads as `unknown`, never as a person's
        /// channel. Display only. Additive.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::decision_channel::lenient_channel"
        )]
        via: Option<crate::decision_channel::DecisionChannel>,
    },
    /// An open review request that will never be decided: a supervisor's
    /// directive (`node_retry`, `run_continue_from`) moved the run off the
    /// gate while it waited. It closes the request like a decision would, so
    /// nothing reports the gate as pending any more, and reaching the gate
    /// again asks anew. `reason` names the directive. Additive variant: old
    /// logs never carry it.
    ReviewWithdrawn {
        node: String,
        #[serde(default)]
        reason: String,
    },
    /// What the review request at seq `request` shows beside its options:
    /// the scope of what the decision covers, the rendered `show:` entries
    /// and field defaults, and the options withheld above `max_scope` with
    /// the reason. Written in the same write as its `review_requested`
    /// (`EventLog::append_pair`). Display, the form's defaults and the
    /// channel's checks; an older apb skips it once the gate's
    /// `node_finished` follows, and refuses to resume a run still waiting
    /// at the gate. Additive variant.
    ReviewDetail {
        #[serde(default)]
        node: String,
        #[serde(default)]
        request: u64,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        scope: Option<crate::review::views::ReviewScope>,
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "lenient_default"
        )]
        show: Vec<crate::review::views::ShownEntry>,
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "lenient_default"
        )]
        fields: Vec<crate::review::views::FieldView>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        withheld: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        withheld_reason: Option<String>,
    },
    /// The field values a decision of gate `node` carried, checked against
    /// the gate's `fields` and scrubbed of the run's secret values, for the
    /// request at seq `request`. Written right before its `review_decided`.
    /// Safe to skip up to the gate's `node_finished`; an older apb never
    /// continues such a run (run guard `review_fields`). Additive variant.
    ReviewFields {
        #[serde(default)]
        node: String,
        #[serde(default)]
        request: u64,
        #[serde(default)]
        fields: BTreeMap<String, serde_json::Value>,
    },
    WaitStarted {
        node: String,
        kind: String,
    },
    WaitSignalled {
        node: String,
    },
    WaitTimeout {
        node: String,
    },
    /// An inbox wait's place in its account's log (D4). A start line
    /// (written with `wait_started`) and a progress line (written right
    /// before a park) carry no `end`; an end line (written with
    /// `wait_signalled` or `wait_timeout`) carries `end` and, when it
    /// matched, the output: the event's seq, receive time, type and the
    /// declared values, scrubbed. Never an event body. Not a checkpoint.
    InboxWaitRead {
        node: String,
        #[serde(default)]
        through_seq: u64,
        #[serde(default)]
        examined: u32,
        /// `matched` or `timeout`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    /// Old context sections have been compacted by a cheap model into a
    /// separate file (a materialized artifact outside the primary log). The
    /// event references the file, the model, and the up_to_seq boundary
    /// (sections with seq <= up_to_seq are represented by the summary,
    /// everything newer renders raw). The summary content is NOT written to
    /// the log - it is non-deterministic (LLM), which preserves replay
    /// determinism.
    ContextCompacted {
        compact_file: String,
        model: String,
        up_to_seq: u64,
    },
    /// One decision a decision model was asked (issue #165 Part 3), written
    /// by the decision runner through the attempt journal BEFORE anything
    /// reads the answer, so a resumed run replays it instead of asking again.
    /// In shadow mode nothing acts on it at all (`applied` stays false).
    ///
    /// Safe to skip up to the next checkpoint: an older apb that does not know
    /// the type loses only this record. The attempt it belongs to still ends
    /// with its own `attempt_finished` and `node_finished`, whose status and
    /// output a shadow decision never changes.
    ///
    /// Carries no key, no request or reply body and no state text: the state
    /// is identified by `state_digest`, and the redacted state itself is kept
    /// only in `runs/<id>/decisions/<seq>.json` when `privacy.debug_state` is
    /// on. Optional fields default so a shape a newer apb writes still reads.
    DecisionMade {
        use_site: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<u32>,
        /// The configured id of the provider that answered (or was asked last).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        /// The model that answered, as the provider named it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default)]
        calibrated: bool,
        /// The use's effective mode when it was asked.
        #[serde(default)]
        mode: String,
        #[serde(default)]
        questions_digest: String,
        #[serde(default)]
        state_digest: String,
        /// Bytes of the state as sent (after redaction and clipping).
        #[serde(default)]
        state_bytes: u64,
        /// Characters of the output-class text the use judged, before
        /// redaction and clipping (the completion check: the attempt's raw
        /// reply). The report reads it to set long outputs apart; absent in
        /// journals written before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_chars: Option<u64>,
        /// Compact answers by question id: the value, its probability and the
        /// confidence. Full distributions only in the debug state file.
        #[serde(default, deserialize_with = "lenient_default")]
        answers: std::collections::BTreeMap<String, DecisionAnswer>,
        /// Whether engine behaviour changed because of this answer. Never in
        /// shadow.
        #[serde(default)]
        applied: bool,
        /// Whether a mode above shadow would have changed behaviour.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        would_change: Option<bool>,
        /// A code-only verdict on the same input, recorded for comparison.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        baseline: Option<DecisionBaseline>,
        #[serde(default)]
        latency_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
        /// `cost_usd` comes from the price table, not the provider.
        #[serde(default, skip_serializing_if = "is_false")]
        cost_estimated: bool,
        /// Answered from the run's cache: no request was made.
        #[serde(default)]
        cached: bool,
        /// `unavailable`, `timeout`, `rate_limited`, `auth`, `budget`,
        /// `invalid`, `cancelled` (the run stopped the ask; a resume asks
        /// again), or `None` when answered. Never a key or a body.
        #[serde(default)]
        error: Option<String>,
        // --- labels and enforce (issue #165 Parts 9-14) ---
        /// Why an enforce-mode decision acted as advise instead:
        /// `no_threshold` (none stored for this use, provider and model),
        /// `uncalibrated`, `cap` (the use spent its automatic actions for
        /// the run), `not_opted_in` (the playbook did not opt in),
        /// `effects` (the gate's effects forbid an automatic decision) or
        /// `no_retry` (a completion rejection would have no retry to
        /// consume).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enforce_refused: Option<String>,
        /// Join keys a report labels the decision by: `wake_seq`,
        /// `gate_visit`, `profile`, `tier`, `retries_left` and similar.
        #[serde(
            default,
            skip_serializing_if = "std::collections::BTreeMap::is_empty",
            deserialize_with = "lenient_default"
        )]
        join: std::collections::BTreeMap<String, serde_json::Value>,
        // --- end labels and enforce ---
        /// The list item this belongs to, for an item of a list node
        /// (`list:`). Absent everywhere else. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<String>,
        /// For the judge edges of a node: each question id (`edge_<rank>`)
        /// with the rendered address of its edge in the definition that
        /// asked. Display only: routing reads the answers by rank, as every
        /// binary does. A shape this binary cannot read decodes as empty.
        #[serde(
            default,
            skip_serializing_if = "std::collections::BTreeMap::is_empty",
            deserialize_with = "lenient_default"
        )]
        edge_addresses: std::collections::BTreeMap<String, String>,
        /// The privacy class of the cloud catalog model that answered, from
        /// the provider's catalog row the run snapshotted
        /// (`decisions.yaml` `catalog:`). Absent for any other provider and
        /// in older journals.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        privacy_class: Option<String>,
    },
    /// An explicit cycle-progress report (spec 2026-07-17): the current
    /// iteration `done` of `total` for the cycle group anchored at `node_id`.
    /// Written by drive when it drains a `Control::Progress` command, never by a
    /// tool (single-writer). Fields default so old logs read unchanged.
    RunProgress {
        #[serde(default)]
        node_id: String,
        #[serde(default)]
        done: u64,
        #[serde(default)]
        total: u64,
        #[serde(default)]
        label: Option<String>,
    },
    /// A sub-playbook node started a full child run (spec C). Written by drive
    /// (via run_playbook_node) before it drives the child, so a resume can
    /// reattach to a still-running child by its `run_id`. Fields default so old
    /// logs read unchanged.
    ChildRunStarted {
        #[serde(default)]
        node_id: String,
        #[serde(default)]
        run_id: String,
    },
    /// This run continues from a predecessor run as a fresh run id (issue #42
    /// finding 10). Written when the lineage link is established.
    RunContinuedFrom {
        #[serde(default)]
        from: String,
    },
    /// A successor run has continued from this run (issue #42 finding 10).
    /// Written when the lineage link is established.
    RunSupersededBy {
        #[serde(default)]
        by: String,
    },
    /// Resume proceeded despite a change in the agent binary's fingerprint
    /// between start and resume (spec 3.6, `--allow-environment-drift`).
    /// Recorded in the log rather than swallowed silently.
    EnvironmentDriftAccepted {
        agent_id: String,
        was: String,
        now: String,
    },
    /// A connector call executed by `apb connector call` (spec
    /// 2026-07-18-connectors-design section 6.2). Records only outcome
    /// metadata, never request/response bodies. `url` is the URL rendered
    /// BEFORE auth injection (so `query`-kind auth never reaches the log) and
    /// is `""` for a mock function. Appended for calls that actually executed
    /// (mock or HTTP); never for a dry-run or a gate rejection (config,
    /// permission, invalid_args), so `max_calls` counts only real calls.
    /// Optional fields default so old logs read unchanged.
    ConnectorCall {
        #[serde(default)]
        node_id: String,
        #[serde(default)]
        connector: String,
        #[serde(default)]
        function: String,
        #[serde(default)]
        account: String,
        #[serde(default)]
        url: String,
        /// `"ok"` or the error code (`auth`, `rate_limited`, ...).
        #[serde(default)]
        outcome: String,
        #[serde(default)]
        http_status: Option<u16>,
        #[serde(default)]
        duration_ms: u64,
        /// SMTP-only: the message subject and total recipient count. `None`
        /// for HTTP and mock calls and for an smtp `verify`. Bodies and
        /// credentials are never recorded (spec 4.2).
        #[serde(default)]
        smtp_subject: Option<String>,
        #[serde(default)]
        smtp_recipients: Option<u32>,
        /// Response completeness (incomplete connector response): `None` for
        /// old events and for kinds where completeness does not apply (smtp,
        /// imap, inbox, mock), `Some(true)` when the response body was read
        /// whole, `Some(false)` when it was cut at the size cap or the read
        /// failed partway. A read-only function with `Some(false)` failed as
        /// `incomplete_response`. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_complete: Option<bool>,
        /// Pages a paginated read fetched; absent for every other call.
        /// Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pages: Option<u32>,
        /// The attempt the call ran in, by number and by the seq of its
        /// `attempt_started` (attempt numbers restart with every execution
        /// of a node; the seq does not). `None` for old events and for a
        /// call outside an attempt (a script node, the supervisor).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_seq: Option<u64>,
        /// The send intent this call carried out (`send_intent_recorded`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<String>,
        /// Who made the call: `None` for a node (and old events),
        /// `reconcile` for apb's own lookup of an earlier send.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
        /// The list item this belongs to, for an item of a list node
        /// (`list:`). Absent everywhere else. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<String>,
        /// The digest of the MCP tool definition this call verified against
        /// its pin (`sha256:<hex>`); absent for every other kind. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_digest: Option<String>,
    },
    /// A send through a connector function that declares `idempotency` is
    /// about to leave: what it is, who sends it, and the nonce that makes it
    /// unique. Written durably before the request, under the journal lock,
    /// so a repeat of the same intent always sees it.
    ///
    /// Safe to skip up to the next checkpoint: an older apb keeps no send
    /// ledger, so skipping loses nothing it would act on. A send usually
    /// lands before its node's `node_finished`, but not always: a sender
    /// left behind by an ended attempt, or a lookup, can append it after the
    /// run paused or ended. Then no checkpoint follows it, and an older apb
    /// refuses to drive the run on (it asks for an upgrade) while still
    /// stopping it and showing it. Additive variant.
    SendIntentRecorded {
        /// The intent id, unique within the run.
        #[serde(default)]
        intent: String,
        #[serde(default)]
        nonce: String,
        #[serde(default)]
        node: String,
        #[serde(default)]
        attempt: Option<u32>,
        #[serde(default)]
        attempt_seq: Option<u64>,
        #[serde(default)]
        connector: String,
        #[serde(default)]
        function: String,
        #[serde(default)]
        account: String,
        /// The function's idempotency mode: `key`, `marker` or `none`.
        #[serde(default)]
        mode: String,
        /// The caller's `--intent` label, or `args:<hash>` without one.
        #[serde(default)]
        label: String,
        /// The process that sends it.
        #[serde(default)]
        pid: u32,
        /// When a pending intent stops being in flight: the call's timeout
        /// plus a grace period, in wall-clock milliseconds.
        #[serde(default)]
        deadline_ms: u64,
        /// The earlier intent this one repeats with the same nonce (a `key`
        /// send inside its window).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay_of: Option<String>,
        /// The earlier intent this one sends again (it did not go out, or
        /// the binding allows a resend).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resend_of: Option<String>,
        /// The list item this belongs to, for an item of a list node
        /// (`list:`). Absent everywhere else. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<String>,
        /// For a notification: the digest of the whole target it went to
        /// (connector, account, function, recipient and the pinned
        /// digests, `NotifyTargetRecord::digest`). A reminder goes only to
        /// the target its notice was confirmed to. Absent on every other
        /// send and on a notification an older apb recorded. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_digest: Option<String>,
    },
    /// What became of a send intent: `confirmed`, `not_sent` or `unknown`,
    /// and how that is known (`response`, `reconcile`, `key_replay`, `gate`,
    /// `person`). Safe to skip up to the next checkpoint for the same reason
    /// as `send_intent_recorded`, and with the same exception: a person's
    /// decision (`apb intent resolve`) or a late answer often lands after
    /// the run paused or ended, past its last checkpoint, where an older apb
    /// refuses to drive the run on. Additive variant.
    SendIntentSettled {
        #[serde(default)]
        intent: String,
        #[serde(default)]
        outcome: String,
        #[serde(default)]
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        /// The created item's id or link, at most 256 characters.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effect_ref: Option<String>,
        /// Who decided, for a person's settlement.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    /// A publish node's target, pinned before the first acting node runs
    /// (see `crate::publish::pin`): the remote's push URL and the
    /// repository's common directory, or `refusal` (a `publish` refusal
    /// code) when the remote is missing or its URL is refused. Journaled
    /// before that node's `node_started`, so its `node_finished` follows.
    /// Nothing reads it to continue a run: an older apb, which rejects the
    /// node type anyway, may skip it. Additive variant.
    PublishTargetPinned {
        #[serde(default)]
        node: String,
        #[serde(default)]
        remote: String,
        /// Credential-free by construction: a URL carrying credentials is
        /// refused and never journaled.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scheme: Option<String>,
        #[serde(default)]
        common_dir: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refusal: Option<String>,
    },
    /// The exact plan a publish node asks a person to consent to: what is
    /// pushed (`after` and the commits), where (`url`, `branch`), over what
    /// the remote holds now (`remote_before`), and the digest and nonce a
    /// consent must carry. Followed by `review_requested`, then by
    /// `node_finished` or `run_paused`. Additive variant.
    PublishPlanned {
        #[serde(default)]
        node: String,
        /// The source node and the seq of the `artifacts_committed` the plan
        /// publishes (0 without one).
        #[serde(default)]
        from: String,
        #[serde(default)]
        from_seq: u64,
        /// The remote branch, short form.
        #[serde(default)]
        branch: String,
        /// The local branch `from` committed on (`refs/heads/x`).
        #[serde(default)]
        local_branch: String,
        #[serde(default)]
        after: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_before: Option<String>,
        #[serde(default)]
        url: String,
        #[serde(default)]
        commits: Vec<PublishCommit>,
        #[serde(default, skip_serializing_if = "is_zero")]
        omitted: usize,
        /// How many of the commits the push carries, listed or omitted, this
        /// run made. Additive: 0 in older events, where only the listed
        /// commits' `this_run` flags count.
        #[serde(default, skip_serializing_if = "is_zero")]
        this_run: usize,
        /// Commits this run made are already reachable from the remote:
        /// something pushed them outside the publish step.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        outside_push_suspected: bool,
        #[serde(default)]
        plan_digest: String,
        #[serde(default)]
        nonce: String,
    },
    /// A connector inbox read found unread events that retention had already
    /// dropped (the consumer's cursor pointed past the oldest stored event).
    /// `from` and `through` bound the lost sequence numbers inclusively.
    /// Recorded once per distinct gap per run, when a read first crosses it.
    ///
    /// Safe to skip up to the next checkpoint: it is a reporting record; the
    /// node that made the read still ends with its own `attempt_finished` and
    /// `node_finished`, and retention is not undone by knowing about it.
    /// Additive variant: old logs never carry it, and an older apb skips it.
    InboxGap {
        #[serde(default)]
        node_id: String,
        #[serde(default)]
        connector: String,
        #[serde(default)]
        account: String,
        #[serde(default)]
        from: u64,
        #[serde(default)]
        through: u64,
    },
    /// Node cache (spec 2026-07-19-node-cache-design). A cache lookup for a
    /// cacheable node always ends in exactly one of `NodeCacheHit` or
    /// `NodeCacheMiss`; `NodeCacheStored`/`NodeCacheRejected` then report the
    /// post-execution admission decision on a miss. Additive variants: old logs
    /// read unchanged and never carry them.
    NodeCacheHit {
        node: String,
        key: String,
        /// The run that originally produced the cached result.
        source_run: String,
    },
    NodeCacheMiss {
        node: String,
        key: String,
    },
    NodeCacheStored {
        node: String,
        key: String,
    },
    NodeCacheRejected {
        node: String,
        reason: String,
    },
    /// A node succeeded but a deliverable it DECLARED in `outputs.files` was not
    /// captured (spec 2026-08-05 section 2.6, issue #74 finding 4).
    ///
    /// A warning, never a failure: prompt-driven drift (the agent wrote
    /// `findings.md` where the playbook declared `report-*.md`) must be visible,
    /// but hard-failing a node on a glob is too brittle - the declaration is a
    /// statement of intent, not a contract the engine can verify semantically.
    /// `globs` carries the declaration verbatim so the journal shows what was
    /// expected without a reader having to fetch the playbook version.
    ///
    /// `detail` is `None` for the ordinary case (the globs matched no file) and
    /// carries the reason when capture itself failed (an unreadable match, a path
    /// escaping its scope root). Fields default per the additive convention; old
    /// logs never carry the variant at all.
    /// A successful node's output lacks fields it declares in
    /// `outputs.fields` (issue #67 item 4): the output is not a JSON object,
    /// or the object has no such key. A warning only; the node keeps its
    /// status. `fields` lists the missing ones in declaration order.
    OutputFieldsMissing {
        #[serde(default)]
        node: String,
        #[serde(default)]
        fields: Vec<String>,
    },
    /// How a node with `continue_session` started (issue #67 item 1): `warm`
    /// when its first attempt continued the session of `from_node`, else cold
    /// (a fresh agent, as without the field) with the `reason`. Journaled once
    /// per execution, before the first attempt.
    SessionHandoff {
        #[serde(default)]
        node: String,
        #[serde(default)]
        from_node: String,
        #[serde(default)]
        warm: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// `fork` when the node forked its source's session (warm or
        /// cold); absent for a continuation and in older journals.
        /// Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },
    // --- host execution mode (0.23.0) ---
    /// An agent attempt of a host-mode run became a host task (see
    /// `crate::host_task`): the engine spawned nothing and waits for the host
    /// session that started the run to execute `task_id` with its own
    /// subagent and submit the reply. Journaled by the drive before it parks.
    /// The prompt texts live in the run directory (`prompt_ref`,
    /// `role_prompt_ref`, relative to it), never in the event.
    ///
    /// Safe to skip up to the next checkpoint: an older apb that does not know
    /// the type loses only this record. The attempt it belongs to still ends
    /// with its own `attempt_finished` and `node_finished`. Every field
    /// defaults, so a shape a newer apb writes still reads.
    HostTaskRequested {
        #[serde(default)]
        task_id: String,
        #[serde(default)]
        node: String,
        #[serde(default)]
        attempt: u32,
        #[serde(default)]
        prompt_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role_prompt_ref: Option<String>,
        /// Paths of the skills the step may load (materialized from the run
        /// snapshot).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skills: Vec<String>,
        #[serde(default)]
        workdir: String,
        /// The node's declared `outputs` contract, as JSON.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outputs: Option<serde_json::Value>,
        /// Wall-clock milliseconds by which the task must be submitted (the
        /// node's timeout); `None` without a timeout.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline_ms: Option<u64>,
        /// The model a fallback entry or tier routing declares for this
        /// chain step; a hint the host may ignore (the host picks its own
        /// model). The profile's own executor gives none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_hint: Option<String>,
        /// Which step of the profile's executor chain the task runs (its
        /// primary, a fallback entry or a routed tier): the label of
        /// `model_hint`. `None` for old logs. Additive, read leniently.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        hint_source: Option<crate::host_task::hint::HintSource>,
        /// For the first task of a later chain step: the attempt that closed
        /// the previous step and how (`failed`, `expired`, ...), so the
        /// journal says why this task exists before `fallback_triggered`
        /// lands at the node's end. Additive, read leniently.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        fallback_of: Option<crate::host_task::hint::FallbackOf>,
        /// `model_hint`, `hint_source` and `fallback_of` as the one English
        /// line every surface shows (the same text as a pending task's
        /// `hint_note`). `None` for old logs. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hint_note: Option<String>,
    },
    /// A host task was closed: the host submitted it (`submitted_by: host`,
    /// `client` names the MCP host), or the engine closed it (`submitted_by:
    /// engine`, status `expired`, `cancelled`, `interrupted` or `superseded`, the last when a resume re-exposed another open task of the node). The reply
    /// text lives in the run directory (`output_ref`).
    ///
    /// Safe to skip up to the next checkpoint: an older apb that does not know
    /// the type loses only this record; the attempt still ends with its own
    /// `attempt_finished`. Every field defaults.
    HostTaskSubmitted {
        #[serde(default)]
        task_id: String,
        /// `succeeded`, `failed`, `blocked`, or an engine closure.
        #[serde(default)]
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_ref: Option<String>,
        /// Token usage the host reported, if any (`source: reported`). Read
        /// leniently like `attempt_finished.usage`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_usage"
        )]
        usage: Option<apb_core::agent_output::AgentUsage>,
        #[serde(default)]
        submitted_by: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        /// The model the host reports it actually ran the task on, when it
        /// says so; never inferred by apb. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// A `cli` run started by an MCP host session could not start any CLI
    /// of an agent step's chain (every binary missing, or not logged in), so
    /// the step continues as a host task (see `crate::host_task`). `attempt`
    /// is the host task's attempt; `reason` the last start failure. Later
    /// steps keep using their CLIs.
    ///
    /// Safe to skip up to the next checkpoint: an older apb that does not know
    /// the type loses only this record; the attempt still ends with its own
    /// `attempt_finished`. Every field defaults.
    ExecutionFallback {
        #[serde(default)]
        node: String,
        #[serde(default)]
        attempt: u32,
        #[serde(default)]
        reason: String,
    },
    // --- end host execution mode ---
    DeliverableMissing {
        #[serde(default)]
        node: String,
        #[serde(default)]
        globs: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    // --- 0.23.0: run provenance, goal criteria, protected paths ----------
    /// A node moved `HEAD` of the git tree it ran in (C7): the commits it
    /// made, newest first. Written only on a git tree with a commit and only
    /// when `HEAD` moved forward on the branch the node started on, just before the node's `node_finished`, so it is
    /// safe to skip up to that checkpoint: it records history, the engine
    /// never reads it back. `omitted` counts commits past the listed ones.
    ArtifactsCommitted {
        #[serde(default)]
        node: String,
        #[serde(default)]
        before: String,
        #[serde(default)]
        after: String,
        #[serde(default)]
        commits: Vec<CommittedArtifact>,
        #[serde(default, skip_serializing_if = "is_zero")]
        omitted: usize,
        /// The branch the node committed on (`refs/heads/x`); `None` on a
        /// detached HEAD and in old events. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        /// The attempt id (the seq of its `attempt_started`) of the attempt
        /// that ended the execution. Display only. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<u64>,
        /// `HEAD` as each attempt of the execution left it, in attempt
        /// order: an attempt's commits are the range from the previous
        /// head (or `before`) to its own. Display only, read leniently.
        /// Additive.
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "lenient_default"
        )]
        attempts: Vec<AttemptHead>,
    },
    /// One goal criterion checked when the run reached a finish node (C1):
    /// `check` is `script`, `marker` or `manual`; `status` is `passed`,
    /// `failed`, `manual` (left to a person) or `error` (the check could not
    /// run), with `detail` saying why. `enforced` marks a script or marker
    /// criterion under `goal.enforce: true`. Written before the finish
    /// node's `node_finished`, so it is safe to skip up to that checkpoint;
    /// an enforced failure also journals a `run_error` there.
    GoalChecked {
        #[serde(default)]
        index: usize,
        #[serde(default)]
        description: String,
        #[serde(default)]
        check: String,
        #[serde(default)]
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        enforced: bool,
    },
    /// An agent_task attempt changed files its node protects (C6): each
    /// path with `modified`, `deleted` or `added`. The engine restored them
    /// from its pre-attempt copy (`restore_failed` names any it could not)
    /// and a reported success was rejected. Written before the attempt's
    /// `attempt_finished`; the next checkpoint is the node's
    /// `node_finished`, and it is safe to skip up to there: the attempt's
    /// own result carries the effect.
    ProtectedPathsModified {
        #[serde(default)]
        node: String,
        #[serde(default)]
        attempt: u32,
        #[serde(default)]
        changes: Vec<ProtectedChange>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        restore_failed: Vec<String>,
        /// Where the snapshot copies were kept because a path could not be
        /// restored; absent when everything was restored and the copies
        /// were removed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kept_copies: Option<String>,
    },
    /// A script `success_check` passed: what its result is bound to (spec
    /// 2026-11-03-evidence-freshness-design). Written right after the
    /// script exited, inside the attempt, before its `attempt_finished`;
    /// the next checkpoint is the node's `node_finished` (or the pause that
    /// interrupts it), and it is safe to skip up to there: it changes no
    /// state, only what the run outcome says about the check. Additive
    /// variant.
    EvidenceBound {
        #[serde(default)]
        node: String,
        #[serde(default)]
        attempt: u32,
        /// `success_check`. Free text, so a check a newer apb binds reads.
        #[serde(default)]
        check: String,
        /// The directory the check ran in.
        #[serde(default)]
        root: String,
        /// The globs the check declares it reads; empty for the whole tree.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        scope: Vec<String>,
        /// The workspace fingerprint of the scope after the check exited;
        /// absent when it could not be taken.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fingerprint: Option<String>,
    },
    /// The same fingerprints again at the finish node, after the baseline's
    /// after snapshot and before the goal criteria: one per distinct root
    /// and scope the current bindings name. The finish node's
    /// `node_finished` follows; safe to skip, no state. Additive variant.
    EvidenceObserved {
        #[serde(default, deserialize_with = "lenient_default")]
        observations: Vec<EvidenceObservation>,
    },
    /// How the tree of a `read_only` node is held for one attempt (a
    /// script's one run): the tier and, for a detected tier, what the
    /// before-state covered. Written right after the attempt's
    /// `attempt_started` (a script, which journals none, right before it
    /// runs); the next checkpoint is the node's `node_finished` (or the
    /// pause that interrupts it), and it is safe to skip up to there: it
    /// changes no state. Additive variant.
    ReadOnlyChecked {
        #[serde(default)]
        node: String,
        /// The attempt checked; 1 for a script.
        #[serde(default)]
        attempt: u32,
        /// A shape a newer apb wrote (a tier or a limit this binary does
        /// not know) reads as the default: `detected`, no counts.
        #[serde(default, deserialize_with = "lenient_default")]
        check: ReadOnlyCheck,
    },
    /// A `read_only` node changed its tree in the detected tier: each
    /// changed path by name (never content), at most a fixed number with
    /// `truncated` counting the rest. Written before the attempt's
    /// `attempt_finished { failed }`; the next checkpoint is the node's
    /// `node_finished`, and it is safe to skip up to there: the node's own
    /// failure carries the effect. Additive variant.
    ReadOnlyViolated {
        #[serde(default)]
        node: String,
        /// The attempt that changed the tree; 0 for a shape without one.
        #[serde(default)]
        attempt: u32,
        /// A tier this binary does not know reads as `detected`.
        #[serde(default, deserialize_with = "lenient_default")]
        tier: ReadOnlyTier,
        #[serde(default, deserialize_with = "lenient_default")]
        changes: Vec<ReadOnlyChange>,
        /// How many changed paths were left out of `changes`.
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        truncated: u64,
        /// The run-relative evidence file
        /// (`read_only/<node>/<n>.json`), when it was written.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence: Option<String>,
        /// Other members of a concurrent batch whose attempts overlapped
        /// this attempt; the change cannot be attributed to one of them.
        /// Empty on the sequential arm. Additive.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        concurrent_with: Vec<String>,
    },
    // --- end of the 0.23.0 block -------------------------------------------
    /// Every hop the drive loop actually took out of a node (spec
    /// 2026-07-20-run-reliability, widened by #82): a declared edge (bounded or
    /// not), or a `defaults.on_failure` policy hop that consulted no edge at
    /// all. `RunState::fold` puts every record into `journaled_hops`, and
    /// additionally counts it into `edge_counts` when it is neither a policy
    /// route nor `uncounted` - that is the single site a bounded edge's
    /// `max_traversals` budget is spent, unchanged from before. A resume
    /// restores loop progress exactly because the counts come from the
    /// journal.
    EdgeTraversed {
        from: String,
        to: String,
        /// True when the hop was taken by the `defaults.on_failure` policy
        /// rather than by a declared edge (spec 2026-08-05 section 1.5 /
        /// Task 4). The policy pushes its handler onto the frontier without
        /// consulting any edge, so nothing in the journal used to record where
        /// the run went and no reconstruction from the journal could see the
        /// handler (`parallel::pending_heads`). Recording it as a traversal
        /// makes it visible to that one reconstruction rather than duplicating
        /// the failure-policy predicate in a second place; the flag keeps the
        /// record honest about there being no such edge, and keeps the fold
        /// from spending a bounded edge's `max_traversals` budget on it.
        /// Additive: absent in every log written before, and omitted from the
        /// wire whenever false.
        #[serde(default, skip_serializing_if = "is_false")]
        via_policy: bool,
        /// True when this record must NOT consume a bounded edge's
        /// `max_traversals` budget: an unbounded declared edge (there is no cap
        /// to spend), or a hop journaled outside the single counting site in
        /// `advance_frontier`. Polarity is dictated by back-compatibility:
        /// every record written before this field existed was a counted bounded
        /// traversal, so the serde default has to read as "counted". Named
        /// `uncounted` rather than `unbounded` because the `max_loops` fallback
        /// hop may cross an edge that genuinely IS bounded while still needing
        /// not to change accounting. Additive: absent in every log written
        /// before, and omitted from the wire whenever false.
        #[serde(default, skip_serializing_if = "is_false")]
        uncounted: bool,
        /// The rendered addresses (`apb_core::edge_address`) of every
        /// selected edge that delivered into `to` in this decision: usually
        /// one, two or more for identical edges, the fallback's for a
        /// `max_loops` exit, empty for a policy hop. Display only: no fold
        /// and no routing reads it. Absent in logs written before it existed;
        /// a shape this binary cannot read decodes as empty.
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "lenient_default"
        )]
        edges: Vec<String>,
    },
    /// A join proceeded WITHOUT one or more of its declared inputs, because no
    /// node the run can still execute reaches them (spec 2026-08-05, Task 4).
    /// Written by drive at the moment it acts on the readiness verdict, listing
    /// every source written off for that decision.
    ///
    /// Its own variant rather than a `SupervisorAction`, for two reasons. It is
    /// engine bookkeeping, so a consumer that reads `SupervisorAction` as "a
    /// supervisor acted" (the dashboard's intervention journal does) would report
    /// a false class. And the same decision is legitimately journaled twice - a
    /// resume re-advancing through `advance_frontier`, or a loop re-entering an
    /// either-or fork - which `run_doctor`'s repeated-action check would read as a
    /// looping supervisor. Fields default per the additive convention; old logs
    /// never carry the variant at all.
    JoinInputDead {
        #[serde(default)]
        node: String,
        #[serde(default)]
        sources: Vec<String>,
    },
    /// A revival (`NodesRevived`) made an earlier `JoinInputDead` write-off
    /// of the join `node` obsolete: `sources` can arrive again because they
    /// are `from_node` or downstream of it (issue #203). The join is weighed
    /// against the revived view and waits for them.
    ///
    /// Pure observability: the readiness verdict comes from the fold of
    /// `NodesRevived`, never from this record, and the fold ignores it.
    /// Additive: fields default and old logs never carry it. It is written
    /// right after the `NodesRevived` it belongs to, so an older binary that
    /// skips both routes the run as 0.25.0 did (see `NodesRevived`), not as
    /// this binary does. A checkpoint follows it unless the driver is killed
    /// in between.
    JoinInputRevived {
        #[serde(default)]
        node: String,
        #[serde(default)]
        sources: Vec<String>,
        #[serde(default)]
        from_node: String,
    },
    /// A drive is about to execute `from_node` again on an operator's or a
    /// supervisor's word (an explicit `--from-node` resume, a supervisor
    /// retry, continue-from, patch, or a move off a review gate; an automatic
    /// restart of interrupted work revives nothing), and with it
    /// `nodes`: `from_node` and every node only downstream of it (issue
    /// #203). From here on the fold reads each of them as not yet run for
    /// routing and join readiness (`RunState::revived`) until it starts
    /// or finishes again: its earlier result, hops and policy marks stay in
    /// the run's history and are left out of routing on read; its hops are
    /// dropped once it runs again. A `from_node` that has not started again
    /// is a re-run the drive owes: a plain resume re-runs it, and a later
    /// explicit re-run supersedes it (`superseded`). Every later readiness decision of
    /// the drive (each advance, a batch tail, a later resume) sees the same
    /// view, so a join fed by a revived branch waits for it.
    ///
    /// Journaled only when the revival changes something (a revived node has
    /// a result, a hop or a mark), so a fresh run never carries it. Additive:
    /// fields default, old logs never carry it. An older apb skips it and
    /// folds the earlier results back in, which is the routing before this
    /// fix, not a corrupt state; a run revived by this binary must therefore
    /// not be driven by 0.25.0 or older. Every node an older binary did run
    /// leaves the revival on its own `NodeStarted`/`NodeFinished`, so this
    /// binary resuming after it does not mis-route. A checkpoint follows it
    /// unless the driver is killed in between.
    NodesRevived {
        #[serde(default)]
        from_node: String,
        #[serde(default)]
        nodes: Vec<String>,
        /// The owed re-runs (earlier `from_node`s not started again) this
        /// explicit request supersedes: the latest choice wins. Their
        /// revivals end, so the nodes only they covered read their earlier
        /// results again. Carried on the first record of a request.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        superseded: Vec<String>,
    },
    /// A node inside the branches of a fork that declares
    /// `fork.on_branch_failure` (issue #195) finished failed, and the fork's
    /// policy took over: `fail_fast` cancels the other branches and routes to
    /// `target` (the fork's `on_failure`), `cancel_siblings` cancels them and
    /// lets the failed node follow its own routing (`target` absent). Written
    /// right after the failed node's `NodeFinished`. Under `fail_fast` the
    /// failed node's own outgoing edges are not taken (the fold records that),
    /// so a resume does not follow them either. Additive: old logs never carry
    /// it, and a checkpoint (the cancellations' `NodeFinished`, the next node's)
    /// follows it.
    BranchFailed {
        #[serde(default)]
        fork: String,
        #[serde(default)]
        node: String,
        #[serde(default)]
        policy: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    /// One node a fork's branch-failure policy cancelled (issue #195): a
    /// running branch node that was interrupted, a branch head that never
    /// started, or a fork join that will now never run. Written after that
    /// node's `cancelled` `NodeFinished`; the cancelled node routes nowhere, so
    /// a resume does not run what lies behind it. Additive.
    BranchCancelled {
        #[serde(default)]
        fork: String,
        #[serde(default)]
        node: String,
        /// The branch node whose failure triggered the cancellation.
        #[serde(default)]
        failed_node: String,
    },
    /// A join with `require: all_succeeded` (issue #195) refused to run
    /// because an incoming branch arrived failed or can never arrive (a dead
    /// arrival). Written between the join's `NodeStarted` and its failed
    /// `NodeFinished`; the join then follows only a failure route (a
    /// conditional or fallback edge, or `defaults.on_failure`), and without one
    /// the run fails with `reason`. Additive.
    JoinRefused {
        #[serde(default)]
        node: String,
        /// The inputs that did not arrive succeeded, in incoming-edge order.
        #[serde(default)]
        sources: Vec<String>,
        #[serde(default)]
        reason: String,
    },
    /// An interactive node's agent asked the user a question (spec
    /// 2026-07-20-interactive-nodes). Written by drive when it observes a new
    /// `questions.jsonl` entry for the node (single-writer, like
    /// `ReviewRequested`). Additive variant: old logs never carry it.
    QuestionAsked {
        node: String,
        question: String,
        #[serde(default)]
        options: Vec<String>,
    },
    /// The N-th answer matched the N-th asked question for a node
    /// (count-based consumption, like `ReviewDecided`). `answered_by` is one
    /// of `"human"`, `"supervisor"`, `"timeout"`.
    QuestionAnswered {
        node: String,
        answer: String,
        answered_by: String,
    },
    /// An explanatory record for a run that is about to terminate abnormally
    /// (issue #42 finding 3): written immediately before a `run_finished`
    /// whose outcome is `"failed"` on every scheduler drive-loop path (no
    /// matching outgoing edge, a stalled resume, an exceeded step budget) and
    /// every prepare/refusal path (a missing or drifted connector permit, a
    /// profile bundle mismatch, a sub-playbook that failed to resolve or
    /// prepare) that would otherwise leave the log with no record of why.
    /// Carries the verbatim engine error text, and the node id when the
    /// failure is attributable to one node (`None` for a run-level failure,
    /// for example exceeding the step budget). `#[serde(default)]` on both
    /// fields: old logs never carry this variant at all, so there is nothing
    /// to default FROM, but a future additive field on it should still follow
    /// this convention.
    RunError {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
        #[serde(default)]
        reason: String,
    },
    // --- baseline check and attempt notes ---------------------------------
    /// One baseline check's snapshot. `phase` is `before` (taken once,
    /// before the first node that can act) or `after` (at the finish node);
    /// `status` is `observed`, `unknown` (the source could not be read, with
    /// `reason`) or `missed` (an acting node started before any before
    /// snapshot, so none can be honest). `input_digest` pins what was read
    /// (rendered connector args, script content, project commands), and a
    /// mismatch between the two phases makes every comparison unknown.
    /// `inherited_from` names the run a `continued_from` successor took its
    /// before snapshot from.
    ///
    /// Safe to skip up to the next checkpoint: a before snapshot is written
    /// before the acting node's `node_started`, whose `node_finished` (or a
    /// `run_paused` / `run_aborted`) follows; an after snapshot is written
    /// before the finish node's `node_finished`.
    BaselineObserved {
        #[serde(default)]
        check: String,
        #[serde(default)]
        phase: String,
        #[serde(default)]
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "BTreeMap::is_empty",
            deserialize_with = "lenient_default"
        )]
        observations: BTreeMap<String, apb_core::baseline::Observation>,
        #[serde(default)]
        input_digest: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        inputs: Vec<String>,
        /// The project commands a `project_checks` source discovered at
        /// before; the after snapshot runs exactly these.
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "lenient_default"
        )]
        commands: Vec<apb_core::project_checks::ProjectCommand>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workdir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inherited_from: Option<String>,
    },
    /// One observation's comparison at the finish: the rule, both values,
    /// the verdict (`met`, `not_met`, `unknown`), and whether the after
    /// value is strictly worse than the before one. `enforced` marks a
    /// comparison under `baseline_check.enforce: true`. Written before the
    /// finish node's `node_finished`, like `goal_checked`, so it is safe to
    /// skip up to that checkpoint.
    /// The playbook's `follow_up` read once after a successful run ended.
    /// Appended only after a `run_finished { outcome: succeeded }`, at most
    /// once per run. A checkpoint (see `is_checkpoint`). Additive variant.
    FollowUpObserved {
        #[serde(default)]
        check: String,
        /// `observed`, `unknown` (the source could not be read, `reason`
        /// says why) or `missed` (read later than `grace`; nothing was
        /// read).
        #[serde(default)]
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        observations: std::collections::BTreeMap<String, apb_core::baseline::Observation>,
        /// One per observation, in `observe` order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        results: Vec<FollowUpResult>,
        /// `met` (every result met), `not_met` (any not met) or `unknown`.
        #[serde(default)]
        verdict: String,
        /// The seq of the `run_finished` it follows.
        #[serde(default)]
        finished_seq: u64,
        #[serde(default)]
        due_at_ms: u64,
        #[serde(default)]
        observed_at_ms: u64,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        input_digest: String,
    },
    BaselineCompared {
        #[serde(default)]
        check: String,
        #[serde(default)]
        observation: String,
        #[serde(default)]
        rule: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        before: Option<apb_core::baseline::Observation>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        after: Option<apb_core::baseline::Observation>,
        #[serde(default)]
        verdict: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        regressed: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        enforced: bool,
    },
    /// The process environment an agent attempt started with under a
    /// profile's `process_env: allowlist`: how many operator variables it
    /// kept and which ones it did not get (names only, never values).
    /// Journaled only for allowlist attempts, right before the spawn. A
    /// report with no state effect; the node's `node_finished` or a
    /// `run_paused` follows, so it is safe to skip. Additive variant.
    AgentEnvApplied {
        node: String,
        #[serde(default)]
        attempt: u32,
        #[serde(default)]
        agent: String,
        #[serde(default)]
        kept: u32,
        /// Operator variables not passed on, sorted, at most the first 200.
        #[serde(default)]
        withheld: Vec<String>,
        /// How many more were withheld beyond `withheld`.
        #[serde(default)]
        withheld_more: u32,
        /// The profile's exact `allow` names the operator's env does not set.
        #[serde(default)]
        absent: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<String>,
        /// What forced the allowlist on a profile that inherits
        /// (`isolation`); `None` when the profile asked for it itself.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        forced_by: Option<String>,
    },
    /// The findings and warnings an attempt reported (its status file, or a
    /// host submission merged into it), after sanitizing: `dropped` counts
    /// the malformed entries, `dropped_reasons` says why (at most five).
    /// Reported only: notes never change a status, an output or a route.
    /// Written right before the attempt's `attempt_finished`; the node's
    /// `node_finished` or a `run_paused` follows, so it is safe to skip.
    AttemptNotes {
        #[serde(default)]
        node: String,
        #[serde(default)]
        attempt: u32,
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "lenient_default"
        )]
        findings: Vec<apb_core::run_notes::Finding>,
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "lenient_default"
        )]
        warnings: Vec<apb_core::run_notes::NoteWarning>,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        dropped: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dropped_reasons: Vec<String>,
    },
    /// What an agent attempt really saw differs from what apb handed it: a
    /// tool apb's channels need is missing (the shell a node's connectors
    /// are called through, the ask-server's `ask_user` on a live node), an
    /// MCP server apb passed is absent or not connected, or a server other
    /// than apb's own is present under a strict MCP config. Names only.
    /// Checked only where the agent reports its tools (the stream
    /// transport). Reported only: it changes no status. Written right before
    /// the attempt's `attempt_finished`; the node's `node_finished` or a
    /// `run_paused` follows, so it is safe to skip. Additive variant.
    ToolExposureMismatch {
        #[serde(default)]
        node: String,
        #[serde(default)]
        attempt: u32,
        #[serde(default)]
        agent: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        missing_tools: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        missing_servers: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unexpected_servers: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<String>,
    },
    /// A visit of a list node (`list:`) started: the items it holds after
    /// the filter, how many the filter dropped, and their digest. `reopened`
    /// marks a supervisor retry after a failed visit. Written before any
    /// item runs; safe to skip up to the node's `node_finished` or a
    /// `run_paused`, which always follows. Additive variant.
    ListStarted {
        node: String,
        #[serde(default)]
        total: u32,
        #[serde(default)]
        filtered_out: u32,
        #[serde(default)]
        items_digest: String,
        #[serde(default)]
        batch_size: u32,
        #[serde(default)]
        parallel: u32,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reopened: bool,
        /// Why the visit of a list with `skip` skips nothing, decided once
        /// when the visit starts and read, never recomputed, by its opening
        /// steps and their recovery; absent when the visit may skip and for
        /// every list without `skip`. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skip_refused: Option<String>,
    },
    /// The ids admitted into batch `batch` (from 1) of a list visit. Safe to
    /// skip like `list_started`. Additive variant.
    ListBatchStarted {
        node: String,
        #[serde(default)]
        batch: u32,
        #[serde(default)]
        items: Vec<String>,
    },
    /// Where one item of a list visit went: `passed`, `rejected` (it runs
    /// again), `needs_look` or `interrupted` (back to pending). `output` is
    /// the compact JSON of the item's declared outputs, clipped. `carried`
    /// marks an item a `rerun: not_passed` visit kept from the previous one.
    /// Every item of a batch settles before the next batch starts. Safe to
    /// skip like `list_started`. Additive variant.
    ListItemSettled {
        node: String,
        #[serde(default)]
        item: String,
        #[serde(default)]
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verdict: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default)]
        round: u32,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        carried: bool,
        /// Which check decided (`output`, `script`, `connector`, `judge`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check: Option<String>,
        /// The digest of the item's content: `rerun: not_passed` carries a
        /// passed item only while its content is the same, and a later
        /// visit shows an item what it reported before only then.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<String>,
        /// The earlier run this item passed in, for an item a `list.skip`
        /// settled without running it in this visit. A skipped row is
        /// never carried into a later visit. Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skipped_from: Option<String>,
        /// The skip digest of the item (a `list.skip` compares it): minted
        /// by a fresh settlement whose step executed in this visit, kept by
        /// a carried row as it had it, the source's stamp on a skipped row.
        /// Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skip_digest: Option<String>,
        /// Why the visit stopped stamping, on the first settlement after a
        /// skipping list saw the run's scripts copy differ from the pin at
        /// either end of an item: once per list execution, display only.
        /// Additive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skip_latched: Option<String>,
        /// The item snapshot taken for this settlement, with the item's
        /// full output; absent when none was taken. Display and storage
        /// only, read leniently. Additive.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        result: Option<apb_core::result_store::ResultStamp>,
    },
    /// The pilot slice of a list visit (`list.pilot`): the ids run before
    /// the pilot gate, in source order, and the pilot round (1 for the first
    /// slice, one more after each `revise`). Written before the slice's first
    /// `list_batch_started`. Safe to skip up to the node's `node_finished`
    /// or a `run_paused`; a run that writes it carries the run guard
    /// `list_pilot`. Additive variant.
    ListPilot {
        #[serde(default)]
        node: String,
        #[serde(default)]
        round: u32,
        #[serde(default)]
        items: Vec<String>,
    },
    /// A list visit ended before every item ran: `reason` is `pilot` (the
    /// pilot gate was answered `stop`) or `stop_when` (the early-stop rule
    /// held), `detail` the sentence the surfaces show. Written before the
    /// node's `node_finished`. Safe to skip like `list_pilot`. Additive
    /// variant.
    ListStopped {
        #[serde(default)]
        node: String,
        #[serde(default)]
        reason: String,
        #[serde(default)]
        detail: String,
    },
    /// The known problems shown to the run's agents (see
    /// `crate::known_problems`), worked out once at start: each shown
    /// problem's stored texts (already scrubbed and capped) and the agent
    /// nodes it is shown to, and why the other significant ones are hidden.
    /// Written right after `run_provenance`, only for a playbook whose
    /// `known_problems:` block shows anything; the prompt section of every
    /// later attempt, resume included, is rebuilt from it. Safe to skip up to
    /// the next checkpoint: an older apb's prompts simply lack the section.
    /// Additive variant.
    KnownProblemsShown {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        shown: Vec<apb_core::known_problems::ShownProblem>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hidden: Vec<apb_core::known_problems::HiddenProblem>,
        /// Problems of a file this installation did not write: only
        /// counted, never named.
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        unsigned: u32,
    },
    /// The run's budget (see `crate::budget`): at start, from the playbook's
    /// block and the run argument, and at each resume that sets or raises
    /// it. The latest one is in force. Safe to skip up to the next
    /// checkpoint: an older apb then drives the run without its budget.
    /// Additive variant.
    BudgetSet {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usd: Option<f64>,
        #[serde(default, deserialize_with = "lenient_default")]
        on_no_estimate: apb_core::budget::OnNoEstimate,
        /// `playbook`, `run` or `resume`; a source a newer apb wrote reads
        /// as absent.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        source: Option<apb_core::budget::BudgetSource>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        by: Option<crate::pause::kind::PauseBy>,
        /// Whether the dollar limit counts subscription equivalents
        /// (`billing.budget_counts_subscription` when it was set); absent
        /// counts every reported cost.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        counts_subscription: Option<bool>,
    },
    /// One budget gate decision other than a plain admission, before a
    /// gated node or (`batch`) a list batch. A `paused` decision is always
    /// followed by `run_paused`, a checkpoint. Additive variant.
    BudgetGate {
        #[serde(default)]
        node: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        items: Option<u32>,
        decision: crate::budget::kind::GateDecision,
        basis: crate::budget::kind::GateBasis,
        /// The node's median spend the gate weighed. Read leniently.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        need: Option<crate::budget::kind::BudgetAmount>,
        /// What was left per limited dimension, where known. Read leniently.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        remaining: Option<crate::budget::kind::BudgetAmount>,
        /// What the run had spent. Read leniently.
        #[serde(default, deserialize_with = "lenient_default")]
        spent: crate::budget::kind::BudgetSpent,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        by: Option<crate::pause::kind::PauseBy>,
    },
    /// The run's notification subscription (see `crate::notify`): at start,
    /// at a sub-playbook's start (`source: parent`), and when a person
    /// changes it on the live run (`by: operator`). The latest one is in
    /// force; `target: None` turns notifications off, with `problem` saying
    /// why when a default could not be used. Safe to skip up to the next
    /// checkpoint: an older apb then sends no notifications. Additive
    /// variant.
    NotifySet {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        target: Option<crate::notify::record::NotifyTargetRecord>,
        /// `review`, `question`, `paused`, `finished`; a name a newer apb
        /// wrote is ignored.
        #[serde(default)]
        on: Vec<String>,
        /// `run`, `project`, `machine`, `person` or `parent`.
        #[serde(default)]
        source: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        by: Option<crate::pause::kind::PauseBy>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        problem: Option<String>,
        /// The reminder cadence in force (active run milliseconds), from
        /// the machine's `policy.yaml`; an older apb ignores it and sends
        /// no reminder; reminders are best effort across binary versions.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        remind_ms: Vec<u64>,
    },
    /// An ordinary retry of `node` waits `delay_ms` of active run time
    /// before it starts (`retry_delay`). Written right after the failed
    /// attempt's events. The deferral stays open until the node's next
    /// `AttemptStarted`, its `NodeFinished`, or `RunAborted`; while any is
    /// open, every `NodeFinished` and `RunPaused` is followed by a
    /// [`EventPayload::DeferredRetryGuard`] in the same write (see
    /// [`EventLog`]). Not a checkpoint. Additive.
    RetryDeferred {
        #[serde(default)]
        node: String,
        /// The attempt id (the seq of its `AttemptStarted`) of the failed
        /// attempt the retry follows.
        #[serde(default)]
        after_attempt: u64,
        /// The retry number the delayed attempt runs as, 1-based within its
        /// chain step.
        #[serde(default)]
        retry: u32,
        /// The chain step the delayed attempt runs on (0-based index into
        /// the binding's chain).
        #[serde(default)]
        step: u32,
        /// The digest of the binding snapshot the delayed attempt runs on
        /// (`runs/<id>/bindings/<digest>.json`).
        #[serde(default)]
        binding: String,
        #[serde(default)]
        delay_ms: u64,
        /// The failed attempt's `failure_kind`, when it had one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure_kind: Option<String>,
    },
    /// The nodes whose retry is still deferred, written in the same write
    /// right after a checkpoint while any deferral is open. An apb that does
    /// not know it finds an unknown event after the last checkpoint and
    /// refuses to continue the run, so no binary that cannot honour the
    /// deferral re-runs the node at once. Not a checkpoint. Additive.
    DeferredRetryGuard {
        #[serde(default)]
        open: Vec<String>,
    },
    /// A `success_check` with `prove_fails_first` ran before the first
    /// attempt of an effect scope (spec node-contracts D4). The proof's red
    /// result is the only record that a later pass means something, and a
    /// green one is no attempt, so no existing event could carry it without
    /// faking an attempt. Safe to skip: not a checkpoint; an older apb loses
    /// only the proof line. Additive.
    CheckProved {
        node: String,
        script: String,
        /// The check failed, so a later pass can be told from no work.
        failed_first: bool,
        /// `fail` or `skip`; set only when `failed_first` is false.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_green_before: Option<String>,
        /// The check changed the observed tree, or the comparison was
        /// partial: the node failed and the outcome above decides nothing.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        changed_tree: bool,
    },
    /// The features of the run's definition an older apb would silently
    /// drop (`apb_core::validate::GuardedFeature` names). Written after
    /// `run_provenance` and after each `patch_applied` (an empty list ends
    /// the guard), and while the latest one is non-empty, after every
    /// checkpoint in the same write. An apb that does not know it finds an
    /// unknown event after the last checkpoint and refuses to continue the
    /// run; one that does not know a feature it names refuses the same way.
    /// Not a checkpoint. Additive.
    RunGuard {
        #[serde(default)]
        requires: Vec<String>,
    },
    /// The driver stopped with only deferred retries left and freed the
    /// run's busy lock; a waker resumes the run at `wake_at_ms` (epoch
    /// milliseconds). The run stays `running`. Not a checkpoint. Additive.
    DriveReleased {
        #[serde(default)]
        wake_at_ms: u64,
        /// The nodes whose retry is deferred.
        #[serde(default)]
        nodes: Vec<String>,
    },
    /// A deferred retry of `node` was told to start now instead of at its
    /// due time. Display only. Not a checkpoint. Additive.
    RetryExpedited {
        #[serde(default)]
        node: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_option"
        )]
        by: Option<crate::resume_kind::ExpediteBy>,
    },
}

/// The version of this apb binary, as `RunProvenance.apb` and
/// `RunResumed.apb` record it.
pub fn apb_version() -> Option<String> {
    Some(env!("CARGO_PKG_VERSION").to_string())
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

impl EventPayload {
    /// A `node_finished` with no artifacts and no result snapshot: what
    /// every writer but a settlement of node work journals. Fields added
    /// later default here, so a construction does not name them.
    pub fn node_finished(
        node: impl Into<String>,
        status: impl Into<String>,
        attempt: u32,
        output: impl Into<String>,
    ) -> Self {
        Self::node_settled(node, status, attempt, output, Vec::new(), None)
    }

    /// A `node_finished` of settled node work, with its captured artifacts
    /// and the result snapshot taken for it.
    pub fn node_settled(
        node: impl Into<String>,
        status: impl Into<String>,
        attempt: u32,
        output: impl Into<String>,
        artifacts: Vec<apb_core::cache::ArtifactRef>,
        result: Option<apb_core::result_store::ResultStamp>,
    ) -> Self {
        EventPayload::NodeFinished {
            node: node.into(),
            status: status.into(),
            attempt,
            output: output.into(),
            artifacts,
            result,
        }
    }

    /// A `fallback_triggered`: the one construction, so a field added later
    /// defaults here. `models` are the closed step's model and the model of
    /// the step taken instead (in host mode, the profile's hints).
    pub fn fallback_triggered(
        node: impl Into<String>,
        from: String,
        to: String,
        profile: Option<String>,
        models: (Option<String>, Option<String>),
        reason: Option<crate::execution_identity::CloseReason>,
        executed_by: Option<String>,
    ) -> Self {
        let (from_model, to_model) = models;
        EventPayload::FallbackTriggered {
            node: node.into(),
            from,
            to,
            profile,
            from_model,
            to_model,
            reason,
            executed_by,
        }
    }

    /// A `review_requested` of a plain gate: no title, prompt,
    /// recommendation, plan or binding. Fields added later default here, so
    /// a construction does not name them.
    pub fn review_requested(
        node: impl Into<String>,
        options: Vec<String>,
        instruction: impl Into<String>,
    ) -> Self {
        EventPayload::ReviewRequested {
            node: node.into(),
            options,
            title: None,
            instruction: instruction.into(),
            prompt: None,
            recommendation: None,
            plan_digest: None,
            binding: None,
            person_only: false,
        }
    }

    /// A `review_decided` as a review channel decision makes it: no
    /// `decided_by`, binding or channel.
    pub fn review_decided(
        node: impl Into<String>,
        decision: impl Into<String>,
        note: impl Into<String>,
        plan_digest: Option<String>,
    ) -> Self {
        EventPayload::ReviewDecided {
            node: node.into(),
            decision: decision.into(),
            note: note.into(),
            plan_digest,
            decided_by: None,
            binding: None,
            via: None,
        }
    }
}

/// Who decided a gate other than a person through a review channel
/// (`review_decided.decided_by`). Any value at all means "not a person":
/// the consent grader and the decision labels read only an absent field as
/// a person's decision, so a value this binary does not know (a newer
/// apb's decider) reads as [`DecidedBy::Unknown`], never as absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum DecidedBy {
    /// The gate's declared `unattended: { decide }` outcome in an
    /// unattended run. Never a person's consent.
    Unattended,
    /// A decision model's enforced review recommendation (`auto_decide`),
    /// posted by the engine. Never a person's consent.
    Model,
    /// A decider this binary does not know ([`lenient_decided_by`] reads
    /// any value it cannot decode as this). Never a person's consent.
    Unknown,
}

/// `decided_by` (and a review channel entry's `by`) as optional data that
/// fails closed: absent or `null` is `None` (a person, and every old
/// line); any other value is the decider it names, or
/// [`DecidedBy::Unknown`] when this binary cannot read it.
pub(crate) fn lenient_decided_by<'de, D>(d: D) -> Result<Option<DecidedBy>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(v.filter(|v| !v.is_null())
        .map(|v| serde_json::from_value(v).unwrap_or(DecidedBy::Unknown)))
}

/// How a `read_only` node's tree is held for one attempt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ReadOnlyTier {
    /// The sandbox binds the tree read-only: a write fails at the OS level.
    Enforced,
    /// No sandbox: a change is detected after the attempt.
    #[default]
    Detected,
    /// Detected, but a limit stopped the before-state short: a change in
    /// the part not covered goes unseen. Never reported as "no change".
    DetectedPartial,
}

/// The limit that made a before-state partial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ReadOnlyLimit {
    /// Too many entries.
    Entries,
    /// Too many bytes to hash.
    Bytes,
}

/// `read_only_checked`: the tier and what the before-state covered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ReadOnlyCheck {
    pub tier: ReadOnlyTier,
    /// Entries the before-state lists; 0 in the enforced tier.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    #[cfg_attr(feature = "ts", ts(type = "number", optional))]
    pub entries: u64,
    /// Bytes the before-state hashed; 0 in the enforced tier.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    #[cfg_attr(feature = "ts", ts(type = "number", optional))]
    pub bytes: u64,
    /// The limit that stopped it short (tier `detected_partial`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub partial: Option<ReadOnlyLimit>,
}

/// One fingerprint of an [`EventPayload::EvidenceObserved`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceObservation {
    #[serde(default)]
    pub root: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope: Vec<String>,
    /// Absent when it could not be taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

/// One changed path of an [`EventPayload::ReadOnlyViolated`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ReadOnlyChange {
    /// The tree-relative path, scrubbed; `HEAD`, `refs` or `index` for a
    /// change of the repository state.
    #[serde(default)]
    pub path: String,
    /// `modified`, `added`, `deleted`, `mode`, `link`, `git_head`,
    /// `git_refs` or `git_index`. Free text, so a kind a newer apb adds
    /// still reads.
    #[serde(default)]
    pub change: String,
}

/// One stream's kept-versus-dropped byte counts for a truncated attempt output
/// ([`EventPayload::AttemptFinished`], bounded agent output). `stream` is one
/// of `stdout`, `stderr`, `stream_log` (the streaming transport's log),
/// `session_copy` (the copied agent session transcript). `dropped_bytes_at_least`
/// is a lower bound: only whole dropped spans are countable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct OutputLoss {
    #[serde(default)]
    pub stream: String,
    #[serde(default)]
    pub kept_bytes: u64,
    #[serde(default)]
    pub dropped_bytes_at_least: u64,
}

/// One commit of an [`EventPayload::PublishPlanned`]: the commit, and
/// whether this run made it (a commit that was already on the branch before
/// the run rides along and is flagged).
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishCommit {
    #[serde(flatten)]
    #[cfg_attr(feature = "ts", ts(flatten))]
    pub commit: CommittedArtifact,
    #[serde(default)]
    pub this_run: bool,
}

/// `HEAD` as one attempt left it, on an [`EventPayload::ArtifactsCommitted`].
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptHead {
    /// The attempt id (the seq of its `attempt_started`).
    pub attempt: u64,
    pub head: String,
}

/// One commit of an [`EventPayload::ArtifactsCommitted`].
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedArtifact {
    #[serde(default)]
    pub sha: String,
    #[serde(default)]
    pub subject: String,
    /// The values of the commit's `Apb-Run` trailers: `None` when they were
    /// not read (an old event, or a git too old to read trailers),
    /// `Some([])` for a commit without one. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub apb_run: Option<Vec<String>>,
}

/// One path of an [`EventPayload::ProtectedPathsModified`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedChange {
    #[serde(default)]
    pub path: String,
    /// `modified`, `deleted` or `added`.
    #[serde(default)]
    pub change: String,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub ts: u128,
    #[serde(flatten)]
    pub payload: EventPayload,
}

pub struct EventLog {
    /// Absolute path of `events.jsonl` - retained so [`Self::resync_seq`] can
    /// re-read the on-disk high-water mark after another writer (a nested
    /// child mirroring a wake onto this parent run) has appended.
    path: PathBuf,
    file: File,
    next_seq: u64,
    /// The file's length after this handle's last write (`u64::MAX` before
    /// its first). Any other length means another writer appended in between
    /// (an `apb connector call` or `apb decide` subprocess of an attempt,
    /// issue #193), so the next append re-reads the high-water mark first
    /// instead of reusing a seq.
    known_len: u64,
    /// How far this handle's latest append got into the file, so a caller
    /// whose append failed knows whether its line is there.
    last_append: AppendMark,
    /// The run's open deferred retries, kept in step with the file so every
    /// checkpoint appended while one is open carries its guard.
    deferrals: DeferralTracker,
    /// Whether the run's definition is guarded, kept in step with the file
    /// so every checkpoint appended while it is carries its `run_guard`.
    run_guard: RunGuardTracker,
    /// The nodes of the executed definition that may hold an edge for a
    /// failure (`parallel::may_hold_nodes`): a failed finish of one of them
    /// is followed, in the same write, by a `run_guard` naming
    /// `failure_held`, so an older apb never carries the held failure.
    failure_hold: std::collections::BTreeSet<String>,
    /// Test seam: the next append leaves this many bytes at the end of its
    /// buffer unwritten and fails, as a writer that dies mid-write would.
    #[cfg(test)]
    fault_write_short: Option<usize>,
}

/// How far an append got into `events.jsonl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AppendMark {
    /// Nothing was written: the append failed (or declined) before its
    /// write began, so its line is known not to be in the file.
    NotWritten,
    /// The write began and failed: part of the line may be in the file,
    /// with no newline after it.
    Torn,
    /// The whole line (JSON and newline) is in the file; a sync after it
    /// may still have failed.
    Whole,
}

impl EventLog {
    /// The run directory this log writes into (the parent of `events.jsonl`).
    pub fn run_dir(&self) -> Option<PathBuf> {
        self.path.parent().map(Path::to_path_buf)
    }

    pub fn create(run_dir: &Path) -> Result<Self, EngineError> {
        apb_core::process_mode::guard()?;
        if let Some(parent) = run_dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match apb_core::fsutil::create_private_dir(run_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        Self::open(run_dir)
    }

    pub fn open(run_dir: &Path) -> Result<Self, EngineError> {
        Self::open_with(run_dir, UnknownPolicy::Refuse, false)
    }

    /// [`Self::open`] for a writer outside the drive (an `apb decide` or
    /// `apb connector call` subprocess, the MCP server): the drive may be
    /// in the middle of an append while the journal is read, so a torn last
    /// line is forgiven here. The seq is settled again under the append
    /// lock, where every line is whole ([`Self::append`]).
    pub(crate) fn open_foreign(run_dir: &Path) -> Result<Self, EngineError> {
        Self::open_with(run_dir, UnknownPolicy::Refuse, true)
    }

    /// [`Self::open`] for the stop path, which only ever appends the
    /// `run_aborted` checkpoint: an unknown event newer than the last
    /// checkpoint does not refuse (see [`read_all_for_stop`], which already
    /// warned about it).
    pub(crate) fn open_for_stop(run_dir: &Path) -> Result<Self, EngineError> {
        Self::open_with(run_dir, UnknownPolicy::Allow, false)
    }

    fn open_with(
        run_dir: &Path,
        policy: UnknownPolicy,
        tolerate_torn_tail: bool,
    ) -> Result<Self, EngineError> {
        // A read-only process opens no write handle: the open below would
        // create a missing journal.
        apb_core::process_mode::guard()?;
        let path = run_dir.join("events.jsonl");
        // Appending is deciding on the journal, so the engine's rule for
        // unknown events applies (see [`read_all`]); the next seq also clears
        // the skipped ones, so an appended event never reuses their seq.
        let (journal, whole_len) = read_journal_snapshot(run_dir, tolerate_torn_tail)?;
        settle_unknown(&journal, policy)?;
        let deferrals = DeferralTracker::new(fold_open_deferrals(&journal.events), whole_len);
        let run_guard = RunGuardTracker::fold(
            journal
                .events
                .iter()
                .map(|e| e.payload.run_guard_requires()),
        );
        let next_seq = journal
            .events
            .iter()
            .map(|e| e.seq)
            .chain(journal.unknown.iter().map(|u| u.seq))
            .max()
            .map_or(0, |s| s + 1);
        let file = apb_core::fsutil::open_append_private(&path)?;
        // Unknown until the first append: another writer may have appended
        // between the read above and this open, and the length now would
        // hide it. The first append therefore settles the seq from the file
        // under the lock.
        let known_len = u64::MAX;
        let unguarded = missing_guard(&journal.events).is_some();
        let mut log = Self {
            path,
            file,
            next_seq,
            known_len,
            last_append: AppendMark::NotWritten,
            deferrals,
            run_guard,
            failure_hold: Default::default(),
            #[cfg(test)]
            fault_write_short: None,
        };
        // A checkpoint with a deferral open and no guard after it: the
        // writer died between the two lines of one append (only a machine
        // crash can split that write). The guard goes in first, before this
        // writer appends anything, so an apb that does not know deferrals
        // refuses the run again. The stop path only ends the run and needs
        // none. Not after a torn tail (a foreign opener forgives one): the
        // guard would merge with it into one bad line mid-journal, while the
        // torn tail alone already keeps every apb from continuing the run.
        let torn = std::fs::metadata(&log.path).is_ok_and(|m| m.len() != whole_len);
        if unguarded && !torn && matches!(policy, UnknownPolicy::Refuse) {
            log.repair_guard();
        }
        Ok(log)
    }

    /// Appends the guard of the open deferrals when the journal's last
    /// checkpoint has none after it, decided under the append lock (two
    /// writers opening at once append one). Best effort: a failure leaves
    /// the journal as it was, which `apb doctor --run` reports.
    fn repair_guard(&mut self) {
        let build = |events: &[Event]| {
            missing_guard(events).map(|open| EventPayload::DeferredRetryGuard { open })
        };
        if let Err(e) = self.append_inner(Build::Decided(Box::new(build)), true) {
            eprintln!(
                "apb: warning: {}: a deferred retry has no guard after the last checkpoint, and it could not be added: {e}",
                self.path.display()
            );
        }
    }

    /// How far this handle's latest append got into the file: after a
    /// failed append it tells a line known not to be there from one that
    /// may be torn or that is whole with only its sync failed.
    pub(crate) fn last_append(&self) -> AppendMark {
        self.last_append
    }

    /// The seq the next appended event gets.
    pub(crate) fn peek_next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Re-reads the last on-disk seq and advances `next_seq` past it when a
    /// concurrent append (child-to-parent wake mirror) raced ahead of this
    /// handle. Call after nested child work returns and before any further
    /// appends on a parent log that was open for the whole child drive.
    pub fn resync_seq(&mut self) -> Result<(), EngineError> {
        if let Some(last) = last_seq_on_disk(&self.path)? {
            let next = last.saturating_add(1);
            if next > self.next_seq {
                self.next_seq = next;
            }
        }
        Ok(())
    }

    /// Appends one event. Safe across processes and handles: the seq is
    /// settled and the line written under an advisory lock on the log file
    /// ([`JournalLock`]), and the JSON and its newline go out in one write
    /// from one buffer, so two writers never interleave into one torn line
    /// or share a seq. The lock is held only for that write (never across a
    /// model call or an agent run), so the drive is never blocked for long.
    pub fn append(&mut self, payload: EventPayload) -> Result<Event, EngineError> {
        match self.append_inner(Build::Plain(Box::new(payload)), false)? {
            Some(event) => Ok(event),
            None => unreachable!("an unconditional append always writes"),
        }
    }

    /// [`Self::append`] when `admit` holds for the journal as it stands
    /// under the append lock (read fresh, a torn tail forgiven), else
    /// nothing is written and `None` comes back. A writer outside the drive
    /// uses it to check that the run is still live at the very moment it
    /// appends.
    pub(crate) fn append_checked(
        &mut self,
        payload: EventPayload,
        admit: impl FnOnce(&[Event]) -> bool,
    ) -> Result<Option<Event>, EngineError> {
        let build = move |events: &[Event]| admit(events).then_some(payload);
        self.append_inner(Build::Decided(Box::new(build)), false)
    }

    /// Appends what `build` makes of the journal as it stands under the
    /// append lock (nothing when it returns `None`), and syncs the line to
    /// disk before the lock is released. The lock is required here: a
    /// journal that cannot be locked fails the append before `build` runs.
    /// Synced because a send intent must survive a crash
    /// of the machine, not only of the process, before its request leaves,
    /// and what it records (its nonce, the intent it replays) depends on the
    /// journal at that very moment.
    pub(crate) fn append_decided_synced(
        &mut self,
        build: impl FnOnce(&[Event]) -> Option<EventPayload>,
    ) -> Result<Option<Event>, EngineError> {
        self.append_inner(Build::Decided(Box::new(build)), true)
    }

    /// Appends `first` and the event `second` makes of its seq in one
    /// write under one lock, so no reader ever sees `first` without
    /// `second`: a review request and its `review_detail`
    /// (people-in-the-loop D2). A crash inside the write is a torn append
    /// like any other: cut at the end of the first line, the request reads
    /// alone and the drive's repair journals its detail; cut inside the
    /// second line, the torn last line fails every strict read, exactly as
    /// a torn single append does. Returns the first event. `first` is
    /// never a checkpoint: a guard would have to follow it.
    ///
    /// `name` gets `first` and its seq before the write, as
    /// [`Self::append_named`] does.
    pub(crate) fn append_pair(
        &mut self,
        first: EventPayload,
        name: impl FnOnce(&mut EventPayload, u64),
        second: impl FnOnce(u64) -> EventPayload,
    ) -> Result<Event, EngineError> {
        debug_assert!(!first.is_checkpoint(), "a paired event is no checkpoint");
        match self.append_lines(
            Build::Plain(Box::new(first)),
            false,
            vec![Box::new(second)],
            Some(Box::new(name)),
            None,
            None,
        )? {
            Some(event) => Ok(event),
            None => unreachable!("an unconditional append always writes"),
        }
    }

    /// Appends every event `build` makes of the journal as it stands under
    /// the append lock, in one write (nothing when it returns none), and
    /// syncs them before the lock is released. The general form of
    /// [`Self::append_pair`] for a decided group: the list skip's sets of
    /// every node of a run (incremental lists D2), so a crash leaves all or
    /// none, up to a torn last line. The lock is required, as for
    /// [`Self::append_decided_synced`]: a journal that cannot be locked
    /// fails the append before `build` runs, so two racing writers never
    /// both decide: it is waited for at most `lock_wait`, then the append
    /// fails with a [`JOURNAL_LOCKED`] conflict. Returns how many events it
    /// wrote. None of them is a
    /// checkpoint.
    pub(crate) fn append_group_decided(
        &mut self,
        lock_wait: std::time::Duration,
        build: impl FnOnce(&[Event]) -> Vec<EventPayload>,
    ) -> Result<usize, EngineError> {
        let mut count = 0;
        let written = self.append_lines(
            Build::DecidedGroup(Box::new(build)),
            true,
            Vec::new(),
            None,
            Some(&mut count),
            Some(lock_wait),
        )?;
        Ok(if written.is_some() { count } else { 0 })
    }

    /// [`Self::append`] of an event that names its own seq: `name` gets
    /// the payload and the seq the line is written at, settled under the
    /// append lock, before the line goes out. A review request whose
    /// decision must name it writes the request into its own instruction
    /// so.
    pub(crate) fn append_named(
        &mut self,
        payload: EventPayload,
        name: impl FnOnce(&mut EventPayload, u64),
    ) -> Result<Event, EngineError> {
        match self.append_lines(
            Build::Plain(Box::new(payload)),
            false,
            Vec::new(),
            Some(Box::new(name)),
            None,
            None,
        )? {
            Some(event) => Ok(event),
            None => unreachable!("an unconditional append always writes"),
        }
    }

    fn append_inner(
        &mut self,
        build: Build<'_>,
        durable: bool,
    ) -> Result<Option<Event>, EngineError> {
        self.append_lines(build, durable, Vec::new(), None, None, None)
    }

    #[allow(clippy::type_complexity)]
    fn append_lines(
        &mut self,
        build: Build<'_>,
        durable: bool,
        follow: Vec<Box<dyn FnOnce(u64) -> EventPayload + '_>>,
        name: Option<Box<dyn FnOnce(&mut EventPayload, u64) + '_>>,
        written: Option<&mut usize>,
        lock_wait: Option<std::time::Duration>,
    ) -> Result<Option<Event>, EngineError> {
        apb_core::process_mode::guard()?;
        self.last_append = AppendMark::NotWritten;
        let file = self.file.try_clone()?;
        // A durable decision (a send intent) must not race another writer:
        // without the lock it is refused, and nothing is sent.
        let lock = match (durable, lock_wait) {
            (_, Some(wait)) => JournalLock::required_within(&file, wait)?,
            (true, None) => JournalLock::required(&file)?,
            (false, None) => JournalLock::on(&file),
        };
        // Only a decided append re-reads the journal; the drive's own
        // appends stay O(1).
        let read = |log: &Self| -> Result<Vec<Event>, EngineError> {
            match log.run_dir() {
                Some(dir) => read_all_lossy_tail(&dir),
                None => Ok(Vec::new()),
            }
        };
        let (payload, grouped) = match build {
            Build::Plain(payload) => (*payload, Vec::new()),
            Build::Decided(decide) => match decide(&read(self)?) {
                Some(payload) => (payload, Vec::new()),
                None => return Ok(None),
            },
            Build::DecidedGroup(decide) => {
                let mut group = decide(&read(self)?).into_iter();
                match group.next() {
                    Some(first) => (first, group.collect()),
                    None => return Ok(None),
                }
            }
        };
        // Another handle appended since this one last wrote: settle the seq
        // from the file, which is whole under the lock.
        if self
            .file
            .metadata()
            .is_ok_and(|m| m.len() != self.known_len)
        {
            self.resync_seq()?;
        }
        // Fold what other writers appended since this handle last looked,
        // so the guard below names every deferral open in the file. That
        // holds only while the lock does: on a file system without `flock`
        // another writer can append between this fold and the write below,
        // and `apb doctor --run` reports a checkpoint left unguarded so.
        self.catch_up_deferrals()?;
        debug_assert!(
            !(matches!(payload, EventPayload::RunFinished { .. }) && self.deferrals.any_open()),
            "a run never finishes with a deferred retry open"
        );
        let ts = apb_core::clock::now_ms();
        let mut payload = payload;
        if let Some(name) = name {
            name(&mut payload, self.next_seq);
        }
        let event = Event {
            seq: self.next_seq,
            ts,
            payload,
        };
        let first_seq = self.next_seq;
        let mut lines = vec![event];
        // A decided group's other events, then a paired event, follow the
        // first in the same write.
        for payload in grouped {
            debug_assert!(!payload.is_checkpoint(), "a grouped event is no checkpoint");
            lines.push(Event {
                seq: first_seq + lines.len() as u64,
                ts,
                payload,
            });
        }
        for follow in follow {
            lines.push(Event {
                seq: first_seq + lines.len() as u64,
                ts,
                payload: follow(first_seq),
            });
        }
        let group_len = lines.len();
        // While a deferral stays open, a checkpoint is never the journal's
        // last event: its guard follows in the same write, so an apb that
        // cannot honour the deferral refuses to continue the run.
        if lines[0].payload.is_guarded_checkpoint()
            && let Some(open) = self
                .deferrals
                .open_after(lines[0].payload.deferral_change())
        {
            lines.push(Event {
                seq: self.next_seq + lines.len() as u64,
                ts,
                payload: EventPayload::DeferredRetryGuard { open },
            });
        }
        // While the definition is guarded, a checkpoint is never the
        // journal's last event either: the run guard follows it (after any
        // deferral guard) in the same write. A failed finish of a node that
        // may hold an edge adds `failure_held` to it, guarded before or not.
        if lines[0].payload.is_checkpoint()
            && let Some(requires) = self
                .run_guard
                .requires_after_checkpoint(self.failure_held_by(&lines[0].payload))
        {
            lines.push(Event {
                seq: self.next_seq + lines.len() as u64,
                ts,
                payload: EventPayload::RunGuard { requires },
            });
        }
        let mut buf = Vec::new();
        for line in &lines {
            serde_json::to_writer(&mut buf, line).map_err(|e| EngineError::Yaml(e.to_string()))?;
            buf.push(b'\n');
        }
        self.last_append = AppendMark::Torn;
        self.write_buffer(&buf)?;
        self.file.flush()?;
        // The lines are in the file: keep this handle in step with them
        // even when the sync below fails.
        self.last_append = AppendMark::Whole;
        self.next_seq += lines.len() as u64;
        self.known_len = self.file.metadata().map_or(0, |m| m.len());
        for line in &lines {
            self.deferrals.apply(line.payload.deferral_change());
            self.run_guard.apply(line.payload.run_guard_requires());
        }
        self.deferrals.set_folded_to(self.known_len);
        if let Some(written) = written {
            *written = group_len;
        }
        let event = lines.swap_remove(0);
        if syncs_before_release(durable, &event.payload) {
            self.file.sync_data()?;
        }
        drop(lock);
        // Routine health (D2): every terminal event is observed from this
        // one place, once its line is in the file and the journal lock is
        // released, whoever wrote it.
        if matches!(
            event.payload,
            EventPayload::RunFinished { .. } | EventPayload::RunAborted { .. }
        ) && let Some(dir) = self.run_dir()
        {
            crate::terminal_hook::observe(&dir);
        }
        Ok(Some(event))
    }
}

/// Whether an append syncs the journal before it releases the lock: a
/// durable decision, and every terminal event, which the health observer
/// acts on (a hold, a recorded notice) once the lock is released, so the
/// event it acted on never outlives a power failure less than its effects.
fn syncs_before_release(durable: bool, payload: &EventPayload) -> bool {
    durable
        || matches!(
            payload,
            EventPayload::RunFinished { .. } | EventPayload::RunAborted { .. }
        )
}

impl EventLog {
    /// Sets the nodes that may hold an edge for a failure, from the
    /// definition the drive executes (`parallel::may_hold_nodes`): at the
    /// top of a drive and when a patch replaces the definition.
    pub(crate) fn set_failure_hold(&mut self, nodes: std::collections::BTreeSet<String>) {
        self.failure_hold = nodes;
    }

    /// `failure_held` when `payload` is a failed or timed-out finish of a
    /// node that may hold an edge.
    fn failure_held_by(
        &self,
        payload: &EventPayload,
    ) -> Option<apb_core::validate::GuardedFeature> {
        match payload {
            EventPayload::NodeFinished { node, status, .. }
                if matches!(status.as_str(), "failed" | "timed_out")
                    && self.failure_hold.contains(node) =>
            {
                Some(apb_core::validate::GuardedFeature::FailureHeld)
            }
            _ => None,
        }
    }

    /// Test seam: the next append leaves `short` bytes at the end of its
    /// buffer unwritten and fails, as a writer that dies mid-write would.
    #[cfg(test)]
    pub(crate) fn fault_next_write(&mut self, short: usize) {
        self.fault_write_short = Some(short);
    }

    /// The nodes whose deferred retry is open, as of this handle's last
    /// append (or its open).
    #[cfg(test)]
    pub(crate) fn open_deferrals(&self) -> &std::collections::BTreeSet<String> {
        self.deferrals.open()
    }

    /// Folds the lines other writers appended since the open deferrals were
    /// last folded. Called under the journal's append lock, where every
    /// line is whole. A line this binary cannot decode (a newer event type)
    /// changes nothing.
    fn catch_up_deferrals(&mut self) -> Result<(), EngineError> {
        use std::io::{Read, Seek, SeekFrom};
        let len = self.file.metadata()?.len();
        if len == self.deferrals.folded_to() {
            return Ok(());
        }
        if len < self.deferrals.folded_to() {
            self.deferrals.reset();
            self.run_guard = RunGuardTracker::default();
        }
        let from = self.deferrals.folded_to();
        let mut reader = File::open(&self.path)?;
        reader.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        reader.take(len - from).read_to_end(&mut bytes)?;
        let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        for line in bytes[..whole].split(|b| *b == b'\n') {
            if let Ok(event) = serde_json::from_slice::<Event>(line) {
                self.deferrals.apply(event.payload.deferral_change());
                self.run_guard.apply(event.payload.run_guard_requires());
            }
        }
        self.deferrals.set_folded_to(from + whole as u64);
        Ok(())
    }

    /// Writes one append's buffer with one `write_all`.
    fn write_buffer(&mut self, buf: &[u8]) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(short) = self.fault_write_short.take() {
            self.file
                .write_all(&buf[..buf.len().saturating_sub(short)])?;
            return Err(std::io::Error::other("injected fault mid-write"));
        }
        self.file.write_all(buf)
    }
}

/// The events of a journal as the deferral guard reads them.
fn guard_steps(events: &[Event]) -> impl Iterator<Item = deferral_guard::Step<'_>> {
    events.iter().map(|e| deferral_guard::Step {
        seq: e.seq,
        checkpoint: e.payload.is_checkpoint(),
        // Every record of the deferral family is one an apb that knows no
        // deferrals refuses to continue past, so each guards like the guard.
        guard: matches!(
            e.payload,
            EventPayload::DeferredRetryGuard { .. }
                | EventPayload::RetryDeferred { .. }
                | EventPayload::DriveReleased { .. }
                | EventPayload::RetryExpedited { .. }
        ),
        change: e.payload.deferral_change(),
    })
}

/// Whether the last checkpoint of `events` has a deferral open and no guard
/// after it, with the deferrals open at the end.
fn missing_guard(events: &[Event]) -> Option<Vec<String>> {
    let (open, unguarded) = deferral_guard::unguarded(guard_steps(events));
    unguarded.map(|_| open.into_iter().collect())
}

/// The nodes whose deferred retry is open after `events`, in journal order.
pub fn fold_open_deferrals(events: &[Event]) -> std::collections::BTreeSet<String> {
    let mut open = std::collections::BTreeSet::new();
    for e in events {
        deferral_guard::apply(&mut open, e.payload.deferral_change());
    }
    open
}

/// What an append writes: a fixed payload, or the one a decision over the
/// journal under the lock makes (none at all when it declines).
enum Build<'a> {
    // Boxed: a payload is far larger than the boxed decision.
    Plain(Box<EventPayload>),
    #[allow(clippy::type_complexity)]
    Decided(Box<dyn FnOnce(&[Event]) -> Option<EventPayload> + 'a>),
    /// A decision that makes several events, written together.
    #[allow(clippy::type_complexity)]
    DecidedGroup(Box<dyn FnOnce(&[Event]) -> Vec<EventPayload> + 'a>),
}

/// An advisory exclusive lock on a run's `events.jsonl` (`flock` on unix),
/// released on drop. Every append holds it from the seq check to the end
/// of its write; a decision's budget reservation holds it while it reads
/// the journal's decisions (see `decision::budget`). Separate handles of
/// one process exclude each other too. A file system without locks makes
/// it a no-op: the single-buffer write still keeps lines whole.
pub(crate) struct JournalLock<'a> {
    file: Option<&'a File>,
}

impl<'a> JournalLock<'a> {
    pub(crate) fn on(file: &'a File) -> Self {
        JournalLock {
            file: file.lock().ok().map(|()| file),
        }
    }

    /// [`Self::on`] for a writer whose decision depends on no other writer
    /// appending meanwhile: a lock that cannot be taken is an error, never
    /// a silent no-op.
    pub(crate) fn required(file: &'a File) -> Result<Self, EngineError> {
        file.lock().map_err(|e| {
            EngineError::Io(std::io::Error::new(
                e.kind(),
                format!("the run journal could not be locked: {e}"),
            ))
        })?;
        Ok(JournalLock { file: Some(file) })
    }
}

impl<'a> JournalLock<'a> {
    /// [`Self::required`] waited for at most `wait`: a lock another writer
    /// holds longer, or one the file system cannot take, fails as a
    /// [`JOURNAL_LOCKED`] conflict, told apart from every other I/O error.
    pub(crate) fn required_within(
        file: &'a File,
        wait: std::time::Duration,
    ) -> Result<Self, EngineError> {
        let deadline = std::time::Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(JournalLock { file: Some(file) }),
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(EngineError::Conflict(format!(
                        "{JOURNAL_LOCKED}: another writer held the run journal's lock for longer than {} ms",
                        wait.as_millis()
                    )));
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(EngineError::Conflict(format!(
                        "{JOURNAL_LOCKED}: the run journal could not be locked: {e}"
                    )));
                }
            }
        }
    }
}

/// The marker of a conflict a journal lock that could not be taken raises
/// ([`JournalLock::required_within`]).
pub(crate) const JOURNAL_LOCKED: &str = "journal_locked";

impl Drop for JournalLock<'_> {
    fn drop(&mut self) {
        if let Some(f) = self.file {
            let _ = f.unlock();
        }
    }
}

/// Runs `f` under the append lock of the journal in `run_dir`.
pub(crate) fn with_journal_lock<T>(
    run_dir: &Path,
    f: impl FnOnce() -> T,
) -> Result<T, EngineError> {
    let file = apb_core::fsutil::open_append_private(&run_dir.join("events.jsonl"))?;
    let _lock = JournalLock::on(&file);
    Ok(f())
}

/// The lines of a journal read as ONE snapshot of its bytes. A reader
/// outside the append lock races the writers: reading line by line from
/// the open file, a line still being written comes back as a short "last"
/// line at a momentary end-of-file, and its rest then arrives as one more
/// line, so a torn tail looked like corruption in the middle. Splitting a
/// single read keeps every torn byte at the end of the snapshot, where it
/// is forgiven. A line that is not UTF-8 (a write torn inside a multi-byte
/// character) is a parse error like any other torn line.
fn journal_lines(bytes: &[u8]) -> impl Iterator<Item = Result<&str, EngineError>> {
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    body.split(|b| *b == b'\n').map(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        std::str::from_utf8(line).map_err(|e| EngineError::Yaml(e.to_string()))
    })
}

/// Last seq recorded in an events.jsonl file, if any.
fn last_seq_on_disk(path: &Path) -> Result<Option<u64>, EngineError> {
    if !path.is_file() {
        return Ok(None);
    }
    let mut last: Option<u64> = None;
    // A line torn by a writer that died mid-write is forgiven at the tail
    // only, as in [`read_all_lossy_tail`].
    let mut torn: Option<EngineError> = None;
    let bytes = std::fs::read(path)?;
    for line in journal_lines(&bytes) {
        if let Some(e) = torn.take() {
            return Err(e);
        }
        let line = match line {
            Ok(line) => line,
            Err(e) => {
                torn = Some(e);
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        // Only the seq is needed, so an event of a type this binary does not
        // know still counts: its seq is taken all the same.
        match serde_json::from_str::<EventHeader>(line) {
            Ok(ev) => last = Some(ev.seq),
            Err(e) => torn = Some(EngineError::Yaml(e.to_string())),
        }
    }
    Ok(last)
}

/// Mirrors a child-run wake into the parent run's event log so the parent's
/// `supervisor_wait_event` observes it (issue #45 finding 8). No-op when this
/// run has no `parent_run`. Best-effort: a missing or unreadable parent is
/// ignored so a forensics orphan cannot abort the child drive.
///
/// The mirrored event keeps the child's trigger, names the parent's playbook
/// node that started this child (falling back to `child_node`), and encodes
/// `child_run=<id> child_node=<node>: <detail>` in the detail so the
/// controlling agent can identify the nested run and node.
pub fn propagate_wake_to_parent(
    child_run_dir: &Path,
    trigger: WakeTrigger,
    child_node: &str,
    detail: &str,
    triage: Option<&WakeTriage>,
) -> Result<(), EngineError> {
    let cfg = match crate::run_config::read_run_config(child_run_dir) {
        Ok(c) => c,
        Err(_) => return Ok(()),
    };
    let Some(parent_id) = cfg.parent_run.as_deref() else {
        return Ok(());
    };
    if !apb_core::registry::is_safe_segment(parent_id) {
        return Ok(());
    }
    let Some(runs_dir) = child_run_dir.parent() else {
        return Ok(());
    };
    let parent_dir = runs_dir.join(parent_id);
    if !parent_dir.is_dir() {
        return Ok(());
    }
    let child_run_id = child_run_dir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if child_run_id.is_empty() {
        return Ok(());
    }
    let parent_events = match read_all(&parent_dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    let parent_node = parent_events
        .iter()
        .rev()
        .find_map(|e| match &e.payload {
            EventPayload::ChildRunStarted { node_id, run_id } if run_id == &child_run_id => {
                Some(node_id.clone())
            }
            _ => None,
        })
        .unwrap_or_else(|| child_node.to_string());
    let mirrored_detail = format!("child_run={child_run_id} child_node={child_node}: {detail}");
    // Fresh handle: the parent drive holds its own EventLog open, so we rely on
    // the parent calling `resync_seq` after the child returns (see
    // `run_playbook_node`). Append-only + flush keeps both writers coherent.
    let mut parent_log = match EventLog::open(&parent_dir) {
        Ok(l) => l,
        Err(_) => return Ok(()),
    };
    parent_log.append(EventPayload::WakeRaised {
        trigger,
        node: parent_node,
        detail: mirrored_detail,
        triage: triage.cloned(),
    })?;
    Ok(())
}

/// Journals a `WakeRaised` on this run and, when nested, mirrors it to the
/// parent run's supervisor channel (issue #45 finding 8).
pub fn raise_wake(
    run_dir: &Path,
    log: &mut EventLog,
    trigger: WakeTrigger,
    node: &str,
    detail: impl Into<String>,
) -> Result<(), EngineError> {
    raise_wake_with_triage(run_dir, log, trigger, node, detail, None)
}

/// [`raise_wake`] carrying a decision model's `triage` (issue #165 Part 10),
/// mirrored to the parent run with the wake.
pub(crate) fn raise_wake_with_triage(
    run_dir: &Path,
    log: &mut EventLog,
    trigger: WakeTrigger,
    node: &str,
    detail: impl Into<String>,
    triage: Option<WakeTriage>,
) -> Result<(), EngineError> {
    let detail = detail.into();
    log.append(EventPayload::WakeRaised {
        trigger,
        node: node.to_string(),
        detail: detail.clone(),
        triage: triage.clone(),
    })?;
    // Propagation is best-effort for the parent; never fail the child on it.
    let _ = propagate_wake_to_parent(run_dir, trigger, node, &detail, triage.as_ref());
    Ok(())
}

/// How many decisions a gate has already had recorded. The drive consumes the
/// N-th posted decision for a node once N of these exist.
pub(crate) fn review_decided_count(events: &[Event], node: &str) -> usize {
    events
        .iter()
        .filter(|e| matches!(&e.payload, EventPayload::ReviewDecided { node: n, .. } if n == node))
        .count()
}

/// How many open requests of a gate were withdrawn without a decision
/// ([`EventPayload::ReviewWithdrawn`]).
pub(crate) fn review_withdrawn_count(events: &[Event], node: &str) -> usize {
    events
        .iter()
        .filter(
            |e| matches!(&e.payload, EventPayload::ReviewWithdrawn { node: n, .. } if n == node),
        )
        .count()
}

/// The reason prefix of a `review_withdrawn` the drive journals when a form
/// gate's scope changed while its request waited
/// (`scheduler::review_gate`): the decision found was not consumed, and the
/// gate asked again at once on the measured scope. Readers tell it from a
/// directive's withdrawal by this prefix: it skips the channel entry it
/// left unconsumed ([`review_consumed_count`]), and the visit it closes
/// continues in the request that follows it.
pub const SCOPE_CHANGED_REASON: &str = "scope_changed";

/// Whether a `review_withdrawn` reason is a scope re-ask
/// ([`SCOPE_CHANGED_REASON`]).
pub fn is_scope_changed(reason: &str) -> bool {
    reason == SCOPE_CHANGED_REASON || reason.starts_with("scope_changed:")
}

/// How many entries of a gate's review channel the drive has passed under
/// the count-based rule: one per `review_decided`, and one per scope
/// re-ask, whose decision was set aside unconsumed. The drive takes the
/// next entry at this index, and the channel's post check counts the
/// queued ones past it.
pub(crate) fn review_consumed_count(events: &[Event], node: &str) -> usize {
    review_decided_count(events, node)
        + events
            .iter()
            .filter(|e| {
                matches!(&e.payload, EventPayload::ReviewWithdrawn { node: n, reason }
                    if n == node && is_scope_changed(reason))
            })
            .count()
}

/// How many of a gate's review requests are still open: asked, and neither
/// decided nor withdrawn. The one definition of "pending" the drive loop, the
/// progress fold and `post_review`'s node validation all judge against.
pub(crate) fn review_open_count(events: &[Event], node: &str) -> usize {
    review_requested_count(events, node)
        .saturating_sub(review_decided_count(events, node) + review_withdrawn_count(events, node))
}

/// How many times a gate has asked for a decision (see [`review_open_count`]).
pub(crate) fn review_requested_count(events: &[Event], node: &str) -> usize {
    events
        .iter()
        .filter(
            |e| matches!(&e.payload, EventPayload::ReviewRequested { node: n, .. } if n == node),
        )
        .count()
}

/// The `requires` of the latest `run_guard` of `events`, `None` when the
/// run never journaled one.
pub(crate) fn latest_run_guard(events: &[Event]) -> Option<&[String]> {
    events.iter().rev().find_map(|e| match &e.payload {
        EventPayload::RunGuard { requires } => Some(requires.as_slice()),
        _ => None,
    })
}

/// `AttemptFinished.usage` as optional data: a block that does not decode as
/// this binary's [`apb_core::agent_output::AgentUsage`] (a `source` or a
/// required field a newer apb added) is dropped instead of making the known
/// event, and with it the whole journal, unreadable.
fn lenient_usage<'de, D>(d: D) -> Result<Option<apb_core::agent_output::AgentUsage>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(v.and_then(|v| serde_json::from_value(v).ok()))
}

/// At most this many view entries an attempt's isolation record keeps.
pub const ISOLATION_VIEW_CAP: usize = 64;

/// The cloud catalog model an attempt ran on (`attempt_started.cloud`).
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptCloud {
    /// The provider id (`near-ai-cloud`).
    pub provider: String,
    /// The catalog id.
    pub model: String,
    pub privacy_class: apb_core::cloud_models::PrivacyClass,
}

impl AttemptCloud {
    /// The record of an attempt on the catalog row `c`.
    pub fn of(c: &apb_core::cloud_models::CloudSnapshotRef) -> Self {
        AttemptCloud {
            provider: c.provider.clone(),
            model: c.model.id.clone(),
            privacy_class: c.model.privacy_class,
        }
    }
}

/// What one attempt's isolation held (`holds`) and did not (`limits`), by
/// the code ids of `apb_core::isolation::contract`, and the paths it saw
/// beyond the system.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AttemptIsolation {
    /// `full` or `best_effort`.
    pub level: String,
    /// `bwrap`, or `none` when the attempt ran without a sandbox.
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub bwrap_version: Option<String>,
    /// `open` or `none`.
    pub network: String,
    #[serde(default)]
    pub holds: Vec<String>,
    /// Including `credentials.env_passed:<NAME>` for each credential-shaped
    /// variable the allowlist still passes (a name, never a value).
    #[serde(default)]
    pub limits: Vec<String>,
    /// Why no sandbox was used, under `best_effort` (`code (detail)`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub fallbacks: Vec<String>,
    /// The bound paths (`~/...` under the home) and their access, at most
    /// [`ISOLATION_VIEW_CAP`].
    #[serde(default)]
    pub view: Vec<IsolationViewEntry>,
}

/// One path of an attempt's sandbox view.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IsolationViewEntry {
    pub path: String,
    /// `read_only`, `read_write` or `hidden`.
    pub access: String,
}

/// A compact answer in [`EventPayload::DecisionMade`]: `value` is the chosen
/// option (choice) or the expected level (score), `p` its probability (the
/// "yes" probability for a noul), `invalid` the reason an item was refused.
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DecisionAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(type = "unknown"))]
    pub value: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid: Option<String>,
}

/// One observation's outcome of a follow-up read (`follow_up_observed`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(optional_fields))]
pub struct FollowUpResult {
    #[serde(default)]
    pub observation: String,
    /// The rule as `Rule::describe` wrote it.
    #[serde(default)]
    pub rule: String,
    /// `met`, `not_met` or `unknown` (`Verdict::as_str`).
    #[serde(default)]
    pub verdict: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A decision model's recommendation on a park wake
/// ([`EventPayload::WakeRaised`] `triage`, issue #165 Part 10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct WakeTriage {
    /// The recommended action: `retry_same`, `retry_with_note`,
    /// `switch_executor`, `continue_from_next`, `pause_for_human` or
    /// `needs_supervisor`.
    pub action: String,
    #[serde(default)]
    pub p: f64,
    #[serde(default)]
    pub confidence: f64,
    /// The probability that the output repeats a failure already tried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub looping_p: Option<f64>,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    /// The engine posted the retry itself (enforce, Part 14.3).
    #[serde(default, skip_serializing_if = "is_false")]
    pub applied: bool,
}

/// A decision model's recommendation at a review gate
/// ([`EventPayload::ReviewRequested`] `recommendation`, issue #165 Part 11).
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ReviewRecommendation {
    /// One of the gate's options.
    pub option: String,
    #[serde(default)]
    pub p: f64,
    #[serde(default)]
    pub confidence: f64,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub calibrated: bool,
    /// The engine posted this option as the decision itself (enforce,
    /// `auto_decide`, Part 14.4).
    #[serde(default, skip_serializing_if = "is_false")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub applied: bool,
}

/// A code-only verdict recorded next to a decision (the completion check's
/// generic regex baseline): whether it flags, and the pattern that did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DecisionBaseline {
    #[serde(default)]
    pub regex_flag: bool,
    #[serde(default)]
    pub pattern: Option<String>,
}

/// Decodes a structured field of a known event, or its default when the
/// shape is one this binary cannot read (a newer apb's).
fn lenient_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(v).unwrap_or_default())
}

/// [`lenient_default`] for an optional field.
pub(crate) fn lenient_option<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(v.and_then(|v| serde_json::from_value(v).ok()))
}

/// An event whose `type` this binary does not know: a newer apb wrote it.
/// Only its position is kept; the line itself stays on disk untouched.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnknownEvent {
    pub seq: u64,
    pub ts: u128,
    /// The event's `type` tag, as written.
    pub kind: String,
}

/// A journal as read: the events this binary knows, in order, and the ones
/// it skipped because their type is newer than this binary.
#[derive(Debug, Default)]
pub struct JournalRead {
    pub events: Vec<Event>,
    pub unknown: Vec<UnknownEvent>,
}

/// The envelope every event line carries, whatever its type: what is left
/// to go on for a line whose payload this binary cannot decode.
#[derive(Deserialize)]
struct EventHeader {
    seq: u64,
    #[serde(default)]
    ts: u128,
    #[serde(rename = "type")]
    kind: String,
}

/// Whether `kind` names an [`EventPayload`] variant this binary knows. Asked
/// of serde itself, so a variant added later is known without a list to keep
/// in sync: a bare `{"type": kind}` fails with "unknown variant" only when no
/// variant carries that tag (a known one fails on its missing fields, or
/// decodes when all of them are optional).
pub(crate) fn is_known_kind(kind: &str) -> bool {
    match serde_json::from_value::<EventPayload>(serde_json::json!({ "type": kind })) {
        Ok(_) => true,
        Err(e) => !e.to_string().starts_with("unknown variant"),
    }
}

/// Whether `kind` has the shape of an event `type` tag (snake_case, at most
/// 64 characters). Only such a tag is skipped as a newer event type; any
/// other value is corruption, and it is kept out of the messages that name
/// skipped types.
fn is_event_tag(kind: &str) -> bool {
    (1..=64).contains(&kind.len())
        && kind.starts_with(|c: char| c.is_ascii_lowercase())
        && kind
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Reads one journal line into `out`. An event of an unknown type is not an
/// error: it goes to `out.unknown` so the caller can skip and count it. A
/// known type whose fields do not decode, and anything that is not an event
/// at all, stays an error.
fn push_line(line: &str, out: &mut JournalRead) -> Result<(), EngineError> {
    let err = match serde_json::from_str::<Event>(line) {
        // A guard naming a feature a newer apb added is as unknown to this
        // binary as a newer event type.
        Ok(ev) => {
            match ev
                .payload
                .run_guard_requires()
                .and_then(run_guard::newer_feature)
            {
                Some(feature) => out.unknown.push(UnknownEvent {
                    seq: ev.seq,
                    ts: ev.ts,
                    kind: if is_event_tag(feature) {
                        format!("run_guard {feature}")
                    } else {
                        "run_guard".to_string()
                    },
                }),
                None => out.events.push(ev),
            }
            return Ok(());
        }
        Err(e) => EngineError::Yaml(e.to_string()),
    };
    match serde_json::from_str::<EventHeader>(line) {
        Ok(h) if is_event_tag(&h.kind) && !is_known_kind(&h.kind) => {
            out.unknown.push(UnknownEvent {
                seq: h.seq,
                ts: h.ts,
                kind: h.kind,
            });
            Ok(())
        }
        _ => Err(err),
    }
}

impl EventPayload {
    /// A checkpoint: an event after which everything earlier in the journal
    /// is settled (a node's result is recorded, the drive stopped at a
    /// boundary, the run ended). The engine skips an unknown event only when
    /// a checkpoint follows it (see [`read_all`]).
    pub fn is_checkpoint(&self) -> bool {
        matches!(
            self,
            EventPayload::NodeFinished { .. }
                | EventPayload::RunPaused { .. }
                | EventPayload::RunFinished { .. }
                | EventPayload::RunAborted { .. }
                | EventPayload::FollowUpObserved { .. }
        )
    }

    /// What the event does to the run's open deferred retries: a
    /// `retry_deferred` opens its node; the node's next `attempt_started` or
    /// its `node_finished` closes it, and so does a `nodes_revived` naming
    /// it; a `run_aborted` or a `run_finished` closes every one. The one rule of the event
    /// log's guard and of the run state.
    pub(crate) fn deferral_change(&self) -> Change<'_> {
        match self {
            // A record that names no node (a shape read leniently) opens
            // nothing: no event could ever close it.
            EventPayload::RetryDeferred { node, .. } if !node.is_empty() => Change::Open(node),
            EventPayload::AttemptStarted { node, .. } | EventPayload::NodeFinished { node, .. } => {
                Change::Close(node)
            }
            EventPayload::NodesRevived { nodes, .. } => Change::CloseEach(nodes),
            // A run never finishes with one open (the append checks it in
            // a debug build); a journal that does reads none open after it.
            EventPayload::RunAborted { .. } | EventPayload::RunFinished { .. } => Change::CloseAll,
            _ => Change::None,
        }
    }

    /// The `requires` of a `run_guard`; `None` for every other event. The
    /// one input of the event log's run guard state.
    fn run_guard_requires(&self) -> Option<&[String]> {
        match self {
            EventPayload::RunGuard { requires } => Some(requires),
            _ => None,
        }
    }

    /// A checkpoint that carries a [`EventPayload::DeferredRetryGuard`] in
    /// its own write while a deferral stays open. `run_aborted` closes every
    /// deferral, and `run_finished` never occurs with one open.
    fn is_guarded_checkpoint(&self) -> bool {
        matches!(
            self,
            EventPayload::NodeFinished { .. } | EventPayload::RunPaused { .. }
        )
    }

    /// A [`EventPayload::RunResumed`] with no launch record, no definition
    /// digest and no binary version: the shape of a resume in an older
    /// journal.
    pub fn resumed(
        from_node: impl Into<String>,
        by: Option<crate::pause::kind::PauseBy>,
        explicit: bool,
    ) -> Self {
        EventPayload::RunResumed {
            from_node: from_node.into(),
            by,
            explicit,
            launch: None,
            definition: None,
            apb: None,
            deadline: None,
        }
    }

    /// An [`EventPayload::EdgeTraversed`]: the hop `from -> to` over the
    /// edges named by `edges` (rendered addresses, empty for a policy hop).
    pub fn hop(
        from: impl Into<String>,
        to: impl Into<String>,
        via_policy: bool,
        uncounted: bool,
        edges: Vec<String>,
    ) -> Self {
        EventPayload::EdgeTraversed {
            from: from.into(),
            to: to.into(),
            via_policy,
            uncounted,
            edges,
        }
    }
}

/// The whole journal, for the engine: any unparsable line at all is an error,
/// and so is an event of an unknown type that no checkpoint follows.
///
/// Everything that decides on the journal (the drive loop, the folds, resume,
/// every writer that reads before appending) must fail loudly rather than act
/// on a log it could only read in part. An event type a newer apb wrote is
/// the one exception, and only while a checkpoint follows it
/// ([`EventPayload::is_checkpoint`]): whatever it meant was settled by the
/// time the run reached that checkpoint, so the fold of the known events is
/// still correct. The contract for every new event type is exactly that: it
/// must be safe to skip up to the next checkpoint. An unknown event newer
/// than the last checkpoint may be state the engine needs to continue, so
/// this refuses with a message naming the version mismatch instead.
pub fn read_all(run_dir: &Path) -> Result<Vec<Event>, EngineError> {
    let journal = read_journal_with(run_dir, false)?;
    settle_unknown(&journal, UnknownPolicy::Refuse)?;
    Ok(journal.events)
}

/// [`read_all`] for stopping a run (`apb run stop`, `run_cancel`, the abort
/// propagated to children): an unknown event newer than the last checkpoint
/// does not refuse. `warn` prints one warning about it; the stop path passes
/// it on its first read only, so one stop warns once.
///
/// Stopping is the one decision that is safe on a journal this binary reads
/// only in part. It never re-drives the run: all it can write is
/// `run_aborted`, itself a checkpoint, so whatever the unknown event meant is
/// settled by the abort rather than acted on. Refusing here would leave an
/// older binary unable to stop a run a newer one started. The line format
/// stays strict, as in [`read_all`].
pub(crate) fn read_all_for_stop(run_dir: &Path, warn: bool) -> Result<Vec<Event>, EngineError> {
    let journal = read_journal_with(run_dir, false)?;
    let policy = if warn {
        UnknownPolicy::Warn
    } else {
        UnknownPolicy::Allow
    };
    settle_unknown(&journal, policy)?;
    Ok(journal.events)
}

/// What a writer does with an unknown event newer than the last checkpoint.
#[derive(Clone, Copy)]
enum UnknownPolicy {
    /// Refuse (drive, resume, every other writer).
    Refuse,
    /// Warn and go on (the stop path, see [`read_all_for_stop`]).
    Warn,
    /// Go on silently (the stop path after its first read has warned).
    Allow,
}

fn settle_unknown(journal: &JournalRead, policy: UnknownPolicy) -> Result<(), EngineError> {
    match (check_unknown_settled(journal), policy) {
        (Err(EngineError::Conflict(msg)), UnknownPolicy::Warn) => {
            eprintln!(
                "apb: warning: {msg}; stopping the run anyway, which only appends `run_aborted`"
            );
            Ok(())
        }
        (Err(EngineError::Conflict(_)), UnknownPolicy::Allow) => Ok(()),
        (res, _) => res,
    }
}

/// Refuses a journal holding an unknown event that no checkpoint follows
/// (see [`read_all`]).
fn check_unknown_settled(journal: &JournalRead) -> Result<(), EngineError> {
    let checkpoint = journal
        .events
        .iter()
        .rev()
        .find(|e| e.payload.is_checkpoint())
        .map(|e| e.seq);
    let unsettled: Vec<&UnknownEvent> = journal
        .unknown
        .iter()
        .filter(|u| checkpoint.is_none_or(|c| u.seq > c))
        .collect();
    if unsettled.is_empty() {
        return Ok(());
    }
    let mut kinds: Vec<&str> = unsettled.iter().map(|u| u.kind.as_str()).collect();
    kinds.sort_unstable();
    kinds.dedup();
    let after = match checkpoint {
        Some(seq) => format!("after its last checkpoint (seq {seq})"),
        None => "before any checkpoint".to_string(),
    };
    Err(EngineError::Conflict(format!(
        "the run journal has {} event(s) of a type this apb {} does not know ({}) {after}; \
         they were written by a newer apb, and continuing without them could act on \
         state this binary cannot see: upgrade apb and retry",
        unsettled.len(),
        env!("CARGO_PKG_VERSION"),
        kinds.join(", "),
    )))
}

/// The journal for a reader that may be racing the writer: identical to
/// [`read_all`] except that a single unparsable LAST line is dropped instead
/// of failing the read (issue #103.3), and that unknown event types are
/// skipped wherever they are.
///
/// `EventLog::append` writes one line at a time and a reader can open the file
/// between the bytes of a line and its newline, so a torn tail is a normal
/// transient state of a live run, not corruption. Before this, the HTTP run
/// detail answered 500 for the whole request whenever it landed in that
/// window, which is exactly the "every poll during execution failed" shape the
/// field report describes.
///
/// Only the tail is forgiven. An unparsable line with any further line after
/// it - a blank line included, since a torn append leaves no line behind it at
/// all - is real corruption, and skipping it would hand the caller a journal
/// with a silent hole. Reserved for read-only reporting surfaces; engine
/// consumers stay on [`read_all`]. A surface that shows how many events it
/// skipped reads [`read_journal`] instead.
pub fn read_all_lossy_tail(run_dir: &Path) -> Result<Vec<Event>, EngineError> {
    Ok(read_journal(run_dir)?.events)
}

/// The journal as a read-only surface sees it (see [`read_all_lossy_tail`]),
/// with the events of unknown types it skipped.
pub fn read_journal(run_dir: &Path) -> Result<JournalRead, EngineError> {
    read_journal_with(run_dir, true)
}

/// A journal snapshot's bytes as [`read_journal`] reads them: a single
/// unparsable last line is dropped, an unparsable line with more after it
/// is an error.
pub(crate) fn parse_lossy_tail(bytes: &[u8]) -> Result<JournalRead, EngineError> {
    parse_journal(bytes, true).map_err(Unreadable::into_error)
}

/// The journal read whole: every line parses (a torn tail is an error once
/// the append lock shows no writer is mid-line), and the events of unknown
/// types are skipped and listed, not refused.
pub(crate) fn read_journal_whole(run_dir: &Path) -> Result<JournalRead, EngineError> {
    read_journal_with(run_dir, false)
}

fn read_journal_with(run_dir: &Path, tolerate_torn_tail: bool) -> Result<JournalRead, EngineError> {
    read_journal_snapshot(run_dir, tolerate_torn_tail).map(|(journal, _)| journal)
}

/// [`read_journal_with`], with the length in bytes of the whole lines the
/// snapshot held (up to and including its last newline): a torn tail is
/// not counted, so a reader that continues from there starts on a line
/// boundary.
fn read_journal_snapshot(
    run_dir: &Path,
    tolerate_torn_tail: bool,
) -> Result<(JournalRead, u64), EngineError> {
    let path = run_dir.join("events.jsonl");
    if !path.is_file() {
        return Ok((JournalRead::default(), 0));
    }
    let whole = |bytes: &[u8]| {
        bytes
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i as u64 + 1)
    };
    let bytes = std::fs::read(&path)?;
    match parse_journal(&bytes, tolerate_torn_tail) {
        // A strict reader outside the append lock can catch another writer
        // mid-line (a batch member's attempt journaling while the drive
        // routes a sibling). Read again once that write is done: under the
        // lock no line is half written, so a tail still torn then is a
        // writer that died mid-line, and stays an error.
        Err(Unreadable::Tail(_)) => {
            let bytes = with_journal_lock(run_dir, || std::fs::read(&path))??;
            parse_journal(&bytes, false)
                .map(|j| (j, whole(&bytes)))
                .map_err(Unreadable::into_error)
        }
        other => other
            .map(|j| (j, whole(&bytes)))
            .map_err(Unreadable::into_error),
    }
}

/// Why a journal's bytes did not parse: a bad final line (possibly a write
/// still in progress) or a bad line with more after it.
enum Unreadable {
    Tail(EngineError),
    Middle(EngineError),
}

impl Unreadable {
    fn into_error(self) -> EngineError {
        match self {
            Unreadable::Tail(e) | Unreadable::Middle(e) => e,
        }
    }
}

/// Parses a journal snapshot. An unparsable line is only forgiven once
/// nothing follows it, so the verdict is deferred: the next line proves it
/// was not the tail. Strict, a bad tail is [`Unreadable::Tail`].
fn parse_journal(bytes: &[u8], tolerate_torn_tail: bool) -> Result<JournalRead, Unreadable> {
    let mut out = JournalRead::default();
    let mut torn: Option<EngineError> = None;
    for line in journal_lines(bytes) {
        // Any further line at all proves the stored candidate was not the
        // tail, a blank one included: only end-of-file makes a torn line
        // forgivable, so this must run before the blank-line skip.
        if let Some(e) = torn.take() {
            return Err(Unreadable::Middle(e));
        }
        let parsed = line.and_then(|line| {
            if line.trim().is_empty() {
                Ok(())
            } else {
                push_line(line, &mut out)
            }
        });
        if let Err(err) = parsed {
            torn = Some(err);
        }
    }
    match torn {
        Some(e) if !tolerate_torn_tail => Err(Unreadable::Tail(e)),
        _ => Ok(out),
    }
}

// --- routine operations: the run deadline's journal shape ---

/// Where the deadline in force came from.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeadlineSource {
    /// The playbook's `deadline:`.
    Playbook,
    /// A run argument at start (`--deadline`, `deadline`).
    Run,
    /// A person's grant at a resume.
    Resume,
}

/// A run's deadline: the total on the deadline clock.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDeadline {
    /// The total on the deadline clock, milliseconds.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub total_ms: u64,
    pub source: DeadlineSource,
}

#[cfg(test)]
mod tests {
    /// An old `run_provenance` without `concurrency` decodes `None`.
    #[test]
    fn run_provenance_without_concurrency_decodes_none() {
        let old = r#"{"type":"run_provenance","origin":"project","digest":"sha256:abc"}"#;
        let back: EventPayload = serde_json::from_str(old).unwrap();
        match back {
            EventPayload::RunProvenance { concurrency, .. } => assert!(concurrency.is_none()),
            other => panic!("not a run_provenance: {other:?}"),
        }
    }

    /// A terminal event is synced before the lock is released and the
    /// health observer acts on it; an ordinary event is not.
    #[test]
    fn a_terminal_event_is_synced_before_it_is_observed() {
        assert!(syncs_before_release(
            false,
            &EventPayload::RunFinished {
                outcome: "failed".into()
            }
        ));
        assert!(syncs_before_release(
            false,
            &EventPayload::RunAborted {
                reason: "x".into(),
                by: None
            }
        ));
        assert!(!syncs_before_release(
            false,
            &EventPayload::RunStarted {
                playbook: "p".into(),
                version: "1.0.0".into(),
                definition: None,
                external_data: false,
            }
        ));
        assert!(syncs_before_release(
            true,
            &EventPayload::RunStarted {
                playbook: "p".into(),
                version: "1.0.0".into(),
                definition: None,
                external_data: false,
            }
        ));
    }

    /// A `concurrency` field of another shape reads as `None`, never
    /// fails the journal (the lenient read).
    #[test]
    fn run_provenance_with_another_concurrency_shape_decodes_none() {
        let odd =
            r#"{"type":"run_provenance","origin":"project","digest":"sha256:abc","concurrency":7}"#;
        let back: EventPayload = serde_json::from_str(odd).unwrap();
        match back {
            EventPayload::RunProvenance { concurrency, .. } => assert!(concurrency.is_none()),
            other => panic!("not a run_provenance: {other:?}"),
        }
    }

    /// The window event round-trips its `previous_success`.
    #[test]
    fn previous_success_set_round_trips() {
        let payload = EventPayload::PreviousSuccessSet {
            previous_success: Some(PreviousSuccess {
                run_id: Some("p-1".into()),
                ..Default::default()
            }),
        };
        let line = serde_json::to_string(&payload).unwrap();
        let back: EventPayload = serde_json::from_str(&line).unwrap();
        match back {
            EventPayload::PreviousSuccessSet { previous_success } => {
                assert_eq!(
                    previous_success.and_then(|p| p.run_id),
                    Some("p-1".to_string())
                );
            }
            other => panic!("not a previous_success_set: {other:?}"),
        }
        assert!(line.contains("previous_success_set"));
    }

    /// The window event is not a checkpoint: an older binary may skip it.
    #[test]
    fn previous_success_set_is_not_a_checkpoint() {
        let payload = EventPayload::PreviousSuccessSet {
            previous_success: None,
        };
        assert!(!payload.is_checkpoint());
    }

    /// A `previous_success_set` line whose type a build before this
    /// change wrote reads as unknown here, and is settled by the following
    /// `node_finished` (an older journal contract, design D1 test 25).
    #[test]
    fn previous_success_set_then_node_finished_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let lines = [
            r#"{"seq":1,"ts":1,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
            r#"{"seq":2,"ts":1,"type":"unknown_window_event_of_a_newer_apb"}"#,
            r#"{"seq":3,"ts":1,"type":"node_finished","node":"n","status":"succeeded","attempt":1,"output":""}"#,
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        // The tolerant reader skips the unknown line and counts it.
        let tolerant = read_journal(dir.path()).unwrap();
        assert_eq!(
            tolerant.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            [1, 3]
        );
        // The strict read settles it on the checkpoint.
        let strict = read_all(dir.path()).unwrap();
        assert_eq!(strict.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 3]);
    }

    /// An old `connector_call` line without `pages` reads as `None`, and a
    /// call without paging serializes no `pages` key (D2, additive field).
    #[test]
    fn connector_call_pages_is_additive() {
        let old = r#"{"type":"connector_call","node_id":"n","connector":"c","function":"f","account":"a","url":"http://x","outcome":"ok","duration_ms":3}"#;
        let back: EventPayload = serde_json::from_str(old).unwrap();
        match back {
            EventPayload::ConnectorCall { pages, .. } => assert!(pages.is_none()),
            other => panic!("unexpected payload: {other:?}"),
        }

        let p = EventPayload::ConnectorCall {
            item: None,
            node_id: "n".into(),
            connector: "c".into(),
            function: "f".into(),
            account: "a".into(),
            url: "http://x".into(),
            outcome: "ok".into(),
            http_status: Some(200),
            duration_ms: 3,
            smtp_subject: None,
            smtp_recipients: None,
            response_complete: Some(true),
            pages: None,
            attempt: None,
            attempt_seq: None,
            intent: None,
            origin: None,
            tool_digest: None,
        };
        let s = serde_json::to_string(&p).unwrap();
        assert!(!s.contains("pages"), "{s}");

        let mk = |pages: Option<u32>| EventPayload::ConnectorCall {
            item: None,
            node_id: "n".into(),
            connector: "c".into(),
            function: "f".into(),
            account: "a".into(),
            url: "http://x".into(),
            outcome: "ok".into(),
            http_status: Some(200),
            duration_ms: 3,
            smtp_subject: None,
            smtp_recipients: None,
            response_complete: Some(true),
            pages,
            attempt: None,
            attempt_seq: None,
            intent: None,
            origin: None,
            tool_digest: None,
        };
        let s = serde_json::to_string(&mk(None)).unwrap();
        assert!(!s.contains("pages"), "{s}");
        let s = serde_json::to_string(&mk(Some(3))).unwrap();
        assert!(s.contains("\"pages\":3"), "{s}");
    }

    /// A `follow_up_observed` line round-trips    /// A `follow_up_observed` line round-trips every field, and the event
    /// is a checkpoint.
    #[test]
    fn follow_up_observed_round_trips_and_is_a_checkpoint() {
        let line = r#"{"type":"follow_up_observed","check":"deal_won","status":"observed","observations":{"stage":{"state":"value","value":{"type":"text","value":"won"}}},"results":[{"observation":"stage","rule":"equals won","verdict":"met","detail":"won"}],"verdict":"met","finished_seq":41,"due_at_ms":1700003600000,"observed_at_ms":1700003601000,"input_digest":"sha256:x"}"#;
        let payload: EventPayload = serde_json::from_str(line).unwrap();
        assert!(
            payload.is_checkpoint(),
            "follow_up_observed is a checkpoint"
        );
        // The payload is not PartialEq (its decisions carry floats in
        // maps); the wire form is the contract, so round-trip through it.
        let back = serde_json::to_string(&payload).unwrap();
        let reparsed: EventPayload = serde_json::from_str(&back).unwrap();
        let back2 = serde_json::to_string(&reparsed).unwrap();
        assert_eq!(back2, back);
        match &payload {
            EventPayload::FollowUpObserved {
                check,
                status,
                verdict,
                finished_seq,
                results,
                ..
            } => {
                assert_eq!(check, "deal_won");
                assert_eq!(status, "observed");
                assert_eq!(verdict, "met");
                assert_eq!(*finished_seq, 41);
                assert_eq!(results.len(), 1);
            }
            other => panic!("expected FollowUpObserved, got {other:?}"),
        }
    }

    /// An absent field reads as its default (an older or a partial writer).
    #[test]
    fn follow_up_observed_reads_leniently() {
        let payload: EventPayload =
            serde_json::from_str(r#"{"type":"follow_up_observed"}"#).unwrap();
        match &payload {
            EventPayload::FollowUpObserved {
                check,
                status,
                verdict,
                observations,
                results,
                ..
            } => {
                assert_eq!(
                    (check.as_str(), status.as_str(), verdict.as_str()),
                    ("", "", "")
                );
                assert!(observations.is_empty() && results.is_empty());
            }
            other => panic!("expected FollowUpObserved, got {other:?}"),
        }
        assert!(payload.is_checkpoint());
    }

    /// The checkpoint rule over a real journal: `run_finished`, an event
    /// type this apb does not know, then `follow_up_observed` reads whole
    /// (the unknown event is settled by the checkpoint that follows it);
    /// the unknown event after `follow_up_observed` is refused.
    #[test]
    fn follow_up_observed_settles_an_unknown_event_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let lines = [
            r#"{"seq":1,"ts":1,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
            r#"{"seq":2,"ts":1,"type":"run_finished","outcome":"succeeded"}"#,
            r#"{"seq":3,"ts":1,"type":"alien_kind_from_the_future"}"#,
            r#"{"seq":4,"ts":1,"type":"follow_up_observed","check":"c","status":"missed","verdict":"unknown"}"#,
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let events = read_journal(dir.path()).unwrap();
        // The tolerant reader skips the unknown line and counts it; the
        // known lines keep their own seqs.
        assert_eq!(
            events.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            [1, 2, 4]
        );
        assert_eq!(
            events
                .unknown
                .iter()
                .map(|u| (u.seq, u.kind.clone()))
                .collect::<Vec<_>>(),
            [(3, "alien_kind_from_the_future".to_string())]
        );
        // Strict read_all settles the unknown event on the checkpoint: the
        // journal reads whole.
        let strict = read_all(dir.path()).unwrap();
        assert_eq!(
            strict.iter().map(|e| e.seq).collect::<Vec<_>>(),
            [1, 2, 4],
            "the settled line is gone from the strict read"
        );
        // After the checkpoint: refused.
        std::fs::write(
            &path,
            lines[..3].join("\n")
                + "\n"
                + r#"{"seq":4,"ts":1,"type":"follow_up_observed"}"#
                + "\n"
                + r#"{"seq":5,"ts":1,"type":"another_alien_kind"}"#
                + "\n",
        )
        .unwrap();
        assert!(read_all(dir.path()).is_err());
    }

    /// A journal that cannot be locked fails a durable append before its
    /// decision runs, and writes nothing. On Linux a file opened as a path
    /// only (`O_PATH`) cannot be locked.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_durable_append_needs_the_journal_lock() {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        std::fs::write(&path, "").unwrap();
        let unlockable = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(&path)
            .unwrap();
        let err = super::JournalLock::required(&unlockable)
            .err()
            .expect("an O_PATH handle cannot be locked");
        assert!(err.to_string().contains("could not be locked"));
        let lockable = std::fs::File::open(&path).unwrap();
        assert!(super::JournalLock::required(&lockable).is_ok());
    }

    use super::*;

    /// `run_started.external_data` is absent from an unflagged start (its
    /// line reads and writes as before) and an older line decodes as
    /// unflagged; a flagged start round trips.
    #[test]
    fn run_started_external_data_is_left_out_unless_set() {
        let old: EventPayload = serde_json::from_value(
            serde_json::json!({"type": "run_started", "playbook": "p", "version": "1.0.0"}),
        )
        .unwrap();
        assert!(matches!(
            old,
            EventPayload::RunStarted {
                external_data: false,
                ..
            }
        ));
        let line = serde_json::to_string(&old).unwrap();
        assert!(!line.contains("external_data"), "{line}");
        let flagged = EventPayload::RunStarted {
            playbook: "p".into(),
            version: "1.0.0".into(),
            definition: None,
            external_data: true,
        };
        let line = serde_json::to_string(&flagged).unwrap();
        assert!(line.contains("\"external_data\":true"), "{line}");
        let back: EventPayload = serde_json::from_str(&line).unwrap();
        assert!(matches!(
            back,
            EventPayload::RunStarted {
                external_data: true,
                ..
            }
        ));
    }

    /// Writers on separate handles (as separate processes would be) never
    /// share a seq and never tear a line, however their appends interleave.
    #[test]
    fn concurrent_appends_from_separate_handles_keep_seqs_unique_and_lines_whole() {
        let dir = tempfile::tempdir().unwrap();
        EventLog::create(dir.path()).unwrap();
        const WRITERS: usize = 6;
        const EACH: usize = 40;
        std::thread::scope(|s| {
            for w in 0..WRITERS {
                let run_dir = dir.path();
                s.spawn(move || {
                    // A long payload makes a split write likelier.
                    let detail = format!("writer {w} ").repeat(200);
                    let mut log = EventLog::open_foreign(run_dir).unwrap();
                    for _ in 0..EACH {
                        log.append(EventPayload::SupervisorLost {
                            detail: detail.clone(),
                        })
                        .unwrap();
                    }
                });
            }
        });
        let raw = std::fs::read_to_string(dir.path().join("events.jsonl")).unwrap();
        let mut seqs: Vec<u64> = raw
            .lines()
            .map(|l| serde_json::from_str::<Event>(l).expect("a whole line").seq)
            .collect();
        assert_eq!(seqs.len(), WRITERS * EACH);
        seqs.sort_unstable();
        seqs.dedup();
        assert_eq!(seqs.len(), WRITERS * EACH, "a seq was shared");
    }

    /// A writer outside the drive opens a journal whose last line is still
    /// being written, and settles its seq after it under the lock.
    #[test]
    fn a_foreign_writer_opens_past_a_torn_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EventLog::create(dir.path()).unwrap();
        log.append(EventPayload::SupervisorLost { detail: "a".into() })
            .unwrap();
        let path = dir.path().join("events.jsonl");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(b"{\"seq\":1,\"ts\":1,\"type\":\"super")
            .unwrap();
        assert!(EventLog::open(dir.path()).is_err());
        assert!(EventLog::open_foreign(dir.path()).is_ok());
    }

    /// A write torn inside a multi-byte character is a torn tail like any
    /// other: forgiven at the end, refused once a line follows it.
    #[test]
    fn a_tail_torn_inside_a_multibyte_character_is_forgiven_only_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EventLog::create(dir.path()).unwrap();
        log.append(EventPayload::SupervisorLost { detail: "a".into() })
            .unwrap();
        let path = dir.path().join("events.jsonl");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let torn = "{\"seq\":1,\"ts\":1,\"type\":\"supervisor_lost\",\"detail\":\"\u{e9}";
        f.write_all(&torn.as_bytes()[..torn.len() - 1]).unwrap();
        assert!(EventLog::open(dir.path()).is_err());
        let foreign = EventLog::open_foreign(dir.path()).unwrap();
        assert_eq!(foreign.peek_next_seq(), 1);
        assert_eq!(read_journal(dir.path()).unwrap().events.len(), 1);
        f.write_all(b"\n{\"seq\":2,\"ts\":2,\"type\":\"supervisor_lost\",\"detail\":\"b\"}\n")
            .unwrap();
        assert!(read_journal(dir.path()).is_err());
    }

    #[test]
    fn question_asked_round_trips_with_snake_case_tag() {
        let payload = EventPayload::QuestionAsked {
            node: "ask".into(),
            question: "which way".into(),
            options: vec!["left".into(), "right".into()],
        };
        let line = serde_json::to_string(&payload).unwrap();
        assert!(
            line.contains("\"type\":\"question_asked\""),
            "expected question_asked tag, got {line}"
        );
        let back: EventPayload = serde_json::from_str(&line).unwrap();
        match back {
            EventPayload::QuestionAsked {
                node,
                question,
                options,
            } => {
                assert_eq!(node, "ask");
                assert_eq!(question, "which way");
                assert_eq!(options, vec!["left".to_string(), "right".to_string()]);
            }
            other => panic!("expected QuestionAsked, got {other:?}"),
        }
    }

    #[test]
    fn question_asked_options_default_to_empty_when_absent() {
        // Old-style payload without `options` at all must still deserialize
        // (additive field, spec: options with #[serde(default)]).
        let line = r#"{"type":"question_asked","node":"ask","question":"q"}"#;
        let back: EventPayload = serde_json::from_str(line).unwrap();
        match back {
            EventPayload::QuestionAsked { options, .. } => {
                assert_eq!(options, Vec::<String>::new());
            }
            other => panic!("expected QuestionAsked, got {other:?}"),
        }
    }

    #[test]
    fn question_answered_round_trips_with_snake_case_tag() {
        let payload = EventPayload::QuestionAnswered {
            node: "ask".into(),
            answer: "left".into(),
            answered_by: "human".into(),
        };
        let line = serde_json::to_string(&payload).unwrap();
        assert!(
            line.contains("\"type\":\"question_answered\""),
            "expected question_answered tag, got {line}"
        );
        let back: EventPayload = serde_json::from_str(&line).unwrap();
        match back {
            EventPayload::QuestionAnswered {
                node,
                answer,
                answered_by,
            } => {
                assert_eq!(node, "ask");
                assert_eq!(answer, "left");
                assert_eq!(answered_by, "human");
            }
            other => panic!("expected QuestionAnswered, got {other:?}"),
        }
    }

    /// `decision_made.privacy_class` is additive: an old line decodes.
    #[test]
    fn decision_made_without_a_privacy_class_decodes() {
        let old = r#"{"type":"decision_made","use_site":"completion_check","calibrated":true,"mode":"shadow","questions_digest":"q","state_digest":"s","state_bytes":1,"answers":{},"applied":false}"#;
        match serde_json::from_str::<EventPayload>(old).unwrap() {
            EventPayload::DecisionMade { privacy_class, .. } => assert_eq!(privacy_class, None),
            other => panic!("{other:?}"),
        }
    }

    /// `attempt_started.cloud` is additive: an old line decodes without it,
    /// a shape a newer apb wrote reads as absent, and a record round-trips.
    #[test]
    fn attempt_started_cloud_is_additive_and_lenient() {
        let old = r#"{"type":"attempt_started","node":"w","attempt":1,"agent":"dsh"}"#;
        match serde_json::from_str::<EventPayload>(old).unwrap() {
            EventPayload::AttemptStarted { cloud, .. } => assert_eq!(cloud, None),
            other => panic!("{other:?}"),
        }
        let odd = r#"{"type":"attempt_started","node":"w","attempt":1,"agent":"dsh","cloud":7}"#;
        match serde_json::from_str::<EventPayload>(odd).unwrap() {
            EventPayload::AttemptStarted { cloud, .. } => assert_eq!(cloud, None),
            other => panic!("{other:?}"),
        }
        let new = r#"{"type":"attempt_started","node":"w","attempt":1,"agent":"dsh","cloud":{"provider":"near-ai-cloud","model":"Qwen/Qwen3.8-27B","privacy_class":"confidential_tee"}}"#;
        let p: EventPayload = serde_json::from_str(new).unwrap();
        let EventPayload::AttemptStarted { cloud: Some(c), .. } = &p else {
            panic!("{p:?}");
        };
        assert_eq!(
            c.privacy_class,
            apb_core::cloud_models::PrivacyClass::ConfidentialTee
        );
        let back: EventPayload = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&p).unwrap()
        );
    }

    /// Additive per the workspace rule: an old log line has no `spawn_ms` and
    /// must deserialize, not fail.
    #[test]
    fn attempt_started_spawn_ms_defaults_to_none_on_an_old_line() {
        let line =
            r#"{"seq":0,"ts":1,"type":"attempt_started","node":"a","attempt":1,"agent":"claude"}"#;
        let e: Event = serde_json::from_str(line).unwrap();
        match e.payload {
            EventPayload::AttemptStarted { spawn_ms, .. } => assert_eq!(spawn_ms, None),
            other => panic!("wrong payload: {other:?}"),
        }
    }

    #[test]
    fn attempt_started_spawn_ms_round_trips() {
        let p = EventPayload::AttemptStarted {
            item: None,
            node: "a".into(),
            attempt: 1,
            agent: "claude".into(),
            soul_delivery: None,
            skills_mode: None,
            pid: Some(4242),
            spawn_ms: Some(37),
            model: None,
            workdir: None,
            transcript: None,
            token: None,
            isolation: None,
            exec: None,
            cloud: None,
        };
        let s = serde_json::to_string(&p).unwrap();
        assert!(s.contains("\"spawn_ms\":37"), "got {s}");
        let back: EventPayload = serde_json::from_str(&s).unwrap();
        match back {
            EventPayload::AttemptStarted {
                node,
                attempt,
                agent,
                soul_delivery,
                skills_mode,
                pid,
                spawn_ms,
                ..
            } => {
                assert_eq!(node, "a");
                assert_eq!(attempt, 1);
                assert_eq!(agent, "claude");
                assert_eq!(soul_delivery, None);
                assert_eq!(skills_mode, None);
                assert_eq!(pid, Some(4242));
                assert_eq!(spawn_ms, Some(37));
            }
            other => panic!("expected AttemptStarted, got {other:?}"),
        }
    }

    #[test]
    fn attempt_finished_without_session_deserializes_to_none() {
        // An old log line, written before `session` existed.
        let line = r#"{"type":"attempt_finished","node":"a","attempt":1,"status":"succeeded"}"#;
        let back: EventPayload = serde_json::from_str(line).unwrap();
        match back {
            EventPayload::AttemptFinished { session, .. } => assert_eq!(session, None),
            other => panic!("expected AttemptFinished, got {other:?}"),
        }
    }

    #[test]
    fn host_task_events_without_the_hint_labels_still_decode() {
        // A line an apb before the hint labels wrote: no `hint_source`,
        // `fallback_of` or submission `model`.
        let old = r#"{"type":"host_task_requested","task_id":"w-2","node":"w","attempt":2,"prompt_ref":"tasks/w-2/prompt.md","workdir":"/w","model_hint":"sonnet"}"#;
        match serde_json::from_str::<EventPayload>(old).unwrap() {
            EventPayload::HostTaskRequested {
                model_hint,
                hint_source,
                fallback_of,
                ..
            } => {
                assert_eq!(model_hint.as_deref(), Some("sonnet"));
                assert_eq!((hint_source, fallback_of), (None, None));
            }
            other => panic!("expected HostTaskRequested, got {other:?}"),
        }
        let old = r#"{"type":"host_task_submitted","task_id":"w-2","status":"failed","submitted_by":"host"}"#;
        match serde_json::from_str::<EventPayload>(old).unwrap() {
            EventPayload::HostTaskSubmitted { model, .. } => assert_eq!(model, None),
            other => panic!("expected HostTaskSubmitted, got {other:?}"),
        }
        // A shape a newer apb might write reads as absent instead of failing
        // the journal.
        let newer = r#"{"type":"host_task_requested","task_id":"w-2","node":"w","attempt":2,"hint_source":{"kind":"something_new"},"fallback_of":{"attempt":"one"}}"#;
        match serde_json::from_str::<EventPayload>(newer).unwrap() {
            EventPayload::HostTaskRequested {
                hint_source,
                fallback_of,
                ..
            } => assert_eq!((hint_source, fallback_of), (None, None)),
            other => panic!("expected HostTaskRequested, got {other:?}"),
        }
    }

    #[test]
    fn attempt_finished_without_rejected_output_deserializes_to_none() {
        // An old log line, written before `rejected_output` existed.
        let line = r#"{"type":"attempt_finished","node":"a","attempt":1,"status":"failed"}"#;
        let back: EventPayload = serde_json::from_str(line).unwrap();
        match back {
            EventPayload::AttemptFinished {
                rejected_output, ..
            } => assert_eq!(rejected_output, None),
            other => panic!("expected AttemptFinished, got {other:?}"),
        }
    }

    #[test]
    fn attempt_finished_with_rejected_output_round_trips() {
        let payload = EventPayload::AttemptFinished {
            item: None,
            rejected_for: None,
            rejection_fingerprint: None,
            stalled: false,
            output_truncated: Vec::new(),
            transcript_incomplete: false,
            node: "a".into(),
            attempt: 1,
            status: "failed".into(),
            duration_ms: Some(42),
            session: None,
            summary: None,
            rejected_output: Some("interim progress only".into()),
            partial_output: None,
            failure_kind: None,
            usage: None,
        };
        let line = serde_json::to_string(&payload).unwrap();
        let back: EventPayload = serde_json::from_str(&line).unwrap();
        match back {
            EventPayload::AttemptFinished {
                rejected_output, ..
            } => assert_eq!(rejected_output.as_deref(), Some("interim progress only")),
            other => panic!("expected AttemptFinished, got {other:?}"),
        }
    }

    // D5: the stall fingerprint and flag are additive; an old line reads
    // None/false, a new one round-trips, and unset values write neither key.
    #[test]
    fn attempt_finished_without_stall_fields_deserializes_to_none_and_false() {
        let line = r#"{"type":"attempt_finished","node":"a","attempt":1,"status":"failed"}"#;
        let back: EventPayload = serde_json::from_str(line).unwrap();
        match back {
            EventPayload::AttemptFinished {
                rejection_fingerprint,
                stalled,
                ..
            } => {
                assert_eq!(rejection_fingerprint, None);
                assert!(!stalled);
            }
            other => panic!("expected AttemptFinished, got {other:?}"),
        }
    }

    #[test]
    fn attempt_finished_stall_fields_round_trip_and_stay_out_when_unset() {
        let payload = EventPayload::AttemptFinished {
            item: None,
            rejected_for: Some("output_contract: field `b` must be a number".into()),
            rejection_fingerprint: Some("0123456789abcdef".into()),
            stalled: true,
            output_truncated: Vec::new(),
            transcript_incomplete: false,
            node: "a".into(),
            attempt: 2,
            status: "failed".into(),
            duration_ms: Some(42),
            session: None,
            summary: None,
            rejected_output: None,
            partial_output: None,
            failure_kind: None,
            usage: None,
        };
        let line = serde_json::to_string(&payload).unwrap();
        assert!(
            line.contains(r#""rejection_fingerprint":"0123456789abcdef""#),
            "{line}"
        );
        assert!(line.contains(r#""stalled":true"#), "{line}");
        let back: EventPayload = serde_json::from_str(&line).unwrap();
        match back {
            EventPayload::AttemptFinished {
                rejection_fingerprint,
                stalled,
                ..
            } => {
                assert_eq!(rejection_fingerprint.as_deref(), Some("0123456789abcdef"));
                assert!(stalled);
            }
            other => panic!("expected AttemptFinished, got {other:?}"),
        }
        // Neither key is written when unset.
        let payload = EventPayload::AttemptFinished {
            item: None,
            rejected_for: None,
            rejection_fingerprint: None,
            stalled: false,
            output_truncated: Vec::new(),
            transcript_incomplete: false,
            node: "a".into(),
            attempt: 2,
            status: "failed".into(),
            duration_ms: Some(42),
            session: None,
            summary: None,
            rejected_output: None,
            partial_output: None,
            failure_kind: None,
            usage: None,
        };
        let line = serde_json::to_string(&payload).unwrap();
        assert!(!line.contains("rejection_fingerprint"), "{line}");
        assert!(!line.contains(r#""stalled""#), "{line}");
    }

    // D4: the proof event round-trips, its optional fields stay out when
    // unset, and an older reader skips it (it is not a checkpoint, so an
    // unknown event after a later checkpoint is just counted).
    #[test]
    fn check_proved_round_trips_with_and_without_changed_tree() {
        let payload = EventPayload::CheckProved {
            node: "w".into(),
            script: "scripts/x.sh".into(),
            failed_first: true,
            on_green_before: None,
            changed_tree: false,
        };
        let line = serde_json::to_string(&payload).unwrap();
        assert!(!line.contains("on_green_before"), "{line}");
        assert!(!line.contains("changed_tree"), "{line}");
        let back: EventPayload = serde_json::from_str(&line).unwrap();
        match back {
            EventPayload::CheckProved {
                node,
                failed_first,
                on_green_before,
                changed_tree,
                ..
            } => {
                assert_eq!(node, "w");
                assert!(failed_first);
                assert_eq!(on_green_before, None);
                assert!(!changed_tree);
            }
            other => panic!("expected CheckProved, got {other:?}"),
        }
        let payload = EventPayload::CheckProved {
            node: "w".into(),
            script: "scripts/x.sh".into(),
            failed_first: false,
            on_green_before: Some("skip".into()),
            changed_tree: true,
        };
        let line = serde_json::to_string(&payload).unwrap();
        let back: EventPayload = serde_json::from_str(&line).unwrap();
        match back {
            EventPayload::CheckProved {
                on_green_before,
                changed_tree,
                ..
            } => {
                assert_eq!(on_green_before.as_deref(), Some("skip"));
                assert!(changed_tree);
            }
            other => panic!("expected CheckProved, got {other:?}"),
        }
        // Not a checkpoint: an older apb counts it as an unknown event and
        // still sees the next checkpoint.
        assert!(!payload.is_checkpoint());
    }

    /// An old journal line, written before `failure_kind` existed, still parses
    /// (spec 2026-08-05 section 2.3: every new payload field is additive).
    #[test]
    fn attempt_finished_without_failure_kind_deserializes_to_none() {
        let line = r#"{"type":"attempt_finished","node":"a","attempt":1,"status":"failed"}"#;
        let back: EventPayload = serde_json::from_str(line).unwrap();
        match back {
            EventPayload::AttemptFinished { failure_kind, .. } => assert_eq!(failure_kind, None),
            other => panic!("expected AttemptFinished, got {other:?}"),
        }
    }

    /// An old log line, written before `rejected_for` existed, reads as
    /// `None`; a rejection carries the reason and round-trips.
    #[test]
    fn attempt_finished_rejected_for_decodes_and_round_trips() {
        let old = r#"{"type":"attempt_finished","node":"a","attempt":1,"status":"failed"}"#;
        match serde_json::from_str::<EventPayload>(old).unwrap() {
            EventPayload::AttemptFinished { rejected_for, .. } => assert_eq!(rejected_for, None),
            other => panic!("expected AttemptFinished, got {other:?}"),
        }
        let payload = EventPayload::AttemptFinished {
            item: None,
            output_truncated: Vec::new(),
            transcript_incomplete: false,
            node: "a".into(),
            attempt: 1,
            status: "failed".into(),
            duration_ms: Some(42),
            session: None,
            summary: None,
            rejected_output: None,
            partial_output: None,
            failure_kind: None,
            usage: None,
            rejected_for: Some("missing required section".into()),
            rejection_fingerprint: None,
            stalled: false,
        };
        let line = serde_json::to_string(&payload).unwrap();
        match serde_json::from_str::<EventPayload>(&line).unwrap() {
            EventPayload::AttemptFinished { rejected_for, .. } => {
                assert_eq!(rejected_for.as_deref(), Some("missing required section"));
            }
            other => panic!("expected AttemptFinished, got {other:?}"),
        }
    }

    /// A payload without a rejection does not write the key at all.
    #[test]
    fn attempt_finished_without_rejected_for_omits_the_key() {
        let payload = EventPayload::AttemptFinished {
            item: None,
            output_truncated: Vec::new(),
            transcript_incomplete: false,
            node: "a".into(),
            attempt: 1,
            status: "succeeded".into(),
            duration_ms: Some(42),
            session: None,
            summary: None,
            rejected_output: None,
            partial_output: None,
            failure_kind: None,
            usage: None,
            rejected_for: None,
            rejection_fingerprint: None,
            stalled: false,
        };
        let line = serde_json::to_string(&payload).unwrap();
        assert!(!line.contains("rejected_for"));
    }

    /// An old `read_only_violated` line, written before `concurrent_with`
    /// existed, decodes with an empty list (spec loops-and-graphs D1).
    #[test]
    fn read_only_violated_without_concurrent_with_decodes_to_an_empty_list() {
        let old = r#"{"type":"read_only_violated","node":"a","attempt":1,"tier":"detected","changes":[{"path":"x","change":"modified"}]}"#;
        match serde_json::from_str::<EventPayload>(old).unwrap() {
            EventPayload::ReadOnlyViolated {
                concurrent_with, ..
            } => {
                assert!(concurrent_with.is_empty());
            }
            other => panic!("expected ReadOnlyViolated, got {other:?}"),
        }
    }

    #[test]
    fn attempt_finished_with_failure_kind_round_trips() {
        let payload = EventPayload::AttemptFinished {
            item: None,
            output_truncated: Vec::new(),
            transcript_incomplete: false,
            node: "a".into(),
            attempt: 1,
            status: "failed".into(),
            duration_ms: Some(42),
            session: None,
            summary: None,
            rejected_output: None,
            partial_output: None,
            failure_kind: Some("transient".into()),
            usage: None,
            rejected_for: None,
            rejection_fingerprint: None,
            stalled: false,
        };
        let line = serde_json::to_string(&payload).unwrap();
        let back: EventPayload = serde_json::from_str(&line).unwrap();
        match back {
            EventPayload::AttemptFinished { failure_kind, .. } => {
                assert_eq!(failure_kind.as_deref(), Some("transient"));
            }
            other => panic!("expected AttemptFinished, got {other:?}"),
        }
    }

    /// Old `fallback_triggered` lines carry agent ids only; the models are
    /// additive and default to `None`.
    #[test]
    fn fallback_triggered_without_models_deserializes_to_none() {
        let line = r#"{"type":"fallback_triggered","node":"a","from":"claude","to":"claude-code"}"#;
        let back: EventPayload = serde_json::from_str(line).unwrap();
        match back {
            EventPayload::FallbackTriggered {
                from_model,
                to_model,
                reason,
                executed_by,
                ..
            } => {
                assert_eq!(from_model, None);
                assert_eq!(to_model, None);
                assert_eq!(reason, None);
                assert_eq!(executed_by, None);
            }
            other => panic!("expected FallbackTriggered, got {other:?}"),
        }
    }

    /// The one constructor writes exactly the line older binaries wrote
    /// when no reason and no `executed_by` is given: neither key appears.
    #[test]
    fn fallback_triggered_without_new_fields_writes_the_old_line() {
        let payload = EventPayload::fallback_triggered(
            "a",
            "claude".into(),
            "claude".into(),
            Some("project/main".into()),
            (Some("haiku".into()), Some("opus".into())),
            None,
            None,
        );
        assert_eq!(
            serde_json::to_string(&payload).unwrap(),
            r#"{"type":"fallback_triggered","node":"a","from":"claude","to":"claude","profile":"project/main","from_model":"haiku","to_model":"opus"}"#
        );
    }

    /// `fallback_triggered` is not decoded leniently, so a reason is read
    /// from any string: a reason a newer apb names must not fail the
    /// journal, and every reason is written back byte for byte.
    #[test]
    fn fallback_triggered_reasons_and_executed_by_round_trip_byte_for_byte() {
        use crate::execution_identity::CloseReason;
        for (reason, want) in [
            ("check_rejected", CloseReason::CheckRejected),
            ("routing", CloseReason::Routing),
            ("run_paused", CloseReason::RunPaused),
            (
                "a_reason_from_a_newer_apb",
                CloseReason::Other("a_reason_from_a_newer_apb".into()),
            ),
            ("Not A Slug", CloseReason::Other("Not A Slug".into())),
        ] {
            let line = format!(
                r#"{{"type":"fallback_triggered","node":"a","from":"host","to":"host","reason":"{reason}","executed_by":"host"}}"#
            );
            let back: EventPayload = serde_json::from_str(&line).unwrap();
            match &back {
                EventPayload::FallbackTriggered {
                    reason: Some(r),
                    executed_by,
                    ..
                } => {
                    assert_eq!(r, &want);
                    assert_eq!(executed_by.as_deref(), Some("host"));
                }
                other => panic!("expected FallbackTriggered, got {other:?}"),
            }
            assert_eq!(serde_json::to_string(&back).unwrap(), line);
        }
    }

    /// `exec.entered` is new inside the lenient `exec`: a reason this apb
    /// does not know keeps the step instead of dropping the whole `exec`.
    #[test]
    fn attempt_started_keeps_exec_whose_entry_names_an_unknown_reason() {
        use crate::execution_identity::{CloseReason, StepEntry};
        let line = r#"{"seq":3,"ts":1,"type":"attempt_started","node":"a","attempt":1,"agent":"claude","pid":null,"spawn_ms":null,"exec":{"binding":"ab","step":1,"source":{"kind":"fallback","index":1,"of":1},"executed_by":"cli","entered":{"from_step":0,"closed_attempt":2,"reason":"a_reason_from_a_newer_apb"}}}"#;
        let e: Event = serde_json::from_str(line).unwrap();
        match &e.payload {
            EventPayload::AttemptStarted { exec: Some(x), .. } => assert_eq!(
                x.entered,
                Some(StepEntry {
                    from_step: 0,
                    closed_attempt: 2,
                    reason: CloseReason::Other("a_reason_from_a_newer_apb".into()),
                })
            ),
            other => panic!("expected AttemptStarted with exec, got {other:?}"),
        }
        assert_eq!(serde_json::to_string(&e).unwrap(), line);
    }

    /// An `entered` in a shape a newer apb wrote reads as absent and keeps
    /// the rest of `exec`: the binding, step, source and executor survive.
    #[test]
    fn attempt_started_keeps_exec_whose_entry_has_another_shape() {
        for entered in [
            r#"{"from_step":0,"closed_attempt":"two","reason":"failed"}"#,
            r#""a string from a newer apb""#,
        ] {
            let line = format!(
                r#"{{"seq":3,"ts":1,"type":"attempt_started","node":"a","attempt":1,"agent":"claude","pid":null,"spawn_ms":null,"exec":{{"binding":"ab","step":1,"source":{{"kind":"primary"}},"executed_by":"cli","entered":{entered}}}}}"#
            );
            let e: Event = serde_json::from_str(&line).unwrap();
            match &e.payload {
                EventPayload::AttemptStarted { exec: Some(x), .. } => {
                    assert_eq!(x.binding, "ab");
                    assert_eq!(x.step, 1);
                    assert_eq!(x.executed_by, "cli");
                    assert_eq!(x.entered, None);
                }
                other => panic!("expected AttemptStarted with exec, got {other:?}"),
            }
        }
    }

    #[test]
    fn attempt_finished_with_session_round_trips() {
        let payload = EventPayload::AttemptFinished {
            item: None,
            rejected_for: None,
            rejection_fingerprint: None,
            stalled: false,
            output_truncated: Vec::new(),
            transcript_incomplete: false,
            node: "a".into(),
            attempt: 1,
            status: "succeeded".into(),
            duration_ms: Some(42),
            session: Some("abc".into()),
            summary: Some("did the thing".into()),
            rejected_output: None,
            partial_output: None,
            failure_kind: None,
            usage: None,
        };
        let line = serde_json::to_string(&payload).unwrap();
        let back: EventPayload = serde_json::from_str(&line).unwrap();
        match back {
            EventPayload::AttemptFinished { session, .. } => {
                assert_eq!(session.as_deref(), Some("abc"));
            }
            other => panic!("expected AttemptFinished, got {other:?}"),
        }
    }

    #[test]
    fn run_error_round_trips_with_snake_case_tag() {
        let payload = EventPayload::RunError {
            node: Some("work".into()),
            reason: "node `work` has no outgoing edge and is not finish".into(),
        };
        let line = serde_json::to_string(&payload).unwrap();
        assert!(
            line.contains("\"type\":\"run_error\""),
            "expected run_error tag, got {line}"
        );
        let back: EventPayload = serde_json::from_str(&line).unwrap();
        match back {
            EventPayload::RunError { node, reason } => {
                assert_eq!(node.as_deref(), Some("work"));
                assert!(reason.contains("no outgoing edge"));
            }
            other => panic!("expected RunError, got {other:?}"),
        }
    }

    #[test]
    fn run_error_defaults_both_fields_when_absent() {
        // No existing log carries this variant at all (it is new), but the
        // additive-field convention still applies: a bare tag must still
        // deserialize.
        let line = r#"{"type":"run_error"}"#;
        let back: EventPayload = serde_json::from_str(line).unwrap();
        match back {
            EventPayload::RunError { node, reason } => {
                assert_eq!(node, None);
                assert_eq!(reason, "");
            }
            other => panic!("expected RunError, got {other:?}"),
        }
    }

    // --- torn-tail tolerance (#103.3) --------------------------------------

    /// One complete event line plus a half-written one, which is exactly what
    /// a reader sees while the drive is appending to `events.jsonl`.
    fn torn_log(dir: &std::path::Path) {
        std::fs::write(
            dir.join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":1,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
                "\n",
                r#"{"seq":1,"ts":2,"type":"node_star"#,
            ),
        )
        .unwrap();
    }

    #[test]
    fn read_all_stays_strict_on_a_torn_final_line() {
        // The engine's own consumers must keep failing loudly on a log they
        // cannot read in full: this pins that the lossy variant below is an
        // addition, not a relaxation of the strict contract.
        let dir = tempfile::tempdir().unwrap();
        torn_log(dir.path());
        assert!(read_all(dir.path()).is_err());
    }

    /// A strict reader that catches a line another writer is still writing
    /// waits for that write under the append lock and reads it whole.
    #[test]
    fn read_all_reads_a_line_a_live_writer_is_finishing() {
        let dir = tempfile::tempdir().unwrap();
        torn_log(dir.path());
        let path = dir.path().join("events.jsonl");
        let mut writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let held = writer.try_clone().unwrap();
        let lock = JournalLock::required(&held).unwrap();
        let reader = {
            let dir = dir.path().to_path_buf();
            std::thread::spawn(move || read_all(&dir))
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        writer
            .write_all(b"ted\",\"node\":\"a\",\"attempt\":1}\n")
            .unwrap();
        drop(lock);
        let events = reader.join().unwrap().unwrap();
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn read_all_lossy_tail_drops_a_torn_final_line() {
        let dir = tempfile::tempdir().unwrap();
        torn_log(dir.path());
        let events = read_all_lossy_tail(dir.path()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, 0);
    }

    #[test]
    fn read_all_lossy_tail_still_errors_on_a_malformed_middle_line() {
        // Only the very last line can be torn by a concurrent append. An
        // unparsable line with anything after it is real corruption, and
        // silently skipping it would hand the caller a journal with a hole.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":1,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
                "\n",
                r#"{"seq":1,"ts":2,"type":"node_star"#,
                "\n",
                r#"{"seq":2,"ts":3,"type":"run_finished","outcome":"succeeded"}"#,
                "\n",
            ),
        )
        .unwrap();
        assert!(read_all_lossy_tail(dir.path()).is_err());
    }

    #[test]
    fn read_all_lossy_tail_errors_when_a_blank_line_follows_the_torn_one() {
        // A blank line IS a further line: the unparsable one is then not the
        // tail a concurrent append leaves behind, it is a hole in the middle of
        // the journal. Forgiving it would hide real corruption behind the
        // read-only reporting surfaces.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":1,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
                "\n",
                r#"{"seq":1,"ts":2,"type":"node_star"#,
                "\n",
                "\n",
            ),
        )
        .unwrap();
        assert!(
            read_all_lossy_tail(dir.path()).is_err(),
            "a torn line followed by a blank line is not a tolerable torn tail"
        );
    }

    #[test]
    fn read_all_lossy_tail_still_forgives_a_torn_line_ended_by_a_newline() {
        // The other side of the same rule: a complete-looking newline after the
        // torn line, with nothing at all after it, is still the tail.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":1,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
                "\n",
                r#"{"seq":1,"ts":2,"type":"node_star"#,
                "\n",
            ),
        )
        .unwrap();
        let events = read_all_lossy_tail(dir.path()).unwrap();
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn read_all_lossy_tail_reads_an_intact_log_exactly_like_read_all() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":1,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
                "\n",
                r#"{"seq":1,"ts":3,"type":"run_finished","outcome":"succeeded"}"#,
                "\n",
            ),
        )
        .unwrap();
        let strict = read_all(dir.path()).unwrap();
        let lossy = read_all_lossy_tail(dir.path()).unwrap();
        assert_eq!(strict.len(), 2);
        assert_eq!(
            serde_json::to_string(&strict).unwrap(),
            serde_json::to_string(&lossy).unwrap()
        );
    }

    #[test]
    fn a_decision_record_parses_and_reads_leniently() {
        let line = r#"{"seq":3,"ts":1,"type":"decision_made","use_site":"completion_check","node":"w","attempt":1,"provider":"p","model":"m","calibrated":true,"mode":"shadow","questions_digest":"sha256:q","state_digest":"sha256:s","state_bytes":10,"answers":{"final_result":{"p":0.9}},"applied":false,"would_change":false,"baseline":{"regex_flag":false,"pattern":null},"latency_ms":5,"input_tokens":7,"cost_usd":0.1,"cached":false,"error":null}"#;
        let ev: Event = serde_json::from_str(line).unwrap();
        assert!(is_known_kind("decision_made"));
        assert!(
            !ev.payload.is_checkpoint(),
            "skipping it relies on the next checkpoint"
        );
        // Structured fields of a shape this binary cannot read decode as
        // empty instead of failing the journal.
        let newer = line
            .replace(
                r#""answers":{"final_result":{"p":0.9}}"#,
                r#""answers":["a newer shape"]"#,
            )
            .replace(
                r#""baseline":{"regex_flag":false,"pattern":null}"#,
                r#""baseline":"newer""#,
            );
        let ev: Event = serde_json::from_str(&newer).unwrap();
        let EventPayload::DecisionMade {
            answers, baseline, ..
        } = ev.payload
        else {
            panic!("a decision_made")
        };
        assert!(answers.is_empty() && baseline.is_none());
    }

    #[test]
    fn the_new_optional_fields_leave_old_lines_byte_identical() {
        // Lines as an apb before issue #165 Parts 10-12 wrote them: they
        // parse, and written back they are the same bytes (the new fields
        // are absent when unset).
        for line in [
            r#"{"seq":1,"ts":1,"type":"wake_raised","trigger":"node_failed","node":"w","detail":"boom"}"#,
            r#"{"seq":2,"ts":1,"type":"review_requested","node":"g","options":["approve","reject"],"instruction":"x"}"#,
            r#"{"seq":3,"ts":1,"type":"fallback_triggered","node":"w","from":"a","to":"b","from_model":"m","to_model":"n"}"#,
        ] {
            let ev: Event = serde_json::from_str(line).unwrap();
            assert_eq!(serde_json::to_string(&ev).unwrap(), line);
        }
        // A triage of a shape this binary cannot read is dropped, not fatal.
        let newer = r#"{"seq":1,"ts":1,"type":"wake_raised","trigger":"node_failed","node":"w","detail":"d","triage":"newer"}"#;
        let ev: Event = serde_json::from_str(newer).unwrap();
        assert!(matches!(
            ev.payload,
            EventPayload::WakeRaised { triage: None, .. }
        ));
    }

    #[test]
    fn budget_events_decode_without_optional_fields_and_a_future_amount_shape_reads_as_absent() {
        use crate::budget::kind::{GateBasis, GateDecision};
        let set: Event =
            serde_json::from_str(r#"{"seq":1,"ts":1,"type":"budget_set","tokens":1000}"#).unwrap();
        let EventPayload::BudgetSet {
            tokens,
            usd,
            on_no_estimate,
            source,
            by,
            ..
        } = set.payload
        else {
            panic!("a budget_set")
        };
        assert_eq!((tokens, usd, source, by), (Some(1000), None, None, None));
        assert_eq!(on_no_estimate, apb_core::budget::OnNoEstimate::Ask);
        // A policy and a source a newer apb wrote read as the defaults.
        let newer: Event = serde_json::from_str(
            r#"{"seq":1,"ts":1,"type":"budget_set","usd":2.5,"on_no_estimate":"ask_twice","source":"schedule"}"#,
        )
        .unwrap();
        assert!(matches!(
            newer.payload,
            EventPayload::BudgetSet {
                source: None,
                usd: Some(_),
                ..
            }
        ));
        let gate: Event = serde_json::from_str(
            r#"{"seq":2,"ts":1,"type":"budget_gate","node":"a","decision":"paused","basis":"median"}"#,
        )
        .unwrap();
        assert!(matches!(
            gate.payload,
            EventPayload::BudgetGate {
                decision: GateDecision::Paused,
                basis: GateBasis::Median,
                need: None,
                remaining: None,
                ..
            }
        ));
        // A future amount shape, spent shape and decision read as absent.
        let future: Event = serde_json::from_str(
            r#"{"seq":3,"ts":1,"type":"budget_gate","node":"a","decision":"deferred","basis":"forecast","need":{"tokens":"lots"},"remaining":"left","spent":"x"}"#,
        )
        .unwrap();
        let EventPayload::BudgetGate {
            decision,
            basis,
            need,
            remaining,
            spent,
            ..
        } = future.payload
        else {
            panic!("a budget_gate")
        };
        assert_eq!(
            (decision, basis),
            (GateDecision::Unknown, GateBasis::Unknown)
        );
        assert!(need.is_none() && remaining.is_none());
        assert_eq!(spent, crate::budget::BudgetSpent::default());
        // Neither is a checkpoint: each is safe to skip up to the next one.
        let raw = serde_json::from_str::<Event>(r#"{"seq":4,"ts":1,"type":"budget_set"}"#);
        assert!(!raw.unwrap().payload.is_checkpoint());
    }
}

#[cfg(test)]
mod edge_address_field_tests {
    use super::*;

    fn decode(line: &str) -> Event {
        serde_json::from_str(line).unwrap()
    }

    #[test]
    fn hop_edges_decode_absent_valid_and_malformed() {
        let base =
            r#"{"seq":1,"ts":1,"type":"edge_traversed","from":"a","to":"b","uncounted":true"#;
        for (tail, want) in [
            ("}", Vec::<String>::new()),
            (
                r#","edges":["e:a>b#1","id:x"]}"#,
                vec!["e:a>b#1".into(), "id:x".into()],
            ),
            (r#","edges":5}"#, Vec::new()),
            (r#","edges":[1]}"#, Vec::new()),
            (r#","edges":null}"#, Vec::new()),
        ] {
            let ev = decode(&format!("{base}{tail}"));
            let EventPayload::EdgeTraversed {
                edges, uncounted, ..
            } = ev.payload
            else {
                panic!("an edge_traversed")
            };
            assert!(uncounted);
            assert_eq!(edges, want, "{tail}");
        }
        // Absent edges stay absent on the wire.
        let line = format!("{base}}}");
        assert_eq!(serde_json::to_string(&decode(&line)).unwrap(), line);
    }

    #[test]
    fn judge_edge_addresses_decode_absent_valid_and_malformed() {
        let base = r#"{"seq":1,"ts":1,"type":"decision_made","use_site":"judge_edge","node":"a","attempt":1"#;
        for (tail, want) in [
            ("}", 0usize),
            (r#","edge_addresses":{"edge_0":"e:a>b#1"}}"#, 1),
            (r#","edge_addresses":"x"}"#, 0),
            (r#","edge_addresses":{"edge_0":5}}"#, 0),
        ] {
            let ev = decode(&format!("{base}{tail}"));
            let EventPayload::DecisionMade { edge_addresses, .. } = ev.payload else {
                panic!("a decision_made")
            };
            assert_eq!(edge_addresses.len(), want, "{tail}");
        }
    }

    #[test]
    fn definition_digests_decode_absent_valid_and_malformed_on_every_boundary() {
        let bases = [
            r#"{"seq":1,"ts":1,"type":"run_started","playbook":"p","version":"1.0.0""#,
            r#"{"seq":1,"ts":1,"type":"run_resumed","from_node":"a""#,
            r#"{"seq":1,"ts":1,"type":"patch_applied","version":"1.0.1","classification":"improvement","continue_from":"a""#,
        ];
        let definition = |p: &EventPayload| match p {
            EventPayload::RunStarted { definition, .. }
            | EventPayload::RunResumed { definition, .. }
            | EventPayload::PatchApplied { definition, .. } => definition.clone(),
            other => panic!("not a boundary: {other:?}"),
        };
        for base in bases {
            for (tail, want) in [
                ("}", None),
                (r#","definition":"abc"}"#, Some("abc")),
                (r#","definition":null}"#, None),
                (r#","definition":5}"#, None),
                (r#","definition":{"digest":"x"}}"#, None),
            ] {
                let ev = decode(&format!("{base}{tail}"));
                assert_eq!(definition(&ev.payload).as_deref(), want, "{base}{tail}");
            }
            // An absent digest stays absent on the wire.
            let line = format!("{base}}}");
            assert_eq!(serde_json::to_string(&decode(&line)).unwrap(), line);
        }
    }
}

/// The deferred retry events, the guard the log writes with them and the
/// binary versions on provenance and resume.
#[cfg(test)]
mod deferral_tests {
    use super::*;

    /// The binary version on `run_provenance` and `run_resumed`: an older
    /// line without it reads as absent and writes back byte for byte; a
    /// present one round-trips.
    #[test]
    fn apb_versions_are_additive_on_provenance_and_resume() {
        let decode = |line: &str| serde_json::from_str::<Event>(line).unwrap();
        for old in [
            r#"{"seq":1,"ts":5,"type":"run_provenance"}"#,
            r#"{"seq":2,"ts":5,"type":"run_resumed","from_node":"a"}"#,
        ] {
            assert_eq!(serde_json::to_string(&decode(old)).unwrap(), old);
        }
        let line = r#"{"seq":2,"ts":5,"type":"run_resumed","from_node":"a","apb":"1.0.0"}"#;
        match decode(line).payload {
            EventPayload::RunResumed { apb, .. } => assert_eq!(apb.as_deref(), Some("1.0.0")),
            other => panic!("{other:?}"),
        }
        assert_eq!(serde_json::to_string(&decode(line)).unwrap(), line);
        assert_eq!(apb_version().as_deref(), Some(env!("CARGO_PKG_VERSION")));
    }

    /// The `run.previous_success` record on `run_provenance`: an older
    /// line without it reads as absent and writes back byte for byte; a
    /// present one round-trips.
    /// The untrusted followers on `run_provenance`: an older line
    /// without the field reads as empty and writes back byte for byte; a
    /// present one round-trips.
    #[test]
    fn untrusted_is_additive_on_run_provenance() {
        let decode = |line: &str| serde_json::from_str::<Event>(line).unwrap();
        let old = r#"{"seq":1,"ts":5,"type":"run_provenance"}"#;
        assert_eq!(serde_json::to_string(&decode(old)).unwrap(), old);
        match decode(old).payload {
            EventPayload::RunProvenance { untrusted, .. } => assert!(untrusted.is_empty()),
            other => panic!("{other:?}"),
        }
        let line = r#"{"seq":2,"ts":5,"type":"run_provenance","untrusted":[{"node":"w","sources":["param issue_body"],"outward":["runs with network access"],"accepted":"labels come from params"}]}"#;
        match decode(line).payload {
            EventPayload::RunProvenance { untrusted, .. } => {
                assert_eq!(untrusted.len(), 1);
                assert_eq!(untrusted[0].node, "w");
                assert_eq!(untrusted[0].sources, vec!["param issue_body"]);
                assert_eq!(
                    untrusted[0].accepted.as_deref(),
                    Some("labels come from params")
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(serde_json::to_string(&decode(line)).unwrap(), line);
    }

    #[test]
    fn previous_success_is_additive_on_run_provenance() {
        let decode = |line: &str| serde_json::from_str::<Event>(line).unwrap();
        let old = r#"{"seq":1,"ts":5,"type":"run_provenance"}"#;
        assert_eq!(serde_json::to_string(&decode(old)).unwrap(), old);
        match decode(old).payload {
            EventPayload::RunProvenance {
                previous_success, ..
            } => {
                assert!(previous_success.is_none())
            }
            other => panic!("{other:?}"),
        }
        let line = r#"{"seq":2,"ts":5,"type":"run_provenance","previous_success":{"run_id":"r1","started_at":"2026-11-06T07:00:00Z","outputs":{"nodes.a.output":"[3,7]"}}}"#;
        match decode(line).payload {
            EventPayload::RunProvenance {
                previous_success: Some(ps),
                ..
            } => {
                assert_eq!(ps.run_id.as_deref(), Some("r1"));
                assert_eq!(ps.started_at.as_deref(), Some("2026-11-06T07:00:00Z"));
                assert_eq!(
                    ps.outputs.get("nodes.a.output").map(String::as_str),
                    Some("[3,7]")
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(serde_json::to_string(&decode(line)).unwrap(), line);
    }

    /// The deferral events decode from their bare tag (every field has a
    /// default), are none of them checkpoints, and round-trip.
    #[test]
    fn deferral_events_decode_leniently_and_are_not_checkpoints() {
        for kind in [
            "retry_deferred",
            "deferred_retry_guard",
            "drive_released",
            "retry_expedited",
        ] {
            let p: EventPayload =
                serde_json::from_value(serde_json::json!({ "type": kind })).unwrap();
            assert!(!p.is_checkpoint(), "{kind}");
            assert!(is_known_kind(kind));
        }
        let line = r#"{"seq":3,"ts":5,"type":"retry_deferred","node":"n","after_attempt":2,"retry":1,"step":0,"binding":"ab","delay_ms":60000,"failure_kind":"agent"}"#;
        let ev: Event = serde_json::from_str(line).unwrap();
        assert_eq!(serde_json::to_string(&ev).unwrap(), line);
        let expedited = r#"{"seq":4,"ts":5,"type":"retry_expedited","node":"n","by":"martian"}"#;
        match serde_json::from_str::<Event>(expedited).unwrap().payload {
            EventPayload::RetryExpedited { by, .. } => assert_eq!(by, None),
            other => panic!("{other:?}"),
        }
        // A bare `retry_deferred` (a newer apb's shape this one reads
        // leniently) names no node: it opens nothing in the guard or the
        // run state, so nothing waits forever on node "".
        let bare: EventPayload =
            serde_json::from_value(serde_json::json!({ "type": "retry_deferred" })).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut log = EventLog::create(dir.path()).unwrap();
        log.append(bare).unwrap();
        log.append(EventPayload::node_finished(
            "x",
            "succeeded",
            1,
            String::new(),
        ))
        .unwrap();
        let events = read_all(dir.path()).unwrap();
        assert_eq!(events.len(), 2, "no guard follows the checkpoint");
        assert!(crate::state::RunState::fold(&events).deferred.is_empty());
    }

    /// A newer apb's shape of `evidence_observed.observations` reads as no
    /// observation, never as a journal that does not read.
    #[test]
    fn evidence_observations_decode_leniently() {
        let line = r#"{"seq":3,"ts":5,"type":"evidence_observed","observations":{"v":2}}"#;
        match serde_json::from_str::<Event>(line).unwrap().payload {
            EventPayload::EvidenceObserved { observations } => assert!(observations.is_empty()),
            other => panic!("{other:?}"),
        }
    }

    /// The run guard naming `failure_held` the log writes after a failed
    /// finish of a node that may hold an edge (the failure gate rule).
    mod failure_held_guard {
        use super::*;

        fn finished(node: &str, status: &str) -> EventPayload {
            EventPayload::node_finished(node, status, 1, String::new())
        }

        fn added_by(dir: &Path, before: u64) -> Vec<serde_json::Value> {
            let bytes = std::fs::read(dir.join("events.jsonl")).unwrap();
            std::str::from_utf8(&bytes[before as usize..])
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }

        fn len(dir: &Path) -> u64 {
            std::fs::metadata(dir.join("events.jsonl")).unwrap().len()
        }

        fn held_log(dir: &Path) -> EventLog {
            let mut log = EventLog::create(dir).unwrap();
            log.set_failure_hold(["check".to_string()].into());
            log
        }

        #[test]
        fn a_failed_finish_of_a_held_node_is_followed_by_the_guard_in_one_write() {
            let dir = tempfile::tempdir().unwrap();
            let mut log = held_log(dir.path());
            for status in ["failed", "timed_out"] {
                let before = len(dir.path());
                let ev = log.append(finished("check", status)).unwrap();
                assert!(matches!(ev.payload, EventPayload::NodeFinished { .. }));
                let lines = added_by(dir.path(), before);
                assert_eq!(lines.len(), 2, "{lines:?}");
                assert_eq!(lines[0]["type"], "node_finished");
                assert_eq!(lines[1]["type"], "run_guard");
                assert_eq!(lines[1]["requires"], serde_json::json!(["failure_held"]));
            }
            let events = read_all(dir.path()).unwrap();
            assert_eq!(
                latest_run_guard(&events),
                Some(&["failure_held".to_string()][..])
            );
        }

        #[test]
        fn a_failed_finish_with_an_open_deferral_writes_both_guards_in_order() {
            let dir = tempfile::tempdir().unwrap();
            let mut log = held_log(dir.path());
            log.append(EventPayload::RetryDeferred {
                node: "flaky".into(),
                after_attempt: 1,
                retry: 1,
                step: 0,
                binding: "b".repeat(64),
                delay_ms: 60_000,
                failure_kind: Some("agent".into()),
            })
            .unwrap();
            let before = len(dir.path());
            log.append(finished("check", "failed")).unwrap();
            let kinds: Vec<String> = added_by(dir.path(), before)
                .iter()
                .map(|v| v["type"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(
                kinds,
                ["node_finished", "deferred_retry_guard", "run_guard"]
            );
        }

        #[test]
        fn a_second_failed_finish_writes_no_second_guard() {
            let dir = tempfile::tempdir().unwrap();
            let mut log = held_log(dir.path());
            log.append(EventPayload::RunGuard {
                requires: vec!["deadline".into()],
            })
            .unwrap();
            log.append(finished("check", "failed")).unwrap();
            let before = len(dir.path());
            log.append(finished("check", "failed")).unwrap();
            let lines = added_by(dir.path(), before);
            // The run is guarded now, so the checkpoint carries the one guard
            // every guarded checkpoint carries, naming each feature once.
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert_eq!(
                lines[1]["requires"],
                serde_json::json!(["deadline", "failure_held"])
            );
        }

        #[test]
        fn a_succeeded_finish_writes_no_guard() {
            let dir = tempfile::tempdir().unwrap();
            let mut log = held_log(dir.path());
            let before = len(dir.path());
            log.append(finished("check", "succeeded")).unwrap();
            log.append(finished("other", "failed")).unwrap();
            let kinds: Vec<String> = added_by(dir.path(), before)
                .iter()
                .map(|v| v["type"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(kinds, ["node_finished", "node_finished"]);
        }
    }

    mod deferral_guard_log {
        use super::*;
        use std::collections::BTreeSet;

        fn deferred(node: &str) -> EventPayload {
            EventPayload::RetryDeferred {
                node: node.into(),
                after_attempt: 1,
                retry: 1,
                step: 0,
                binding: "b".repeat(64),
                delay_ms: 60_000,
                failure_kind: Some("agent".into()),
            }
        }

        fn finished(node: &str) -> EventPayload {
            EventPayload::node_finished(node, "succeeded", 0, String::new())
        }

        fn started(node: &str) -> EventPayload {
            serde_json::from_value(serde_json::json!({
                "type": "attempt_started", "node": node, "attempt": 1, "agent": "fake"
            }))
            .unwrap()
        }

        fn paused() -> EventPayload {
            crate::pause::engine_paused("x")
        }

        fn raw_lines(dir: &Path) -> Vec<serde_json::Value> {
            std::fs::read_to_string(dir.join("events.jsonl"))
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }

        fn kinds(dir: &Path) -> Vec<String> {
            raw_lines(dir)
                .iter()
                .map(|v| v["type"].as_str().unwrap().to_string())
                .collect()
        }

        /// Every checkpoint appended while a deferral is open is followed by
        /// the guard, written in the same append (one write of one buffer: the
        /// file grows by both lines at once); seqs stay dense.
        #[test]
        fn a_checkpoint_with_a_deferral_open_is_followed_by_its_guard() {
            let dir = tempfile::tempdir().unwrap();
            let mut log = EventLog::create(dir.path()).unwrap();
            log.append(deferred("flaky")).unwrap();
            let before = std::fs::metadata(dir.path().join("events.jsonl"))
                .unwrap()
                .len();
            let ev = log.append(finished("sibling")).unwrap();
            assert_eq!(ev.seq, 1, "the append returns the checkpoint");
            let bytes = std::fs::read(dir.path().join("events.jsonl")).unwrap();
            let added = std::str::from_utf8(&bytes[before as usize..]).unwrap();
            let pair: Vec<serde_json::Value> = added
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(pair.len(), 2, "both lines in one append: {added}");
            assert_eq!(pair[0]["type"], "node_finished");
            assert_eq!(pair[1]["type"], "deferred_retry_guard");
            assert_eq!(pair[1]["open"], serde_json::json!(["flaky"]));
            log.append(paused()).unwrap();
            assert_eq!(
                kinds(dir.path()),
                [
                    "retry_deferred",
                    "node_finished",
                    "deferred_retry_guard",
                    "run_paused",
                    "deferred_retry_guard"
                ]
            );
            let seqs: Vec<u64> = raw_lines(dir.path())
                .iter()
                .map(|v| v["seq"].as_u64().unwrap())
                .collect();
            assert_eq!(seqs, [0, 1, 2, 3, 4]);
            assert_eq!(log.peek_next_seq(), 5);
            let events = read_all(dir.path()).unwrap();
            assert_eq!(
                fold_open_deferrals(&events),
                BTreeSet::from(["flaky".to_string()])
            );
        }

        /// The deferral closes on the node's next attempt, on its own
        /// `node_finished` and on `run_aborted`; a checkpoint after that carries
        /// no guard. Other events and checkpoints leave it open.
        #[test]
        fn no_guard_once_every_deferral_closed() {
            let dir = tempfile::tempdir().unwrap();
            let mut log = EventLog::create(dir.path()).unwrap();
            log.append(deferred("a")).unwrap();
            log.append(deferred("b")).unwrap();
            log.append(started("a")).unwrap();
            log.append(finished("x")).unwrap();
            assert_eq!(
                raw_lines(dir.path()).last().unwrap()["open"],
                serde_json::json!(["b"])
            );
            // The deferred node's own `node_finished` closes it: nothing is
            // left open, so no guard follows.
            log.append(finished("b")).unwrap();
            assert_eq!(kinds(dir.path()).last().unwrap(), "node_finished");
            assert!(log.open_deferrals().is_empty());
            log.append(deferred("c")).unwrap();
            log.append(
                serde_json::from_value(serde_json::json!({
                    "type": "run_aborted", "reason": "stop"
                }))
                .unwrap(),
            )
            .unwrap();
            assert!(log.open_deferrals().is_empty());
            assert_eq!(kinds(dir.path()).last().unwrap(), "run_aborted");
        }

        /// A handle opened on a journal with an open deferral knows it, and one
        /// that another handle appended to catches up before its next append.
        #[test]
        fn open_and_foreign_appends_keep_the_set_in_step() {
            let dir = tempfile::tempdir().unwrap();
            let mut first = EventLog::create(dir.path()).unwrap();
            first.append(deferred("a")).unwrap();
            let mut reopened = EventLog::open(dir.path()).unwrap();
            assert_eq!(reopened.open_deferrals().len(), 1);
            // Another writer opens a second deferral and closes the first.
            first.append(deferred("b")).unwrap();
            first.append(started("a")).unwrap();
            reopened.append(paused()).unwrap();
            assert_eq!(
                raw_lines(dir.path()).last().unwrap()["open"],
                serde_json::json!(["b"])
            );
            assert_eq!(
                reopened.open_deferrals(),
                &BTreeSet::from(["b".to_string()])
            );
        }

        /// A writer that dies inside the two-line write leaves a torn tail: the
        /// strict read every resumer uses refuses the journal, while a
        /// read-only surface still reads everything before it.
        #[test]
        fn a_fault_inside_the_pair_leaves_a_torn_tail_the_strict_read_refuses() {
            let dir = tempfile::tempdir().unwrap();
            let mut log = EventLog::create(dir.path()).unwrap();
            log.append(deferred("flaky")).unwrap();
            // Cut inside the guard line: the checkpoint is whole, the guard is
            // not.
            log.fault_write_short = Some(10);
            assert!(log.append(finished("sibling")).is_err());
            assert_eq!(log.last_append(), AppendMark::Torn);
            let err = read_all(dir.path()).unwrap_err();
            assert!(!err.to_string().is_empty());
            assert!(EventLog::open(dir.path()).is_err(), "no writer continues");
            let lossy = read_all_lossy_tail(dir.path()).unwrap();
            assert_eq!(lossy.len(), 2, "the deferral and the checkpoint read");
            assert!(read_journal(dir.path()).is_ok());
            // A writer outside the drive forgives a torn tail but adds no
            // guard after it: written there, it would merge with the torn
            // line into one bad line in the middle of the journal.
            let before = std::fs::read(dir.path().join("events.jsonl")).unwrap();
            drop(EventLog::open_foreign(dir.path()).unwrap());
            let after = std::fs::read(dir.path().join("events.jsonl")).unwrap();
            assert_eq!(after, before, "nothing appended after the torn tail");
        }

        /// A review request and its `review_detail` go out in one write:
        /// the detail names the request's seq, and a fault that cuts the
        /// end of the write tears the detail with the request whole beside
        /// it in the same buffer, never a request written alone.
        #[test]
        fn a_request_and_its_detail_are_one_write() {
            let dir = tempfile::tempdir().unwrap();
            let mut log = EventLog::create(dir.path()).unwrap();
            let request = || -> EventPayload {
                serde_json::from_value(serde_json::json!({
                    "type": "review_requested", "node": "gate", "options": ["approve"]
                }))
                .unwrap()
            };
            let detail = |seq: u64| EventPayload::ReviewDetail {
                node: "gate".into(),
                request: seq,
                scope: None,
                show: Vec::new(),
                fields: Vec::new(),
                withheld: vec!["approve".into()],
                withheld_reason: None,
            };
            let first = log.append_pair(request(), |_, _| {}, detail).unwrap();
            let events = read_all(dir.path()).unwrap();
            assert_eq!(events.len(), 2);
            assert!(matches!(
                &events[1].payload,
                EventPayload::ReviewDetail { request, .. } if *request == first.seq
            ));
            assert_eq!(events[1].seq, first.seq + 1);
            log.fault_write_short = Some(5);
            assert!(log.append_pair(request(), |_, _| {}, detail).is_err());
            let lossy = read_all_lossy_tail(dir.path()).unwrap();
            assert_eq!(lossy.len(), 3, "the second request whole, its detail torn");
            // A torn detail is a torn last line like that of any single
            // append: the strict read every resumer uses refuses it.
            assert!(read_all(dir.path()).is_err());
        }

        /// A re-run that revives a waiting node closes its deferral in the
        /// event log exactly as in the run state: no guard follows a later
        /// checkpoint, and the run may finish (the debug assertion holds).
        #[test]
        fn a_revival_closes_the_deferral_like_the_run_state() {
            let dir = tempfile::tempdir().unwrap();
            let mut log = EventLog::create(dir.path()).unwrap();
            log.append(deferred("b")).unwrap();
            log.append(
                serde_json::from_value(serde_json::json!({
                    "type": "nodes_revived", "from_node": "a", "nodes": ["a", "b"]
                }))
                .unwrap(),
            )
            .unwrap();
            assert!(log.open_deferrals().is_empty());
            let events = read_all(dir.path()).unwrap();
            assert!(crate::state::RunState::fold(&events).deferred.is_empty());
            assert!(fold_open_deferrals(&events).is_empty());
            // A fresh handle folds the same from the file.
            let mut reopened = EventLog::open(dir.path()).unwrap();
            assert!(reopened.open_deferrals().is_empty());
            reopened.append(finished("a")).unwrap();
            assert_eq!(kinds(dir.path()).last().unwrap(), "node_finished");
            reopened
                .append(EventPayload::RunFinished {
                    outcome: "success".into(),
                })
                .unwrap();
            let bytes = std::fs::read(dir.path().join("events.jsonl")).unwrap();
            assert_eq!(survey(&bytes).deferrals(), DeferralGuardState::default());
        }

        /// A journal whose last checkpoint has a deferral open and no guard
        /// after it (a write cut between the two lines by a machine crash)
        /// gets the guard as soon as a writer opens it, before anything
        /// else; a second open adds none, and the stop path adds none.
        #[test]
        fn opening_a_journal_with_an_unguarded_checkpoint_adds_the_guard() {
            let dir = tempfile::tempdir().unwrap();
            let mut log = EventLog::create(dir.path()).unwrap();
            log.append(deferred("flaky")).unwrap();
            // Cut exactly after the checkpoint's newline.
            let line = serde_json::to_string(&Event {
                seq: 1,
                ts: 5,
                payload: finished("sibling"),
            })
            .unwrap();
            let path = dir.path().join("events.jsonl");
            let mut bytes = std::fs::read(&path).unwrap();
            bytes.extend_from_slice(line.as_bytes());
            bytes.push(b'\n');
            std::fs::write(&path, &bytes).unwrap();
            let bare = std::fs::read(&path).unwrap();
            assert_eq!(survey(&bare).deferrals().unguarded_checkpoint, Some(1));

            drop(EventLog::open_for_stop(dir.path()).unwrap());
            assert_eq!(kinds(dir.path()).last().unwrap(), "node_finished");

            let mut reopened = EventLog::open(dir.path()).unwrap();
            assert_eq!(
                kinds(dir.path()),
                ["retry_deferred", "node_finished", "deferred_retry_guard"]
            );
            assert_eq!(
                raw_lines(dir.path()).last().unwrap()["open"],
                serde_json::json!(["flaky"])
            );
            let fixed = std::fs::read(&path).unwrap();
            assert_eq!(survey(&fixed).deferrals().unguarded_checkpoint, None);
            drop(EventLog::open(dir.path()).unwrap());
            assert_eq!(kinds(dir.path()).len(), 3, "one guard");
            // The handle goes on with the seq after the guard.
            assert_eq!(reopened.append(paused()).unwrap().seq, 3);
        }

        /// Any record of the deferral family after the last checkpoint keeps
        /// an older apb off the run as a guard does (it knows none of them):
        /// such a journal is not reported unguarded, and opening it adds no
        /// guard.
        #[test]
        fn a_deferral_record_after_the_checkpoint_guards_it() {
            let dir = tempfile::tempdir().unwrap();
            let mut log = EventLog::create(dir.path()).unwrap();
            log.append(deferred("flaky")).unwrap();
            let path = dir.path().join("events.jsonl");
            let mut bytes = std::fs::read(&path).unwrap();
            for (seq, payload) in [
                (1, finished("sibling")),
                (
                    2,
                    EventPayload::DriveReleased {
                        wake_at_ms: 60_000,
                        nodes: vec!["flaky".into()],
                    },
                ),
            ] {
                let line = serde_json::to_string(&Event {
                    seq,
                    ts: 5,
                    payload,
                })
                .unwrap();
                bytes.extend_from_slice(line.as_bytes());
                bytes.push(b'\n');
            }
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(survey(&bytes).deferrals().unguarded_checkpoint, None);
            drop(EventLog::open(dir.path()).unwrap());
            assert_eq!(
                kinds(dir.path()),
                ["retry_deferred", "node_finished", "drive_released"]
            );
        }

        /// `run_finished` is never appended while a deferral is open.
        #[test]
        #[cfg(debug_assertions)]
        #[should_panic(expected = "never finishes with a deferred retry open")]
        fn run_finished_with_an_open_deferral_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let mut log = EventLog::create(dir.path()).unwrap();
            log.append(deferred("flaky")).unwrap();
            let _ = log.append(EventPayload::RunFinished {
                outcome: "success".into(),
            });
        }
    }
}
