//! Deserializable argument DTOs for the MCP tools (schemas via JsonSchema).
//! These are pure input types; the handler logic lives in the `server` module
//! and delegates to `crate::tools` / `profile_tools` / `advisory_tools`.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookIdArgs {
    pub id: String,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookStatsArgs {
    /// Only this playbook id; every playbook of the workspace when absent.
    #[serde(default)]
    pub playbook: Option<String>,
    /// Runs started at or after a date (2026-09-20) or a duration back from
    /// now (30d, 24h).
    #[serde(default)]
    pub since: Option<String>,
    /// Compare this version of `playbook` with the latest other version seen.
    #[serde(default)]
    pub compare: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookGetArgs {
    pub id: String,
    /// Playbook version (defaults to the latest).
    pub version: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
    /// "summary" (default) returns the compact interface without prompt
    /// bodies; "full" returns the complete authoring payload (yaml + full
    /// playbook + layout). Any other value falls back to summary.
    #[serde(default)]
    pub detail: Option<String>,
    /// true adds `estimate`: how long a run of this version takes and what
    /// it spends, from comparable past runs in this workspace. Read-only.
    #[serde(default)]
    pub estimate: Option<bool>,
    /// Definition scope: "project" (default) or "global".
    #[serde(default)]
    pub scope: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct PlaybookListArgs {
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
    /// Definition scope: "project" (default) or "global".
    #[serde(default)]
    pub scope: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookValidateArgs {
    pub id: String,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
    /// Definition scope: "project" (default) or "global".
    #[serde(default)]
    pub scope: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookUpdateArgs {
    pub id: String,
    pub yaml: String,
    /// Definition scope: "project" (default) or "global".
    #[serde(default)]
    pub scope: Option<String>,
    /// Files to write over the base version's scripts, the others are kept.
    #[serde(default)]
    pub scripts: Option<Vec<ScriptArg>>,
    /// Paths of the base version's scripts to delete.
    #[serde(default)]
    pub remove_scripts: Option<Vec<String>>,
}

/// One script of `playbook_update`'s `scripts`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScriptArg {
    /// Relative to the version's scripts/ directory: check.sh is the file a
    /// node names scripts/check.sh.
    pub path: String,
    /// The file's text (UTF-8).
    pub content: String,
    /// Whether the file is executable; absent means false.
    #[serde(default)]
    pub executable: Option<bool>,
}

/// An argument with only an optional workspace - for read tools without any
/// other parameters (playbook_list, runs_list).
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct WorkspaceArg {
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunsListArgs {
    #[serde(default)]
    pub workspace: Option<String>,
    /// Only the runs of this playbook id.
    #[serde(default)]
    pub playbook: Option<String>,
    /// `project` or `global`: where the run's playbook came from.
    #[serde(default)]
    pub scope: Option<String>,
    /// Search terms `name=value` over the params the run's playbook marks
    /// `search: true`, all of which must match (at most 8).
    #[serde(default)]
    pub fields: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookRunArgs {
    /// Playbook identifier.
    pub id: String,
    /// Playbook version (defaults to the latest).
    pub version: Option<String>,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    /// Free-form instruction for nodes that expect one.
    pub instruction: Option<String>,
    /// supervise: "self" - start it in the background under the calling
    /// session's supervision (without waiting for completion) and return a
    /// token for the supervisor tools.
    pub supervise: Option<String>,
    /// background: true - start the run in the background (autonomous) and
    /// return the run_id immediately, without waiting for completion. For
    /// clients with a short tool-call timeout; poll status via
    /// run_status/run_events.
    #[serde(default)]
    pub background: Option<bool>,
    /// acknowledge_untrusted: true - the user's confirmation to run a
    /// playbook with an unapproved digest (spec 9). Trust only; consent to
    /// irreversible effects is `confirm_irreversible`. Pass it only after
    /// asking the person. Without it an untrusted playbook is refused.
    #[serde(default)]
    pub acknowledge_untrusted: Option<bool>,
    /// confirm_irreversible - the person's consent to a playbook whose
    /// effects include irreversible (push, merge, deploy, publish; 0.24.0,
    /// recorded in the run manifest). Pass the `consent_nonce` of the refusal
    /// you showed the person; a playbook that changed since then is refused
    /// again with a new nonce. A bare `true` is accepted for one release with
    /// a deprecation note.
    #[serde(default)]
    pub confirm_irreversible: Option<ConfirmIrreversibleArg>,
    /// Definition scope: "project" (default) or "global". A global playbook
    /// runs in the current project (spec 5.1).
    #[serde(default)]
    pub scope: Option<String>,
    /// Run id to continue as a fresh run (issue #42 finding 10). Links the new
    /// run to the predecessor in runs_list/run_status.
    #[serde(default)]
    pub continued_from: Option<String>,
    /// The run's working tree: a directory (absolute, or relative to the
    /// project) that agent and script nodes run in and whose busy lock the
    /// run takes, so runs over different git worktrees do not wait on each
    /// other. Overrides the playbook's `worktree`. Omit to let the playbook
    /// decide (the project root when it declares none).
    #[serde(default)]
    pub worktree: Option<String>,
    // --- host execution mode (0.23.0) ---
    /// "host" or "cli" (default "cli"). Pass "host" ONLY when the person
    /// asked for mono, host or single-agent mode, or for the run to use your
    /// own subagents: apb then spawns no agent CLI, and every agent step
    /// becomes a host task YOU execute in this session with your own
    /// subagent tool, never through an agent CLI (see run_wait and
    /// run_task_submit).
    /// A host-mode run always starts in the background.
    #[serde(default)]
    pub execution: Option<String>,
    // --- end host execution mode ---
    /// The run's budget: a token and/or dollar limit and what happens
    /// before a node with no estimate; each field overrides the playbook's
    /// `budget:` block. A start refused with budget_needs_decision is
    /// started again with on_no_estimate set to the person's answer.
    #[serde(default)]
    pub budget: Option<BudgetArg>,
    /// Remember the given params and instruction for this playbook in this
    /// project, for the next start that passes none. Applied once the start
    /// succeeded. Secret params, params named like a credential and
    /// credential-shaped values are never stored; the answer lists what was
    /// (`remembered`) and was not (`not_remembered`).
    #[serde(default)]
    pub remember: Option<bool>,
    /// Tell the person about this run's transitions (a review or a question
    /// waiting, a pause they did not make, the end) through a connector:
    /// true uses the machine's notify target, false turns notifications off
    /// for this run, an object sets `on` (review, question, paused,
    /// finished, host_task, supervisor), `finished` (the outcomes the
    /// end-of-run notice covers: succeeded, needs_look, failed, aborted)
    /// and/or `target`. Pass it only when the person asked. A
    /// target that cannot carry notifications or is not approved refuses
    /// the start (notify_unavailable).
    #[serde(default)]
    pub notify: Option<crate::tools::notify::NotifyArg>,
    /// confirm_launch - a person's confirmation of this launch when the
    /// playbook asks before an agent launches it (`agent_launch: ask`).
    /// Pass the `launch_nonce` of the refusal you showed the person, with
    /// its `launch_version` and `launch_choice`; never pass it without
    /// asking. A `deny` playbook is launched only by a person (the
    /// dashboard or a terminal), and a run step cannot confirm at all.
    #[serde(default)]
    pub confirm_launch: Option<String>,
    /// launch_version - the version the launch refusal named, passed back
    /// with confirm_launch.
    #[serde(default)]
    pub launch_version: Option<String>,
    /// launch_choice - how the refusal chose that version (`candidate`,
    /// `current` or `explicit`), passed back with confirm_launch.
    #[serde(default)]
    pub launch_choice: Option<String>,
    /// unattended - run with no person watching (a CI job): every wait the
    /// playbook gives no unattended outcome (a review without `unattended:
    /// { decide }`, a publish, a question without a default) fails the run
    /// at once with `hitl_required`, and a budget pause fails it with
    /// `budget_exhausted`. It grants nothing: trust, the irreversible
    /// consent and the launch policy are asked as for any start. It does
    /// not combine with execution "host" or supervise "self" (refused with
    /// unattended_unsupported before the run exists), and the run gets no
    /// host fallback. Pass it only when the person asked for an
    /// unattended run; each next action's `unattended` says what the mode
    /// does at that wait.
    #[serde(default)]
    pub unattended: Option<bool>,
    /// external_data - true when the run processes data from outside the
    /// operator (a third party's documents, messages or records): apb keeps
    /// everything the run produces in its run directory and nothing for
    /// learning (no remembered input applied or stored, no node cache
    /// write, no known problems, corrections, candidates or history). Fixed
    /// for the run's lifetime; a child or a successor of such a run has it
    /// too. Refused with external_data_remember_refused together with
    /// remember: true, and with external_data_immutable when it is false
    /// for a successor of a flagged run.
    #[serde(default)]
    pub external_data: Option<bool>,
    /// deadline - end the run aborted (deadline_exceeded) once it has run
    /// this long (a duration such as `45m`), the time a person paused it
    /// left out; overrides the playbook's `deadline:`. Refused with
    /// deadline_invalid when it is not a duration greater than zero.
    #[serde(default)]
    pub deadline: Option<String>,
    /// start_key - pass the scheduler's or event's id so a repeat answers
    /// the run already started (already_started: true) instead of starting
    /// another; another request under the key is refused
    /// start_key_conflict. Kept 7 days, never stored in clear.
    #[serde(default)]
    pub start_key: Option<String>,
    /// start_key_reuse - with start_key: start a new run under a key whose
    /// run failed or was aborted (a person's decision).
    #[serde(default)]
    pub start_key_reuse: Option<bool>,
}

/// A run's budget argument. A predictive stop, not a security control: the
/// run pauses before a node whose median spend from comparable runs no
/// longer fits.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, JsonSchema)]
pub struct BudgetArg {
    /// Input plus output tokens over the run's agent attempts.
    #[serde(default)]
    pub tokens: Option<u64>,
    /// Reported cost in US dollars.
    #[serde(default)]
    pub usd: Option<f64>,
    /// ask (default), pause or continue: what the run does before a node
    /// it cannot estimate.
    #[serde(default)]
    pub on_no_estimate: Option<String>,
}

impl BudgetArg {
    /// The engine request, or the `invalid_budget` refusal.
    pub fn request(
        arg: Option<&Self>,
    ) -> Result<Option<apb_core::budget::BudgetRequest>, serde_json::Value> {
        match arg {
            None => Ok(None),
            Some(a) => {
                crate::tools::budget::start_request(a.tokens, a.usd, a.on_no_estimate.as_deref())
            }
        }
    }
}

/// A resume's budget change: raise or set a limit, change on_no_estimate,
/// or let the node the budget paused before run once over it.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct BudgetResumeArg {
    /// Tokens added to the token limit in force.
    #[serde(default)]
    pub raise_tokens: Option<u64>,
    /// Dollars added to the dollar limit in force.
    #[serde(default)]
    pub raise_usd: Option<f64>,
    /// A new token limit.
    #[serde(default)]
    pub tokens: Option<u64>,
    /// A new dollar limit.
    #[serde(default)]
    pub usd: Option<f64>,
    /// ask, pause or continue.
    #[serde(default)]
    pub on_no_estimate: Option<String>,
    /// Let the paused node run once over the budget.
    #[serde(default)]
    pub once: bool,
}

impl BudgetResumeArg {
    /// The engine request, or the `invalid_budget` refusal.
    pub fn request(
        arg: Option<&Self>,
    ) -> Result<Option<apb_engine::budget::BudgetResume>, serde_json::Value> {
        match arg {
            None => Ok(None),
            Some(a) => crate::tools::budget::resume_request(crate::tools::budget::ResumeArgs {
                raise_tokens: a.raise_tokens,
                raise_usd: a.raise_usd,
                tokens: a.tokens,
                usd: a.usd,
                on_no_estimate: a.on_no_estimate.as_deref(),
                once: a.once,
            }),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookWriteArgs {
    pub id: String,
    pub yaml: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TrustListArgs {
    /// Only approvals of this kind: `playbook`, `profile_bundle`,
    /// `connector` or `connector_account`.
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TrustRevokeArgs {
    /// A digest (`sha256:...`, exactly that approval) or an id (every
    /// approval recorded under it, e.g. every version of a playbook).
    pub target: String,
    /// With an id: only approvals of this kind (`playbook`, `profile_bundle`,
    /// `connector`, `connector_account`).
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TrashRestoreArgs {
    /// A trash entry name (`<id>-<deleted_at_ms>`, from playbook_trash_list)
    /// or a playbook id, which restores that id's latest deletion.
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunRefArgs {
    pub run_id: String,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunReportArgs {
    pub run_id: String,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
    /// Gone: the page is written by `run_report_html`. Not offered in the
    /// schema; a host that still sends it is told where the page went.
    #[serde(default)]
    #[schemars(skip)]
    pub format: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunNotifyArgs {
    pub run_id: String,
    /// true: notify through the run's current target or the machine's;
    /// false: stop notifying; `{ on: [...], finished: [...] }` keeps only
    /// these transitions and end-of-run outcomes (a field left out keeps the
    /// run's). Never a target: a person changes that.
    pub notify: crate::tools::notify::NotifyChangeArg,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunPauseArgs {
    pub run_id: String,
    /// `drain` (default): no new node starts, running nodes finish, then the
    /// run is paused. `now`: running nodes are interrupted (SIGTERM, a grace
    /// period, SIGKILL) and run again on resume; no attempt counts as failed.
    #[serde(default)]
    pub mode: Option<String>,
    /// Why the run is paused; shown by every status surface.
    #[serde(default)]
    pub reason: Option<String>,
    /// Resume on its own at this time: an RFC 3339 timestamp
    /// (`2026-10-16T08:00:00Z`) or a duration from now (`90m`, `2h`).
    #[serde(default)]
    pub until: Option<String>,
    /// Keep the workdir busy lock while paused so no other run can touch the
    /// tree (default false: the lock is released).
    #[serde(default)]
    pub keep_lock: bool,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunIntentResolveArgs {
    pub run_id: String,
    /// The send intent id (`si-...`), as the run outcome's gap names it.
    pub intent: String,
    /// The person's answer: true when the send did go out, false when it
    /// did not.
    pub sent: bool,
    /// What the person checked, kept with the decision.
    #[serde(default)]
    pub note: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunWaitArgs {
    pub run_id: String,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
    /// How many milliseconds to block at most (default 50000, max 1800000).
    /// Pass the largest value your host's tool-call timeout allows: each
    /// return costs a model turn.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Keep each pending task's `prompt` and `role_prompt` text inline
    /// (default true). Pass false when your subagents read files: each task
    /// carries `prompt_path` and `role_path` either way.
    #[serde(default)]
    pub inline_prompt: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProgressReportArgs {
    pub run_id: String,
    /// Iterations completed in the current cycle group.
    pub done: u64,
    /// Total iterations planned for the current cycle group.
    pub total: u64,
    /// Optional human label shown next to the bar, e.g. "chapter 3 of 14".
    #[serde(default)]
    pub label: Option<String>,
    /// The node id this report belongs to. An executing agent should pass its
    /// own, which it has in APB_NODE_ID; omitting it keeps the old
    /// best-effort attribution to whatever node the drive is currently
    /// holding.
    #[serde(default)]
    pub node: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunEventsArgs {
    pub run_id: String,
    /// Return events starting from this seq (inclusive).
    pub from_seq: Option<u64>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunResultsArgs {
    pub run_id: String,
    /// Only this node's rows.
    #[serde(default)]
    pub node: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunResultReadArgs {
    pub run_id: String,
    /// `r:<snapshot_id>/<entry>`, optionally `#[a,b)` (bytes, at most 64 KiB).
    pub r#ref: String,
    /// Start of the window in bytes of the served text (default 0); ignored
    /// when `ref` has a range.
    #[serde(default)]
    pub offset: Option<u64>,
    /// Window length in bytes, at most 64 KiB (the default).
    #[serde(default)]
    pub limit: Option<u64>,
    /// Add the live comparison word of a workspace file.
    #[serde(default)]
    pub compare_live: Option<bool>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunEvidenceReadArgs {
    /// The evidence session the step's prompt names (APB_EVIDENCE_SESSION).
    pub session: String,
    /// outline | children | read | page | search.
    pub op: String,
    /// read: the record reference (`r:<snapshot_id>/<entry>`, or
    /// `r:<snapshot_id>/<entry>@<record id>` for a package record).
    #[serde(default, rename = "ref")]
    pub r#ref: Option<String>,
    /// read: a character span `[from, to]` of the record instead of all of
    /// it (a span is not a full read).
    #[serde(default)]
    pub span: Option<[u64; 2]>,
    /// children, page: the view; search: only this view.
    #[serde(default)]
    pub view: Option<String>,
    /// children, page: the first record index (default 0).
    #[serde(default)]
    pub from: Option<u64>,
    /// children, page: how many records (at most 200).
    #[serde(default)]
    pub count: Option<u64>,
    /// search: the phrase to find.
    #[serde(default)]
    pub phrase: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunRetroContextArgs {
    pub run_id: String,
    /// Compare with the median of this many earlier finished runs of the same
    /// playbook version (default 10, at most 100, 0 for no comparison).
    #[serde(default)]
    pub compare_last: Option<usize>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunResumeArgs {
    pub run_id: String,
    /// Node to resume from (determined automatically by default).
    pub from_node: Option<String>,
    /// retry_now - start a deferred retry now instead of at its due time
    /// (a `retry_now` next action). On a run a live driver holds the retry
    /// starts at once and nothing else happens; a released or paused run is
    /// resumed with the retry due. Refused with no_deferred_retry when
    /// nothing waits to retry. Not with from_node.
    #[serde(default)]
    pub retry_now: bool,
    /// node - with retry_now: only this node's waiting retry (default:
    /// every waiting retry of the run). Refused with node_without_retry_now
    /// without retry_now.
    #[serde(default)]
    pub node: Option<String>,
    /// Continue despite environment drift: an agent executable recorded in the
    /// run manifest changed on disk since the run started. By default resume
    /// refuses this and returns the drift error inline; set true to override
    /// (the accepted drift is recorded as an event in the run log).
    #[serde(default)]
    pub allow_environment_drift: bool,
    /// Resume a run whose playbook snapshot (YAML plus scripts) is not an
    /// approved digest. Pass true only after confirming with the user, as for
    /// `playbook_run`.
    #[serde(default)]
    pub acknowledge_untrusted: Option<bool>,
    /// The person's consent to the run's irreversible effects, needed once
    /// for a run that has no valid consent recorded (one started by an
    /// older apb): the refusal's `consent_nonce`, or (deprecated) `true`.
    #[serde(default)]
    pub confirm_irreversible: Option<ConfirmIrreversibleArg>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
    /// The budget change a run its budget paused needs to continue (a plain
    /// resume of it is refused with budget_paused); ask the person first.
    #[serde(default)]
    pub budget: Option<BudgetResumeArg>,
    /// The person's confirmation of `budget`: the `budget_nonce` of the
    /// `budget_change_requires_confirmation` refusal they were shown.
    #[serde(default)]
    pub confirm_budget: Option<String>,
    /// confirm_launch - a person's confirmation of this launch when the
    /// playbook asks before an agent launches it (`agent_launch: ask`).
    /// Pass the `launch_nonce` of the refusal you showed the person, with
    /// its `launch_version` and `launch_choice`; never pass it without
    /// asking. A `deny` playbook is launched only by a person (the
    /// dashboard or a terminal), and a run step cannot confirm at all.
    #[serde(default)]
    pub confirm_launch: Option<String>,
    /// launch_version - the version the launch refusal named, passed back
    /// with confirm_launch.
    #[serde(default)]
    pub launch_version: Option<String>,
    /// launch_choice - how the refusal chose that version (`candidate`,
    /// `current` or `explicit`), passed back with confirm_launch.
    #[serde(default)]
    pub launch_choice: Option<String>,
    /// external_data - checked only: the value the run was started with.
    /// A different value is refused with external_data_immutable; the flag
    /// never changes after the start.
    #[serde(default)]
    pub external_data: Option<bool>,
    /// deadline - give the run this much more time on its deadline clock (a
    /// duration such as `30m`); ask the person first. A run past its
    /// deadline is refused deadline_passed without it.
    #[serde(default)]
    pub deadline: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReviewDecideArgs {
    pub run_id: String,
    /// Identifier of the human_review or publish node.
    pub node: String,
    pub decision: String,
    #[serde(default)]
    pub note: String,
    /// Publish gates only: the nonce of the plan the person saw
    /// (`pending_review.publish.nonce`). Required for `publish`; pass it
    /// only after the person was shown that exact plan.
    #[serde(default)]
    pub nonce: Option<String>,
    /// The journal seq of the request this answers: a next action's
    /// `arguments.request`. Required for a gate that uses `fields`, `show`
    /// or `max_scope` and for a list pilot gate; one that names none, or a
    /// request the gate replaced or withdrew, is refused `decide_again`,
    /// which means: read the gate's request again and decide on it. When
    /// given on any gate, a request a later round replaced is refused as a
    /// conflict, and so is one that already has an answer.
    #[serde(default)]
    pub request: Option<u64>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
    /// A gate with `fields` only: the values the person gave, by field name;
    /// leave a field out to keep its default (`pending_review.fields[].default`).
    #[serde(default)]
    pub fields: BTreeMap<String, serde_json::Value>,
}

/// Answers a pending interactive question on a run (spec
/// 2026-07-20-interactive-nodes). Exactly one of `run_id`/`token` identifies
/// the run: `run_id` is the plain/operator path (`answered_by: "human"`),
/// `token` is the supervisor-session path (`answered_by: "supervisor"`) -
/// `crate::server::capability_for_tool` maps this tool to the `observe`
/// capability. `node` should normally be omitted (there is usually exactly
/// one pending question) or copied verbatim from `run_status`'s
/// `pending_question.node`: an explicit `node` is not checked against the
/// pending channel, so a typo'd name silently appends an orphaned answer
/// instead of erroring.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunAnswerArgs {
    /// Run to answer (human/operator path). Provide this OR `token`.
    #[serde(default)]
    pub run_id: Option<String>,
    /// Supervisor session token (supervisor path). Provide this OR `run_id`.
    #[serde(default)]
    pub token: Option<String>,
    /// The interactive node; omit when exactly one question is pending.
    #[serde(default)]
    pub node: Option<String>,
    pub answer: String,
    /// The journal seq of the request this answers: a next action's
    /// `arguments.request`. When given, a request a later round replaced is
    /// refused as a conflict, and so is one that already has an answer.
    #[serde(default)]
    pub request: Option<u64>,
    /// workspace_id of another workspace (spec 7). Only meaningful with
    /// `run_id`; the supervisor-token path resolves its own run and ignores
    /// this. None - the current workspace.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SupervisorWaitArgs {
    /// Supervisor session token, issued on start with supervise: "self".
    pub token: String,
    /// Return wakes starting from this seq (excluding ones already seen):
    /// pass the previous answer's `next_after_seq`.
    pub after_seq: Option<u64>,
    /// How many milliseconds to block for the next wake
    /// (default 50000, max 1800000). Longer is cheaper: each return is a
    /// model turn.
    pub timeout_ms: Option<u64>,
    /// Keep each pending host task's `prompt` and `role_prompt` text inline
    /// (default true). Pass false when your subagents read files: each task
    /// carries `prompt_path` and `role_path` either way.
    #[serde(default)]
    pub inline_prompt: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SupervisorInspectArgs {
    pub token: String,
    /// Keep the long texts inside `events` verbatim. Off by default: they are
    /// the node outputs and wake details already present in `outputs`,
    /// `context` and `wakes`.
    #[serde(default)]
    pub full_events: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SupervisorRunRefArgs {
    pub token: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SupervisorRetryArgs {
    pub token: String,
    pub node: String,
    /// Substitute prompt for the retry attempt (defaults to the original).
    pub prompt_override: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SupervisorContinueArgs {
    pub token: String,
    /// Node to resume the run from, skipping the failed node.
    pub node: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SupervisorContextArgs {
    pub token: String,
    pub note: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SupervisorInterruptArgs {
    pub token: String,
    /// Why the running attempt is being interrupted, recorded verbatim in the
    /// journaled `attempt_interrupted` event. Defaults to a generic reason.
    #[serde(default)]
    pub reason: Option<String>,
    /// The node whose running attempt to interrupt. Omit to interrupt EVERY
    /// attempt currently running in the run (the historical broadcast).
    #[serde(default)]
    pub node: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SupervisorReportArgs {
    pub token: String,
    pub text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SupervisorPatchArgs {
    pub token: String,
    /// Full YAML of the patched playbook (will become the patch version).
    pub yaml: String,
    /// Classification of the fix: `improvement` or `workaround` (see 10.5).
    /// A `next_runs` patch must be an `improvement`.
    pub classification: String,
    /// Node the run will resume from after the migration. Required for
    /// `scope: current_run`, ignored for `next_runs`.
    #[serde(default)]
    pub continue_from: Option<String>,
    /// `current_run` (default): migrate this run onto the patch.
    /// `next_runs`: a forward patch for later runs; may change nodes that
    /// already ran, this run keeps its version, and the patch becomes the
    /// playbook's candidate, tried by the next runs before it is promoted.
    #[serde(default)]
    pub scope: Option<String>,
    /// `next_runs`: why the patch improves the playbook (kept in the
    /// version's provenance).
    #[serde(default)]
    pub rationale: Option<String>,
    /// `next_runs`: what the rationale rests on, one entry each: journal
    /// seqs, node ids, durations.
    #[serde(default)]
    pub evidence: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SupervisorRebindArgs {
    pub token: String,
    /// Node whose executor profile should be rebound. Must be a profile-bound
    /// node (agent_task or finish-with-prompt).
    pub node: String,
    /// Name of the new profile to bind the node to.
    pub profile: String,
    /// Scope of the new profile: "project", "global", or "auto" (default). Auto
    /// resolves it the same way a node profile reference does - the run's origin
    /// first, then global.
    #[serde(default)]
    pub scope: Option<String>,
    /// Acknowledge an untrusted profile bundle, mirroring run start. Required
    /// (after user confirmation) when the new bundle is not approved; otherwise
    /// the rebind is refused with `untrusted_profile_requires_acknowledge`.
    #[serde(default)]
    pub acknowledge_untrusted: bool,
    /// Optional note recorded verbatim in the journaled `profile_rebound` event.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookCatalogArgs {
    /// Catalog revision known to the client. If it matches the current one,
    /// the body is not returned (response `{ unchanged: true }`).
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
    /// The task in one sentence (optional). Only when the machine enabled
    /// decision-model catalog ranking: adds an advisory `ranked` list,
    /// `needs_playbook_p` and `covered_by`; otherwise ignored.
    #[serde(default)]
    pub query: Option<String>,
    /// Add `fit` to each entry that is not shadowed: whether it can run in
    /// this project (ready, compatible, setup items, trusted,
    /// needs_consent). Not part of the revision.
    #[serde(default)]
    pub fit: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookCaptureArgs {
    /// Synopsis of the action: title, steps, params, trigger. Free-form
    /// structure; secret values must not be put here (spec 8.3).
    pub synopsis: serde_json::Value,
    /// Scope chosen by the user: "project" or "global" (not a
    /// recommendation).
    pub selected_scope: String,
    /// YAML of the new playbook (v1 - the agent writes it itself via
    /// playbook_howto).
    pub yaml: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SuggestionDismissArgs {
    /// English kebab-slug identifying the suggestion, lowercase [a-z0-9-]
    /// starting with a letter or digit, at most 64 chars (anything else is
    /// rejected: the record has to stay addressable by CLI and dashboard). A
    /// stable record id, not the matching key: matching is done by the
    /// synopsis below.
    pub pattern: String,
    /// Legacy hard-TTL override in days; defaults to 90. Applies to a hard
    /// dismissal only.
    #[serde(default)]
    pub ttl_days: Option<u64>,
    /// "soft" for "not now" (the snooze escalates with every repeat) or
    /// "hard" for an explicit never-again. Absent means hard, so an old-style
    /// call keeps its old meaning.
    #[serde(default)]
    pub kind: Option<String>,
    /// One English sentence describing the action that was offered. Strongly
    /// recommended: this is what a future session compares a candidate action
    /// against, by meaning. Never put secret values here.
    #[serde(default)]
    pub synopsis: String,
    /// "project" (default) or "global". Use global only when the user's own
    /// wording says everywhere.
    #[serde(default)]
    pub scope: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookTrialArgs {
    pub id: String,
    pub version: Option<String>,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    /// Free-form instruction for nodes that expect one, exactly like
    /// `playbook_run`'s `instruction` (rendered as `{{run.instruction}}`).
    #[serde(default)]
    pub instruction: Option<String>,
    /// Definition scope: "project" (default) or "global".
    #[serde(default)]
    pub scope: Option<String>,
    /// confirm_launch - a person's confirmation of this launch when the
    /// playbook asks before an agent launches it (`agent_launch: ask`).
    /// Pass the `launch_nonce` of the refusal you showed the person, with
    /// its `launch_version` and `launch_choice`; never pass it without
    /// asking. A `deny` playbook is launched only by a person (the
    /// dashboard or a terminal), and a run step cannot confirm at all.
    #[serde(default)]
    pub confirm_launch: Option<String>,
    /// launch_version - the version the launch refusal named, passed back
    /// with confirm_launch.
    #[serde(default)]
    pub launch_version: Option<String>,
    /// launch_choice - how the refusal chose that version (`candidate`,
    /// `current` or `explicit`), passed back with confirm_launch.
    #[serde(default)]
    pub launch_choice: Option<String>,
    /// external_data - true when the run processes data from outside the
    /// operator and keeps nothing for learning (see playbook_run).
    #[serde(default)]
    pub external_data: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookApproveArgs {
    pub id: String,
    pub version: Option<String>,
    /// Definition scope: "project" (default) or "global".
    #[serde(default)]
    pub scope: Option<String>,
    /// The exact trust digest being approved. A version an import or an
    /// update wrote with scripts is a person's to approve
    /// (`script_approval_needs_a_person` names the command), unless the
    /// machine lets agents approve scripts; then this digest is required
    /// (the refusal `digest_required` names it and lists the scripts to
    /// show the user first). A digest that is not the version's content now
    /// is refused with `digest_mismatch`.
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookMemoryArgs {
    pub id: String,
    /// Definition scope: "project" (default) or "global".
    #[serde(default)]
    pub scope: Option<String>,
    /// "get" (default), "set" or "clear".
    #[serde(default)]
    pub action: Option<String>,
    /// set: param values to remember (merged into what is stored).
    #[serde(default)]
    pub params: Option<BTreeMap<String, String>>,
    /// set: the instruction to remember; an empty string clears it on
    /// purpose (no fallback to a legacy draft).
    #[serde(default)]
    pub instruction: Option<String>,
    /// clear: "all" (default), "params" or "instruction".
    #[serde(default)]
    pub what: Option<String>,
    /// get only: workspace_id of another workspace whose memory to read.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookMakeGlobalArgs {
    /// The project playbook to make available in every project.
    pub id: String,
    /// What happens to the project copy: "trash" (moved to the project
    /// trash, restorable), "retire" (kept, retired, so the global one wins)
    /// or "keep" (both stay, the project copy with its remembered input;
    /// the catalog marks the pair ambiguous while both are active and
    /// trusted, else the global one shadows it).
    /// Required unless dry_run.
    #[serde(default)]
    pub variant: Option<String>,
    /// Also copy project profiles the playbook binds to the global scope
    /// (refused for a profile with project skills).
    #[serde(default)]
    pub move_profiles: bool,
    /// Only report the plan: blockers, actions and warnings. Changes nothing.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileListArgs {
    #[serde(default)]
    pub workspace: Option<String>,
}

/// The arguments of `skills_list`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SkillsListArgs {
    /// The scope of the profile the skills are for: "project" (default:
    /// project skills, then global ones) or "global" (global skills only).
    #[serde(default)]
    pub scope: Option<String>,
    /// workspace_id of another workspace. None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
    /// Words describing the role (its name, what it does): ranks the skills
    /// by how well their names and descriptions match, best fit first (a
    /// project skill before a global one of equal fit).
    #[serde(default)]
    pub query: Option<String>,
    /// The most skills to return: default 20, at most 50.
    #[serde(default)]
    pub limit: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileGetArgs {
    pub name: String,
    /// Scope: "project" (default) or "global".
    #[serde(default = "default_project_scope")]
    pub scope: String,
}

fn default_project_scope() -> String {
    "project".to_string()
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AgentsDetectArgs {
    /// Ignore the cache and probe agents again.
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetupPlanArgs {
    /// Also plan this project's standing playbook instruction
    /// (CLAUDE.md and AGENTS.md). Default false.
    #[serde(default)]
    pub project: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AdoptReportArgs {
    /// A specific playbook; None - every project and global playbook.
    #[serde(default)]
    pub id: Option<String>,
    /// "project" or "global": only that scope (with `id`: the definition's
    /// scope, default project).
    #[serde(default)]
    pub scope: Option<String>,
    /// workspace_id of another workspace to assess in. None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

/// One declared subscription (for subscriptions_set).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SubscriptionArg {
    pub agent: String,
    #[serde(default)]
    pub plan: Option<String>,
    /// "full" | "partial" | "unknown" (default unknown).
    #[serde(default)]
    pub coverage: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SubscriptionsSetArgs {
    #[serde(default)]
    pub subscriptions: Vec<SubscriptionArg>,
    /// The user declined the survey - do not offer it again.
    #[serde(default)]
    pub declined: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileFallbackInput {
    pub agent: String,
    pub model: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileWriteArgs {
    pub name: String,
    #[serde(default = "default_project_scope")]
    pub scope: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub soul_md: String,
    /// The skills APB binds and snapshots for the role, by name. Empty binds
    /// NO skills (on a node without isolation a claude executor still loads
    /// the project's own .claude/skills; an isolated node sees only the
    /// profile's skills). Choose the few the role needs (typically 1 to 4)
    /// from skills_list or the skill_candidates of an earlier answer. Each
    /// name must exist in APB's skill directories (the project's
    /// .agents/skills or its skills_dir, the global ~/.agents/skills); do
    /// not guess names from your own session's skill list. Zero is valid
    /// with no_skills_reason.
    #[serde(default)]
    pub skills: Vec<String>,
    /// One sentence why this role needs no skills, when `skills` is empty
    /// while skills are available, a skills directory cannot be listed, or
    /// an update would drop the skills the profile grants. Not stored.
    #[serde(default)]
    pub no_skills_reason: Option<String>,
    pub agent: String,
    pub model: String,
    #[serde(default)]
    pub fallbacks: Vec<ProfileFallbackInput>,
    /// SOUL requirement: "any" (default) or "native_required".
    #[serde(default)]
    pub soul: Option<String>,
    /// For updating an existing profile - its current profile_digest
    /// (optimistic concurrency). Absence means creating a new one.
    #[serde(default)]
    pub expected_digest: Option<String>,
    /// Agent environment: "minimal" (the default: apb's own settings, no user
    /// plugins, MCP servers, skills or CLAUDE.md; the project's own ones and
    /// the profile's skills still load) or "full" (the operator's whole
    /// personal setup, for a profile that depends on a user-scope plugin,
    /// skill or MCP server). Absent: an update keeps the stored value.
    #[serde(default)]
    pub environment: Option<String>,
    /// Deprecated spelling of `environment`: true = minimal, false = full.
    #[serde(default)]
    pub hermetic: Option<bool>,
    /// ZCode permission mode for the profile's zcode steps in a run that grants
    /// autonomy: "yolo" (default: files, shell, network) or "edit" (file edits
    /// only, no shell commands). Absent: an update keeps the stored value.
    #[serde(default)]
    pub zcode_mode: Option<String>,
    /// Which of the operator's environment variables the agent process
    /// inherits. Absent: an update keeps the stored value.
    #[serde(default)]
    pub process_env: Option<ProcessEnvInput>,
}

/// A profile's `process_env`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProcessEnvInput {
    /// "inherit" (the whole environment, the default) or "allowlist" (only
    /// a base set, the agent CLI's own variables and `allow`). Absent with a
    /// non-empty `allow` means "allowlist".
    #[serde(default)]
    pub policy: Option<String>,
    /// Variable names added under "allowlist": exact names or a prefix with
    /// one trailing `*` (`NPM_CONFIG_*`). Names only, never values.
    #[serde(default)]
    pub allow: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileMoveArgs {
    pub name: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileDeleteArgs {
    pub name: String,
    #[serde(default = "default_project_scope")]
    pub scope: String,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookPrepareRunArgs {
    pub id: String,
    pub version: Option<String>,
    /// workspace_id of the target workspace (required - a contract for
    /// another workspace).
    pub workspace: String,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookExecutePlanArgs {
    /// Signed plan_token from playbook_prepare_run.
    pub plan_token: String,
    /// The user's confirmation to run an unapproved (untrusted) playbook in
    /// another workspace (spec 9). Trust only. Without it such a plan is
    /// refused.
    #[serde(default)]
    pub acknowledge_untrusted: Option<bool>,
    /// The person's consent to irreversible effects in the plan (0.24.0):
    /// the `consent_nonce` of the refusal you showed them, or (deprecated
    /// for one release) `true`.
    #[serde(default)]
    pub confirm_irreversible: Option<ConfirmIrreversibleArg>,
    /// The run's budget (see playbook_run).
    #[serde(default)]
    pub budget: Option<BudgetArg>,
    /// confirm_launch - a person's confirmation of this launch when the
    /// playbook asks before an agent launches it (`agent_launch: ask`).
    /// Pass the `launch_nonce` of the refusal you showed the person, with
    /// its `launch_version` and `launch_choice`; never pass it without
    /// asking. A `deny` playbook is launched only by a person (the
    /// dashboard or a terminal), and a run step cannot confirm at all.
    #[serde(default)]
    pub confirm_launch: Option<String>,
    /// launch_version - the version the launch refusal named, passed back
    /// with confirm_launch.
    #[serde(default)]
    pub launch_version: Option<String>,
    /// launch_choice - how the refusal chose that version (`candidate`,
    /// `current` or `explicit`), passed back with confirm_launch.
    #[serde(default)]
    pub launch_choice: Option<String>,
    /// external_data - true when the run processes data from outside the
    /// operator and keeps nothing for learning (see playbook_run).
    #[serde(default)]
    pub external_data: Option<bool>,
}

/// `confirm_irreversible`: the refusal's `consent_nonce` (a string), or a
/// bare boolean (`true` is deprecated for one release).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ConfirmIrreversibleArg {
    Flag(bool),
    Nonce(String),
}

impl From<ConfirmIrreversibleArg> for apb_engine::consent::Confirmation {
    fn from(a: ConfirmIrreversibleArg) -> Self {
        match a {
            ConfirmIrreversibleArg::Flag(b) => Self::Flag(b),
            ConfirmIrreversibleArg::Nonce(n) => Self::Nonce(n),
        }
    }
}

// --- host execution mode (0.23.0) ---
/// Token usage a host reports for a task (all optional counts).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskUsageArg {
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub cache_read_tokens: Option<u64>,
    #[serde(default)]
    pub cache_write_tokens: Option<u64>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunTaskSubmitArgs {
    /// The run the task belongs to.
    pub run_id: String,
    /// The task id from `pending_tasks`, verbatim.
    pub task_id: String,
    /// "succeeded" (the subagent did the task), "failed" (it could not; the
    /// normal retry policy applies) or "blocked" (it needs the person: put
    /// the question in `output`; the run then waits for run_answer).
    pub status: String,
    /// The subagent's final reply, verbatim, including its closing yaml
    /// status block. For "blocked": the question for the person.
    pub output: String,
    /// Token usage the subagent consumed, when your host reports it.
    #[serde(default)]
    pub usage: Option<TaskUsageArg>,
    /// A short note for the journal (optional).
    #[serde(default)]
    pub note: Option<String>,
    /// The model the subagent actually ran on, when you know it (optional).
    /// Journaled as reported; `model_hint` is only the profile's declaration.
    #[serde(default)]
    pub model: Option<String>,
    /// Problems the subagent saw and did not fix (optional, at most 20):
    /// a list of {kind, location, evidence, why_not_fixed}, where kind is a
    /// lowercase slug such as bug, regression, security, data_quality,
    /// config, docs, test_gap, performance, dependency or other. Reported
    /// only; never changes the result.
    #[serde(default)]
    pub findings: Option<serde_json::Value>,
    /// What a person should check (optional, at most 20): a list of
    /// {subject, reason}. Reported only; never changes the result.
    #[serde(default)]
    pub warnings: Option<serde_json::Value>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}
// --- end host execution mode ---

// --- issue #193: host-task decisions ---
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DecisionAskArgs {
    /// choose (one of options), rank (items best first), filter (the items
    /// that pass), map (one of options per item), is (yes or no), score (a
    /// position on options, the levels lowest first).
    pub kind: String,
    /// The question, in plain words.
    pub question: String,
    /// choose and map: the options; score: the levels, lowest first.
    #[serde(default)]
    pub options: Option<Vec<String>>,
    /// rank, filter and map: the items (at most 100).
    #[serde(default)]
    pub items: Option<Vec<String>>,
    /// What a good answer looks like, sent with every question.
    #[serde(default)]
    pub criteria: Option<String>,
    /// The run the task belongs to (APB_RUN_ID): the decision is journaled
    /// in it and the run's decision budget applies.
    #[serde(default)]
    pub run_id: Option<String>,
    /// The node that asks (APB_NODE_ID), journaled with the decision.
    #[serde(default)]
    pub node_id: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}
// --- end issue #193 ---

// --- run quality ---

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunGradeStartArgs {
    /// The ended run to grade.
    pub run_id: String,
    /// The characters the session may read (default 200000).
    #[serde(default)]
    pub budget_chars: Option<u64>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunGradeReadArgs {
    pub run_id: String,
    /// The session run_grade_start returned.
    pub session: String,
    /// outline | children | read | page | search.
    pub op: String,
    /// read: the record reference (`j:<seq>`, `o:<node>`, `s:<stem>`,
    /// `t:<stem>/<session|stdout|stderr>#<record>`).
    #[serde(default, rename = "ref")]
    pub r#ref: Option<String>,
    /// read: a character span `[from, to]` of the record instead of all of
    /// it (a span is not a full read).
    #[serde(default)]
    pub span: Option<[u64; 2]>,
    /// children, page: the view (`journal`, `outputs`, `t:<stem>/session`,
    /// ...); search: only this view.
    #[serde(default)]
    pub view: Option<String>,
    /// children, page: the first record index (default 0).
    #[serde(default)]
    pub from: Option<u64>,
    /// children, page: how many records (at most 200).
    #[serde(default)]
    pub count: Option<u64>,
    /// search: the phrase to find.
    #[serde(default)]
    pub query: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

/// One citation of a grade: a record the session read in full.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GradeCiteArg {
    #[serde(rename = "ref")]
    pub r#ref: String,
    #[serde(default)]
    pub span: Option<[u64; 2]>,
}

/// The level of one criterion and what it rests on.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GradeProposalArg {
    /// The criterion id.
    pub criterion: String,
    /// good | partial | poor | not_applicable | not_enough_data.
    pub level: String,
    /// A short machine slug for why (`checked_replies`).
    #[serde(default)]
    pub reason_code: String,
    /// One sentence for a person; never quote the run.
    #[serde(default)]
    pub why: String,
    /// The records the level rests on, each read in full.
    #[serde(default)]
    pub cites: Vec<GradeCiteArg>,
    /// true claims that something did not happen: every view the criterion
    /// reads must be complete and read to its end.
    #[serde(default)]
    pub absence: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunGradeSubmitArgs {
    pub run_id: String,
    pub session: String,
    /// One entry per criterion of the session.
    pub grades: Vec<GradeProposalArg>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunGradesArgs {
    pub run_id: String,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunGradeArgs {
    pub run_id: String,
    /// `rules` (default): the built-in criteria, free. `model`: the
    /// playbook's own criteria through the project's decision model, only
    /// when its `grade` use is on.
    #[serde(default)]
    pub grader: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KnownProblemsArgs {
    /// The playbook id.
    pub id: String,
    /// `project` or `global`; defaults to where the playbook lives.
    #[serde(default)]
    pub scope: Option<String>,
    /// One problem id (`kp-...`): returns it with the passages of its
    /// source that are new since it was seen.
    #[serde(default)]
    pub problem: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KnownProblemDecideArgs {
    /// The playbook id.
    pub id: String,
    /// The problem id (`kp-...`).
    pub problem: String,
    /// `confirm`, `dismiss`, `reopen` or `close`.
    pub action: String,
    /// With `close`: text the person copied exactly from the source's new
    /// text that shows the fix.
    #[serde(default)]
    pub quote: Option<String>,
    /// The person's reason, kept with the decision.
    #[serde(default)]
    pub reason: Option<String>,
    /// `project` or `global`; defaults to where the playbook lives.
    #[serde(default)]
    pub scope: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KnownProblemRecheckArgs {
    /// The playbook id.
    pub id: String,
    /// The problem id (`kp-...`).
    pub problem: String,
    /// `model` (the project's decision model, when its `problem_recheck`
    /// use is on) or `host` (your own reading of the changed passages).
    pub by: String,
    /// With `host`: `holds`, `closed` or `undetermined`.
    #[serde(default)]
    pub verdict: Option<String>,
    /// With `host` and `closed`: a changed passage copied exactly.
    #[serde(default)]
    pub quote: Option<String>,
    /// With `host`: a short reason.
    #[serde(default)]
    pub why: Option<String>,
    /// `project` or `global`; defaults to where the playbook lives.
    #[serde(default)]
    pub scope: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookDiscoverArgs {
    /// Projects to read the sessions of: `current` or workspace ids (see
    /// projects_list). Default: the current project.
    #[serde(default)]
    pub projects: Option<Vec<String>>,
    /// History roots by name (see `discover.roots` in the global config).
    /// Default: every configured root that is there.
    #[serde(default)]
    pub roots: Option<Vec<String>>,
    /// How many days back, 1 to 365. Default: the configured value, else 90.
    #[serde(default)]
    pub since_days: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookDiscoverResultsArgs {
    /// A stored result id (`disc-...`); absent: the list of stored results.
    #[serde(default)]
    pub result_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookDiscoverSaveArgs {
    /// The stored result id (`disc-...`).
    pub result_id: String,
    /// The suggestion slug (`seq-...`).
    pub slug: String,
    /// `project` or `global`.
    pub scope: String,
    /// The draft rewritten by you (a better title or prompt); absent: the
    /// suggestion's own draft.
    #[serde(default)]
    pub yaml: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlaybookDiscoverDismissArgs {
    /// The stored result id (`disc-...`).
    pub result_id: String,
    /// The suggestion slug (`seq-...`).
    pub slug: String,
    /// `soft` (not now) or `hard` (never).
    pub kind: String,
    /// `project` (default) or `global` (only when the user says everywhere).
    #[serde(default)]
    pub scope: Option<String>,
    /// workspace_id of another workspace (spec 7). None - the current one.
    #[serde(default)]
    pub workspace: Option<String>,
}

// --- start rules (MCP has no write tool: a person writes and approves a
// rule with `apb trigger` or the dashboard) ---

/// The arguments of `trigger_list`: none; the rules of the current
/// workspace.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriggerListArgs {}

/// The arguments of `trigger_test`: the rule and, when named, the event of
/// that seq (the newest stored event otherwise). The answer carries no
/// rendered value: a person's terminal shows values with `apb trigger
/// test`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TriggerTestArgs {
    /// The rule's name.
    pub rule: String,
    /// The stored event to test (the newest when left out).
    #[serde(default)]
    pub event_seq: Option<u64>,
}
