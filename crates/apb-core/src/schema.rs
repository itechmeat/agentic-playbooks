use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::isolation::IsolationSpec;
use crate::profile::{ProfileScope, QualifiedProfileRef};

#[derive(Debug, thiserror::Error)]
pub enum SchemaError {
    #[error("yaml parse error: {0}")]
    Yaml(#[from] yaml_serde::Error),
    #[error("playbook uses schema 1 executors: run `apb migrate` to convert them to profiles")]
    LegacyExecutors,
}

/// The playbook schema this apb writes. Schema 1 (executors) only survives
/// as the input of `apb migrate`: `Playbook::from_yaml` refuses it, so every
/// playbook that parses is a schema-2 playbook.
pub const CURRENT_SCHEMA: u32 = 2;

/// A playbook without a `schema:` key parsed, so it is a current one.
fn default_schema() -> u32 {
    CURRENT_SCHEMA
}

/// The starter document for a new playbook (the dashboard's "New playbook"
/// editor). Minimal and valid: a start and a finish node.
pub fn new_playbook_template() -> String {
    format!(
        "schema: {CURRENT_SCHEMA}
id: new-playbook
name: New Playbook
version: 0.1.0

nodes:
  - id: start
    type: start
    title: Start
  - id: done
    type: finish
    outcome: success

edges:
  - {{ from: start, to: done }}
"
    )
}

/// How a fan-in node waits for its incoming branches: the `join` value of an
/// incoming edge. The one reading of those strings, shared by the validator
/// (V36/V37) and the engine's join readiness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinMode {
    All,
    Any,
}

impl JoinMode {
    /// `None` for a value that is neither `all` nor `any`.
    pub fn parse(s: &str) -> Option<JoinMode> {
        match s {
            "all" => Some(JoinMode::All),
            "any" => Some(JoinMode::Any),
            _ => None,
        }
    }
}

/// What a fork does when a node inside one of its branches fails (issue
/// #195): the `fork.on_branch_failure` value of a forking node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchFailurePolicy {
    /// Today's behavior: the other branches keep running and the failed
    /// node follows its own routing.
    #[default]
    Wait,
    /// The first failed branch node cancels every other branch and the run
    /// goes to `fork.on_failure`; the fork's join never runs.
    FailFast,
    /// The other branches are cancelled, and the failed node follows its own
    /// routing (its failure edge).
    CancelSiblings,
}

impl BranchFailurePolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            BranchFailurePolicy::Wait => "wait",
            BranchFailurePolicy::FailFast => "fail_fast",
            BranchFailurePolicy::CancelSiblings => "cancel_siblings",
        }
    }
}

/// A forking node's branch-failure behavior (issue #195). Only meaningful
/// on a node with two or more unconditional outgoing edges (validator V77).
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ForkSpec {
    #[serde(default)]
    pub on_branch_failure: BranchFailurePolicy,
    /// Where `fail_fast` routes the run: required with `fail_fast`, refused
    /// with any other policy, and never a node of the fork's own branches
    /// (validator V78).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_failure: Option<String>,
}

/// What a join demands of its incoming branches beyond its `join` mode
/// (issue #195): the `require` value of an incoming edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinRequire {
    /// Every incoming branch must arrive succeeded. A branch that arrived
    /// failed, or can never arrive (a dead arrival), refuses the join: the
    /// node does not run and fails instead.
    AllSucceeded,
}

/// Every node `type` tag, in declaration order. [`NodeKind::type_str`] reads
/// from it, so this is the one list of node types (the dashboard's generated
/// types, the authoring guide's doc test).
pub const NODE_TYPES: [&str; 11] = [
    "start",
    "agent_task",
    "script",
    "prompt",
    "condition",
    "human_review",
    "wait",
    "finish",
    "playbook",
    "judge",
    "publish",
];

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Playbook {
    #[serde(default = "default_schema")]
    pub schema: u32,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub version: String,
    #[serde(default)]
    pub params: Vec<Param>,
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub supervisor: Option<Supervisor>,
    /// Structured trigger for agentic matching (spec 8.5). The free-form
    /// `description` is not used for matching - only these canonical fields are.
    #[serde(default)]
    pub trigger: Option<Trigger>,
    /// Project requirements for applicability (spec 5.2), checked by
    /// preflight before a run starts.
    #[serde(default)]
    pub requires: Option<Requires>,
    /// The goal this playbook exists to reach, with verifiable criteria
    /// (spec 2026-08-15). Agents and supervisors may adapt the process but
    /// must never change the criteria; only a person may.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<Goal>,
    /// Effects declared by the author (spec 8.5). Not taken on faith:
    /// policy uses effective = inferred ∪ declared (see `effects`).
    #[serde(default)]
    pub effects: Vec<Effect>,
    /// The run's working tree (issue #67 item 8): the directory every
    /// agent_task and script without its own `workdir` runs in, and the tree
    /// the run's busy lock covers, so runs over different trees never contend.
    /// A template: one that reads only `params.*` is resolved at run start;
    /// one that reads a node's output (`nodes.<id>.output[.<field>]`) is
    /// resolved once that node has succeeded, and the nodes before it run in
    /// the execution root. A tree the caller passes at start wins over this
    /// field. Relative paths resolve against the execution root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Facts read before the first node that can act and again at the
    /// finish, compared under each observation's rule (see
    /// [`crate::baseline`]). Additive to schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_check: Option<crate::baseline::BaselineBlock>,
    /// The run's default budget (see [`crate::budget`]); a run argument
    /// overrides it per dimension. Additive to schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<crate::budget::BudgetBlock>,
    /// How a finished run is graded and compared (see [`crate::quality`]).
    /// Additive to schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<crate::quality::QualityBlock>,
    /// Whether and how problems earlier runs met with the playbook's tools
    /// are shown to its agents (see [`crate::known_problems`]). Additive to
    /// schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_problems: Option<crate::known_problems::block::KnownProblemsBlock>,
    /// One fact read once `after` a successful run ended (see
    /// [`crate::follow_up`]). Additive to schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_up: Option<crate::follow_up::FollowUp>,
    /// The run's deadline: it ends aborted (`deadline_exceeded`) once it has
    /// run this long (a duration, `45m`), the time a person paused it left
    /// out (see `apb_engine::run_deadline`). A run argument overrides it.
    /// Additive to schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
    /// At most one active and one waiting run per rendered key (see
    /// [`crate::concurrency`]). Additive to schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<crate::concurrency::ConcurrencyBlock>,
    /// The health rules a watched routine is judged by across its runs
    /// (see [`crate::health`]). Additive to schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<crate::health::HealthBlock>,
    /// How the playbook may run alone (before-running-alone D5). Absent: no
    /// probation from the playbook (`policy.yaml` may still ask for one).
    /// An apb older than this change drops the block (see
    /// `apb_core::readiness` and GUARDRAILS.md "Older apb binaries").
    /// Additive to schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattended: Option<crate::unattended_policy::UnattendedPolicy>,
    /// What `run.previous_success.*` renders when no earlier run of this
    /// playbook succeeded (see [`crate::previous_success`]). Additive to
    /// schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_success: Option<PreviousSuccessBlock>,
    /// Every node that runs an agent must be `isolation: full`, so the
    /// publish step is the only way a push leaves the run (V120), and a
    /// credential variable passed to an agent refuses the start. Additive to
    /// schema 2; no migration.
    #[serde(default, skip_serializing_if = "is_false")]
    pub publish_only: bool,
    /// Whether an agent may launch this playbook on its own (`allow`), only
    /// with a person's confirmation the host relays (`ask`), or not at all
    /// (`deny`); absent reads as `allow`. Part of the approved definition,
    /// held up by the launch floor (`crate::launch::floor`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_launch: Option<crate::launch::policy::LaunchPolicy>,
    /// Named values a run hands to whoever started it, projected from the
    /// journal on read (see [`crate::run_outputs`]). Additive to schema 2;
    /// no migration.
    #[serde(default, skip_serializing_if = "crate::judge::OrderedMap::is_empty")]
    pub outputs: crate::run_outputs::RunOutputsDecl,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
}

/// Canonical trigger: "when to apply" (spec 8.5). Fields are machine-facing,
/// English, with length limits (validator V17).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Trigger {
    #[serde(default)]
    pub when: Vec<String>,
    #[serde(default)]
    pub avoid_when: Vec<String>,
    #[serde(default)]
    pub examples: Vec<String>,
}

/// Applicability requirements (spec 5.2): presence of files and commands.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Requires {
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub commands: Vec<String>,
}

/// How a goal criterion is verified after a run (spec 2026-08-15). The
/// engine checks `Script` and `Marker` when the run reaches a finish node,
/// after every earlier node and the finish answer, and journals one
/// `goal_checked` per criterion; `Manual` stays a checklist for a person.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GoalCheck {
    /// A person confirms the criterion by hand.
    #[default]
    Manual,
    /// The marker string is expected in the run result.
    Marker { marker: String },
    /// A check script confirms the criterion.
    Script { path: String },
    /// A list node accounted for every item: everything processed and
    /// nothing needing a look.
    List { node: String },
}

/// One verifiable fact confirming the goal was reached.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct GoalCriterion {
    pub description: String,
    #[serde(default)]
    pub check: GoalCheck,
}

/// The playbook's goal in the owner's words plus verifiable criteria.
/// Parsing is permissive; completeness is enforced by validator rule V41.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Goal {
    pub statement: String,
    #[serde(default)]
    pub criteria: Vec<GoalCriterion>,
    /// Opt-in: a failed `script` or `marker` criterion fails a run that
    /// would otherwise succeed. Default `false`: the criteria are reported
    /// only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub enforce: bool,
}

/// Class of a run effect (spec 8.5). Ord/Hash - so it can be put into a
/// BTreeSet when computing inferred/effective.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    FsRead,
    FsWrite,
    Network,
    External,
    Secrets,
    Irreversible,
}

/// Node-level cache declaration (spec 2026-07-19-node-cache-design). Intent
/// only: admission additionally requires the engine's post-hoc verification.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum CacheSpec {
    Mode(CacheMode),
    Config(CacheConfig),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
    Auto,
    #[default]
    Off,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CacheConfig {
    #[serde(default)]
    pub mode: CacheMode,
    #[serde(default)]
    pub ttl: Option<String>,
    /// A declared cache key (issue #67 item 6): a template over what the
    /// node's result really depends on, typically a named output of a cheap
    /// probe node (`{{nodes.probe.output.head_sha}}`). With a key the
    /// workspace fingerprint leaves the cache key, so an unrelated edit to
    /// the tree no longer invalidates the entry; the rendered prompt, the
    /// profile bundle, the executor and the connectors stay in it, and
    /// admission still requires an unchanged workspace. An empty render
    /// skips the cache for that execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// File globs a node declares as inputs (fingerprint refinement) or outputs
/// (captured artifacts, excluded from the post-run fingerprint comparison).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NodeFiles {
    #[serde(default)]
    pub files: Vec<String>,
    /// Node-output extraction marker (Finding 2 of issue #56). When set on an
    /// agent_task node's `outputs`, the engine takes the content of the LAST
    /// `<MARKER>...</MARKER>` block the agent emitted anywhere in its turn(s) as
    /// the node output, instead of the last assistant message. This makes the
    /// persisted output robust to host Stop-hook / guardrail turns injected
    /// after the work. Unset -> today's last-message-with-report-block-stripped
    /// behavior. Honored only on `outputs` of agent_task nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract: Option<String>,
    /// Named outputs a node publishes (issue #67 item 4), declared on
    /// `outputs`. An agent_task is told to write exactly these keys into the
    /// `outputs` object of its status file (which becomes the node output as
    /// JSON); a script prints a JSON object on stdout. Later nodes read one
    /// with `{{nodes.<id>.output.<field>}}` or an `output_field` edge. A
    /// successful execution whose output lacks a declared field journals an
    /// `output_fields_missing` warning; it never fails the node. Each entry
    /// is a plain name or a typed entry (the output contract of
    /// `apb_core::output_contract`); a
    /// mismatch on a typed entry rejects the attempt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<FieldDecl>,
}

/// The files an attempt may change: a list of globs, or one template that
/// renders the list (spec node-contracts D3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WriteScope {
    Globs(Vec<String>),
    Template(String),
}

impl NodeFiles {
    /// The names of `fields`, in declaration order.
    pub fn field_names(&self) -> Vec<String> {
        self.fields.iter().map(|f| f.name().to_string()).collect()
    }
}

// The declared output field types and the two value readers (`numeric`,
// `json_in`) live in the leaf module `crate::output_contract`, so the schema
// and a list's `item_outputs` can both use them without importing each
// other. Re-exported here: every path that named them under the schema keeps
// working.
pub use crate::output_contract::{
    FieldDecl, FieldType, TypedFieldDecl, field_names, json_in, numeric,
};

impl Playbook {
    pub fn from_yaml(s: &str) -> Result<Self, SchemaError> {
        let playbook: Playbook = yaml_serde::from_str(s)?;
        // schema 1 executors were removed from the schema (Task 9). serde
        // silently ignores those fields, so we detect them in the raw YAML and
        // route to migration instead of running a playbook without an executor.
        if let Ok(v) = yaml_serde::from_str::<yaml_serde::Value>(s)
            && has_legacy_executors(&v)
        {
            return Err(SchemaError::LegacyExecutors);
        }
        Ok(playbook)
    }
    pub fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// The retry count in force for `node`'s own attempts: its own
    /// `max_retries`, else `defaults.max_retries`, else 0. Only an
    /// `agent_task` retries its attempts; the engine's other retries (a
    /// finish answer, which reads `defaults.max_retries` itself) are not
    /// counted here.
    pub fn effective_max_retries(&self, node: &Node) -> u32 {
        match &node.kind {
            NodeKind::AgentTask { max_retries, .. } => {
                max_retries.or(self.defaults.max_retries).unwrap_or(0)
            }
            _ => 0,
        }
    }

    /// The [`RetryDelay`] in force for `node`: its own, else
    /// `defaults.retry_delay`. `None` for every node that is not an
    /// `agent_task` and for a list node, whose item retries are never
    /// delayed (a list node's own `retry_delay` is a validation error).
    pub fn effective_retry_delay<'a>(&'a self, node: &'a Node) -> Option<&'a RetryDelay> {
        let NodeKind::AgentTask { retry_delay, .. } = &node.kind else {
            return None;
        };
        if node.list.is_some() {
            return None;
        }
        retry_delay.as_ref().or(self.defaults.retry_delay.as_ref())
    }

    /// The stall exit in force for `node`: its own `stall_after`, else
    /// `defaults.stall_after`. `None` for anything but a non-list
    /// `agent_task` (V174 refuses it elsewhere).
    pub fn effective_stall_after(&self, node: &Node) -> Option<u32> {
        if !matches!(node.kind, NodeKind::AgentTask { .. }) || node.list.is_some() {
            return None;
        }
        node.stall_after.or(self.defaults.stall_after)
    }

    /// The baseline checks, empty without a `baseline_check` block.
    pub fn baseline_checks(&self) -> &[crate::baseline::BaselineCheck] {
        self.baseline_check
            .as_ref()
            .map(|b| b.checks.as_slice())
            .unwrap_or(&[])
    }

    /// The run working tree template (issue #67 item 8), `None` when unset
    /// or blank.
    pub fn worktree_template(&self) -> Option<&str> {
        self.worktree.as_deref().filter(|w| !w.trim().is_empty())
    }

    /// The node whose output the `worktree` template reads, if it reads one:
    /// the tree is then resolved when that node succeeds, not at run start.
    /// Validation (V48) allows at most one such node.
    pub fn worktree_source_node(&self) -> Option<String> {
        crate::template::refs(self.worktree_template()?)
            .into_iter()
            .find_map(|r| match r.split('.').collect::<Vec<&str>>().as_slice() {
                ["nodes", id, ..] => Some((*id).to_string()),
                _ => None,
            })
    }

    /// The context budget a node's prompt is rendered with: each limit comes
    /// from the node's own `context`, else `defaults.context`, else the
    /// engine default ([`ContextBudget::DEFAULT`]). An unknown node gets the
    /// playbook-level budget.
    pub fn context_budget(&self, node_id: &str) -> ContextBudget {
        let node = self.node(node_id).and_then(|n| n.context);
        let defaults = self.defaults.context;
        let pick = |f: fn(&ContextLimits) -> Option<u64>, fallback: usize| -> usize {
            node.as_ref()
                .and_then(f)
                .or_else(|| defaults.as_ref().and_then(f))
                .map_or(fallback, |v| usize::try_from(v).unwrap_or(usize::MAX))
        };
        ContextBudget {
            max_bytes: pick(|l| l.max_bytes, ContextBudget::DEFAULT.max_bytes),
            section_max_bytes: pick(
                |l| l.section_max_bytes,
                ContextBudget::DEFAULT.section_max_bytes,
            ),
            output_max_bytes: pick(
                |l| l.output_max_bytes,
                ContextBudget::DEFAULT.output_max_bytes,
            ),
        }
    }
}

/// How much recorded run output a node's prompt may carry (issue #136 item
/// 1), as written under `defaults.context` or a node's own `context`. Every
/// field is optional and falls back field by field (node, then defaults, then
/// the engine default); `0` lifts that limit. Output beyond a limit is clipped
/// in the prompt only: the full text stays on disk and the clip names the
/// file that holds it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextLimits {
    /// Total size of `{{run.context}}`. When the sections exceed it, the
    /// oldest ones are replaced by a one-line pointer until it fits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// Size of one node's section inside `{{run.context}}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_max_bytes: Option<u64>,
    /// Size of one `{{nodes.<id>.output}}` (or `.report`, or a field of it)
    /// reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_max_bytes: Option<u64>,
}

/// The resolved limits of [`ContextLimits`] for one node, in bytes; `0` means
/// unlimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    pub max_bytes: usize,
    pub section_max_bytes: usize,
    pub output_max_bytes: usize,
}

impl ContextBudget {
    /// The engine defaults: about 16k tokens of run context, 2k per section
    /// and 8k per direct output reference.
    pub const DEFAULT: ContextBudget = ContextBudget {
        max_bytes: 64 * 1024,
        section_max_bytes: 8 * 1024,
        output_max_bytes: 32 * 1024,
    };

    /// No limit at all: the whole recorded output, as before the budgets.
    pub const UNLIMITED: ContextBudget = ContextBudget {
        max_bytes: 0,
        section_max_bytes: 0,
        output_max_bytes: 0,
    };
}

impl Node {
    /// What the node can do by its own definition: the effects it declares
    /// plus the ones its kind implies ([`NodeKind::implied_effects`]). Every
    /// reader of a node's effects (inferred effects, start consent, the
    /// shipping rules) goes through this, so a kind that implies
    /// `irreversible` cannot be read as harmless anywhere.
    /// Declared effects come first, in their order.
    pub fn own_effects(&self) -> Vec<Effect> {
        let mut out = self.effects.clone();
        for e in self.kind.implied_effects() {
            if !out.contains(e) {
                out.push(*e);
            }
        }
        out
    }

    /// The node's `list:` block, when it runs in list mode.
    pub fn list(&self) -> Option<&crate::list::ListSpec> {
        self.list.as_ref()
    }

    /// Expected seconds for progress weighting: the parsed `expected_duration`
    /// if present and valid, otherwise the per-kind default (agent_task/script
    /// = `duration::DEFAULT_TASK_SECONDS`, every other kind = 0).
    pub fn expected_seconds(&self) -> u64 {
        if let Some(ed) = &self.expected_duration
            && let Some(s) = ed.parsed()
        {
            return s;
        }
        if self.kind.needs_duration_estimate() {
            crate::duration::DEFAULT_TASK_SECONDS
        } else {
            0
        }
    }

    /// The node's cache mode: `Off` when `cache` is absent, else whatever the
    /// shorthand or full-form config declares.
    pub fn cache_mode(&self) -> CacheMode {
        match &self.cache {
            None => CacheMode::Off,
            Some(CacheSpec::Mode(m)) => *m,
            Some(CacheSpec::Config(c)) => c.mode,
        }
    }

    /// The node's declared cache key template (full form only), `None` when
    /// unset or blank: the key then carries the workspace fingerprint.
    pub fn cache_key_template(&self) -> Option<&str> {
        match &self.cache {
            Some(CacheSpec::Config(c)) => c.key.as_deref().filter(|k| !k.trim().is_empty()),
            _ => None,
        }
    }

    /// The node's cache TTL in seconds, parsed from the full-form `ttl`
    /// string. `None` for the shorthand form (no TTL) or an unparsable value.
    pub fn cache_ttl_seconds(&self) -> Option<u64> {
        match &self.cache {
            Some(CacheSpec::Config(c)) => c
                .ttl
                .as_deref()
                .and_then(crate::duration::parse_duration_str),
            _ => None,
        }
    }
}

impl NodeKind {
    /// Whether a gate's request journals a `review_detail` beside it: true
    /// only for a `human_review` that uses a form feature (`fields`, `show`
    /// or `max_scope`). Every other gate, a publish consent included,
    /// writes its `review_requested` alone, exactly the journal an older
    /// apb writes, so an older apb keeps resuming a run waiting at it. The
    /// one decision the drive's writer and every reader share: a gate this
    /// answers true for and whose detail is missing fails closed, it is
    /// never read as a gate without the feature. Every gate it answers true
    /// for carries the run guard (`review_fields` or `review_max_scope`,
    /// `validate::guarded`), so an older apb never continues such a run.
    pub fn needs_review_detail(&self) -> bool {
        matches!(
            self,
            NodeKind::HumanReview { fields, show, max_scope, .. }
                if !fields.is_empty() || !show.is_empty() || max_scope.is_some()
        )
    }

    /// The declared isolation of an `agent_task`; `None` for every other
    /// kind and when unset.
    pub fn isolation(&self) -> Option<&IsolationSpec> {
        match self {
            NodeKind::AgentTask { isolation, .. } => isolation.as_ref(),
            _ => None,
        }
    }

    /// Whether this node runs isolated (`full` or `best_effort`).
    pub fn is_isolated(&self) -> bool {
        self.isolation().is_some_and(IsolationSpec::is_isolated)
    }

    /// The node's `workdir` template (issue #67 item 4): the directory an
    /// agent_task or a script runs in, rendered with the prompt template
    /// engine and resolved against the execution root. `None` for every other
    /// kind and when unset (or blank): the node runs in the execution root.
    pub fn workdir_template(&self) -> Option<&str> {
        match self {
            NodeKind::AgentTask { workdir, .. } | NodeKind::Script { workdir, .. } => {
                workdir.as_deref().filter(|w| !w.trim().is_empty())
            }
            _ => None,
        }
    }

    /// Whether executing this node spawns an agent: an `agent_task`, or a
    /// `finish` that composes its answer from the run context via a `prompt`.
    /// The single source of truth for "an agent runs here" (review M3). The
    /// match is exhaustive on purpose: a new `NodeKind` variant is a compile
    /// error until its agent-ness is decided, which keeps the derived
    /// predicates (`takes_workdir_lock`, effects) from silently defaulting a
    /// new acting node to "no agent".
    pub fn runs_agent(&self) -> bool {
        match self {
            NodeKind::AgentTask { .. }
            | NodeKind::Finish {
                prompt: Some(_), ..
            } => true,
            // A judge whose fallback is `emulate` may run its profile's agent.
            NodeKind::Judge { on_unavailable, .. } => {
                matches!(on_unavailable, Some(crate::judge::JudgeFallback::Emulate))
            }
            NodeKind::Start
            | NodeKind::Script { .. }
            | NodeKind::Prompt { .. }
            | NodeKind::Condition { .. }
            | NodeKind::HumanReview { .. }
            | NodeKind::Wait { .. }
            | NodeKind::Finish { prompt: None, .. }
            | NodeKind::Playbook { .. }
            | NodeKind::Publish { .. } => false,
        }
    }

    /// Whether the run budget's gate weighs this node (see [`crate::budget`]):
    /// one that runs an agent, or a `playbook` node, whose child's spend
    /// counts toward the parent.
    pub fn budget_gated(&self) -> bool {
        self.runs_agent() || matches!(self, NodeKind::Playbook { .. })
    }

    /// Whether executing this node writes to the shared working directory and
    /// therefore must hold the workdir lock: any agent node (`runs_agent`), a
    /// `script`, or a `playbook` node (its child runs in-process under the
    /// parent's lock, so the parent must hold it). FIXES review I5: a
    /// finish-with-prompt runs an agent in the shared workdir, which the old
    /// `AgentTask | Script | Playbook` predicate missed, so a Start +
    /// Finish-with-prompt playbook ran an agent WITHOUT the lock.
    pub fn takes_workdir_lock(&self) -> bool {
        self.runs_agent() || matches!(self, NodeKind::Script { .. } | NodeKind::Playbook { .. })
    }

    /// Whether progress weighting estimates a duration for this node: the V19
    /// nudge and the `Node::expected_seconds` default arm. Same set as
    /// `takes_workdir_lock` (agent_task | script | finish-with-prompt |
    /// playbook), identical to prior behavior.
    pub fn needs_duration_estimate(&self) -> bool {
        self.takes_workdir_lock()
    }

    /// Whether executing this node renders the full run context (so context
    /// compaction must run before the render): an `agent_task`, a `prompt`, a
    /// finish-with-prompt, or a `playbook` node with an explicit `instruction`
    /// template (review R1-M3 - the old trigger covered only agent_task and
    /// prompt).
    pub fn renders_context(&self) -> bool {
        matches!(
            self,
            NodeKind::AgentTask { .. }
                | NodeKind::Prompt { .. }
                | NodeKind::Finish {
                    prompt: Some(_),
                    ..
                }
                | NodeKind::Playbook {
                    instruction: Some(_),
                    ..
                }
        )
    }

    /// The effective profile binding for a node that runs an agent: the node's
    /// own `profile`, else `defaults.profile`. `None` for any node that does
    /// not run an agent (a plain finish, script, prompt, ...). The single
    /// source used by both the run-manifest builder and the policy gate so
    /// their key sets cannot diverge (anti-TOCTOU).
    pub fn effective_profile_ref(&self, defaults: &Defaults) -> Option<QualifiedProfileRef> {
        match self {
            NodeKind::AgentTask { profile, .. }
            | NodeKind::Finish {
                prompt: Some(_),
                profile,
                ..
            } => profile.clone().or_else(|| defaults.profile.clone()),
            NodeKind::Judge {
                on_unavailable,
                profile,
                ..
            } => crate::judge::emulation_profile(
                on_unavailable.as_ref(),
                profile.as_ref(),
                defaults.profile.as_ref(),
            ),
            _ => None,
        }
    }

    /// Whether a person reads what this node writes: an `agent_task` marked
    /// `audience: people`, or a `finish` that composes an answer and is not
    /// marked `audience: agents`. Connector functions with a `people:`
    /// block are weighed by the engine, which knows the grants.
    pub fn writes_for_people(&self) -> bool {
        match self {
            NodeKind::AgentTask { audience, .. } => *audience == Some(Audience::People),
            NodeKind::Finish {
                prompt: Some(_),
                audience,
                ..
            } => *audience != Some(Audience::Agents),
            _ => false,
        }
    }

    /// This node's connector bindings (spec 2026-07-18-connectors-design
    /// section 5). An empty slice for every kind except `agent_task`.
    pub fn connector_bindings(&self) -> &[ConnectorBinding] {
        match self {
            NodeKind::AgentTask { connectors, .. } => connectors,
            _ => &[],
        }
    }

    /// The `protect` globs of an `agent_task` (C6), empty for every other
    /// kind.
    pub fn protect_globs(&self) -> &[String] {
        match self {
            NodeKind::AgentTask { protect, .. } => protect,
            _ => &[],
        }
    }

    /// The effects a node of this kind has whatever it declares. Only kinds
    /// whose action the engine itself performs imply anything; an agent or a
    /// script is weighed by [`crate::effects::inferred`] instead. The match is
    /// exhaustive on purpose: a new kind decides its effects here.
    pub fn implied_effects(&self) -> &'static [Effect] {
        match self {
            NodeKind::Start
            | NodeKind::AgentTask { .. }
            | NodeKind::Script { .. }
            | NodeKind::Prompt { .. }
            | NodeKind::Condition { .. }
            | NodeKind::HumanReview { .. }
            | NodeKind::Wait { .. }
            | NodeKind::Finish { .. }
            | NodeKind::Playbook { .. }
            | NodeKind::Judge { .. } => &[],
            // The engine pushes: it reaches a remote, outside the run, and a
            // push cannot be taken back.
            NodeKind::Publish { .. } => &[Effect::Network, Effect::External, Effect::Irreversible],
        }
    }

    /// Whether the drive loop executes this kind itself (a gate, a wait, a
    /// sub-playbook) instead of handing it to node execution. Node execution
    /// refuses these defensively.
    pub fn drive_handled(&self) -> bool {
        matches!(
            self,
            NodeKind::HumanReview { .. }
                | NodeKind::Wait { .. }
                | NodeKind::Playbook { .. }
                | NodeKind::Publish { .. }
        )
    }

    /// The serde `type` tag of this variant, mirroring
    /// `#[serde(tag = "type", rename_all = "snake_case")]` on [`NodeKind`].
    /// Single source of truth for the node-type string a summary or catalog
    /// emits. The match is exhaustive on purpose: adding a [`NodeKind`]
    /// variant is a compile error here until its tag is decided, so a derived
    /// summary can never silently mislabel a new kind.
    pub fn type_str(&self) -> &'static str {
        NODE_TYPES[match self {
            NodeKind::Start => 0,
            NodeKind::AgentTask { .. } => 1,
            NodeKind::Script { .. } => 2,
            NodeKind::Prompt { .. } => 3,
            NodeKind::Condition { .. } => 4,
            NodeKind::HumanReview { .. } => 5,
            NodeKind::Wait { .. } => 6,
            NodeKind::Finish { .. } => 7,
            NodeKind::Playbook { .. } => 8,
            NodeKind::Judge { .. } => 9,
            NodeKind::Publish { .. } => 10,
        }]
    }
}

/// Whether the raw YAML has traces of schema-1 executors: a top-level
/// `executors`, `defaults.executor`, `supervisor.executor`, or `executor` on
/// any node.
fn has_legacy_executors(v: &yaml_serde::Value) -> bool {
    // A non-empty `executors` (a mapping with entries, or any other non-null
    // value) is legacy; an empty/null `executors:` has nothing to migrate (V18
    // will catch a node without a binding).
    if v.get("executors")
        .is_some_and(|e| !e.is_null() && e.as_mapping().map(|m| !m.is_empty()).unwrap_or(true))
    {
        return true;
    }
    let has_exec = |m: Option<&yaml_serde::Value>| m.and_then(|x| x.get("executor")).is_some();
    if has_exec(v.get("defaults")) || has_exec(v.get("supervisor")) {
        return true;
    }
    v.get("nodes")
        .and_then(|n| n.as_sequence())
        .is_some_and(|nodes| nodes.iter().any(|n| n.get("executor").is_some()))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Param {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String, // text | enum | int | bool
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub options: Option<Vec<String>>,
    #[serde(default)]
    pub default: Option<yaml_serde::Value>,
    /// The value is a secret: asked at every start, never remembered and
    /// never written into the definition (V99: no `default`; V100: only
    /// `type: text`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secret: bool,
    /// Runs can be found by this param's value (`apb runs --field
    /// name=value`, `crate::run_search`). Never on a secret param (V160)
    /// or one whose name looks secret (V161); at most
    /// [`crate::run_search::MAX_SEARCH_PARAMS`] per playbook (V162). An
    /// older apb drops the key and runs the playbook unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub search: bool,
    /// A regular expression the whole value must match (Rust `regex`
    /// syntax, anchored at both ends). Only on `type: text` (V177); a
    /// `default` must match (V178). Checked at every start and on
    /// remembered input; an older apb drops the key and skips the check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// The value comes from outside the author's control (an issue body,
    /// a mail): every agent that renders it is checked (V179 to V182). An
    /// older apb drops the key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub untrusted: bool,
}

impl Param {
    /// The default as the text a run renders it as: strings verbatim,
    /// booleans and numbers as their text, anything else as its YAML.
    pub fn default_text(&self) -> Option<String> {
        self.default.as_ref().map(|v| match v {
            yaml_serde::Value::String(s) => s.clone(),
            yaml_serde::Value::Bool(b) => b.to_string(),
            yaml_serde::Value::Number(n) => n.to_string(),
            other => yaml_serde::to_string(other)
                .unwrap_or_default()
                .trim_end()
                .to_string(),
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Defaults {
    /// Default profile for nodes without their own (schema 2). Executor
    /// selection for a node: node.profile -> defaults.profile.
    #[serde(default)]
    pub profile: Option<QualifiedProfileRef>,
    #[serde(default)]
    pub max_retries: Option<u32>,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    /// What an unhandled failure does (spec 2026-07-26). See [`FailurePolicy`].
    /// Additive to schema 2; no migration, and the default is the behavior
    /// every existing playbook already has.
    #[serde(default, skip_serializing_if = "FailurePolicy::is_default")]
    pub on_failure: FailurePolicy,
    /// Playbook-wide default for `agent_task.require_verdict` (spec 2026-08-05
    /// section 2.2). `None` (absent) means today's behavior. A node's own
    /// `require_verdict: true` wins; this turns the requirement on for every
    /// agent_task of the playbook.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_verdict: Option<bool>,
    /// How many ready branches this playbook may execute at the same time (spec
    /// 2026-08-05 section 1.3). The authoring end of the precedence chain
    /// `defaults.max_parallel -> RunOptions/RunConfig.max_parallel -> engine
    /// default`; `1` serializes every fan-out. Absent means the run decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel: Option<usize>,
    /// Playbook-wide context budget for node prompts (issue #136 item 1). See
    /// [`ContextLimits`]; a node's own `context` wins field by field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextLimits>,
    /// Retry advice (issue #165 Part 14.2): `enforce` lets a confident
    /// `switch_executor` skip the remaining same-executor retries and a
    /// confident `stop_and_route_failure` fail the node at once, when the
    /// machine puts `retry_advice` in enforce and a threshold is stored.
    /// Additive to schema 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_advice: Option<DecisionOptIn>,
    /// Whether this playbook's host tasks (and scripts) may ask the
    /// configured decision providers through `apb decide` or the MCP tool
    /// `decision_ask` (issue #193). Absent means `allow` whenever a provider
    /// is configured. Additive to schema 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_decisions: Option<HostDecisions>,
    /// Playbook-wide [`RetryDelay`] for every `agent_task` that is not a
    /// list node; a node's own `retry_delay` wins. Additive to schema 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_delay: Option<RetryDelay>,
    /// Playbook-wide stall exit for every `agent_task` that is not a list
    /// node; a node's own `stall_after` wins. Additive to schema 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_after: Option<u32>,
}

/// The wait before an ordinary retry of an `agent_task` (one that spends
/// `max_retries`). Retry `n` (1-based within a chain step) waits
/// `min(initial * factor^(n-1), max)`, counted on the run's active clock.
/// Infrastructure backoff, quota pauses, profile fallbacks and timeout
/// continuations are not delayed by it. Additive to schema 2: a binary that
/// does not know the field retries at once, as before.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RetryDelay {
    /// The first delay, a duration (`30s`, `1m`, `1h30m`, or plain
    /// seconds); at least 1 s.
    #[serde(deserialize_with = "duration_text")]
    pub initial: String,
    /// The growth per further retry, in `[1, 10]`. Default 2, which a
    /// re-save leaves out as the author did.
    #[serde(
        default = "RetryDelay::default_factor",
        skip_serializing_if = "RetryDelay::is_default_factor"
    )]
    pub factor: f64,
    /// The cap of every delay, at least `initial` and at most 7 days.
    /// Absent: the 7-day ceiling.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_duration_text"
    )]
    pub max: Option<String>,
}

/// A duration field as text: a string as written, or a plain number of
/// seconds (`90`) as its decimal text, so `parse_duration_str` reads both.
/// Any other value (`1.5`, `-5`, `true`) is kept as its YAML text, so the
/// validator refuses it by name (V126, V128) instead of the whole playbook
/// failing to parse.
#[derive(Deserialize)]
#[serde(untagged)]
enum DurationText {
    Seconds(u64),
    Text(String),
    Other(yaml_serde::Value),
}

impl From<DurationText> for String {
    fn from(d: DurationText) -> Self {
        match d {
            DurationText::Seconds(n) => n.to_string(),
            DurationText::Text(t) => t,
            DurationText::Other(v) => yaml_serde::to_string(&v)
                .map(|t| t.trim().to_string())
                .unwrap_or_default(),
        }
    }
}

fn duration_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    DurationText::deserialize(d).map(String::from)
}

fn optional_duration_text<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<String>, D::Error> {
    Option::<DurationText>::deserialize(d).map(|o| o.map(String::from))
}

impl RetryDelay {
    /// The factor an absent `factor` means.
    pub const DEFAULT_FACTOR: f64 = 2.0;
    /// The ceiling of every delay: 7 days, in seconds.
    pub const CEILING_SECS: u64 = 7 * 24 * 60 * 60;

    fn default_factor() -> f64 {
        Self::DEFAULT_FACTOR
    }

    fn is_default_factor(f: &f64) -> bool {
        *f == Self::DEFAULT_FACTOR
    }

    /// `initial` in seconds, `None` when it does not parse.
    pub fn initial_secs(&self) -> Option<u64> {
        crate::duration::parse_duration_str(&self.initial)
    }

    /// `max` in seconds: the 7-day ceiling when absent, `None` when it does
    /// not parse.
    pub fn max_secs(&self) -> Option<u64> {
        match &self.max {
            None => Some(Self::CEILING_SECS),
            Some(m) => crate::duration::parse_duration_str(m),
        }
    }
}

/// `defaults.host_decisions` (issue #193).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostDecisions {
    /// Decision calls inside the run are allowed when a provider is
    /// configured.
    #[default]
    Allow,
    /// Every decision call that names this playbook's run is refused.
    Off,
}

/// For `skip_serializing_if` on additive values: the default is omitted
/// from written YAML, so re-saving a playbook does not sprout the key.
fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// For `skip_serializing_if` on additive boolean flags: a `false` value is
/// omitted from written YAML, so re-saving an existing playbook does not sprout
/// the new key.
fn is_false(b: &bool) -> bool {
    !*b
}

/// What happens when a node ends `failed` or `timed_out` and none of its
/// outgoing edges takes that failure (spec 2026-07-26).
///
/// An explicit edge always wins: this policy only decides what a failure with
/// nowhere to go means, which is why declaring it lets a playbook delete the
/// pile of `node_status: failure` edges into a negative finish node and keep
/// only the branches that actually handle something.
///
/// An unconditional edge out of a failed node does not carry the failure
/// unless its target weighs it (an explicit join, or a target whose own edges
/// route on the failed node, `crate::graphutil::weighs_failure`); the
/// routing falls through to the conditional and `fallback` edges, then to
/// this policy. A failure an older apb carried along an unconditional edge
/// into a success finish still ends the run failed
/// (`apb_engine::parallel::unhandled_failure`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FailurePolicy {
    /// The default: an unhandled failure ends the run as failed at the node,
    /// with the node's own last output as the reason, also when other
    /// branches are queued (it stops like `stop`).
    #[default]
    Route,
    /// An unhandled failure ends the run as failed, with the node's own last
    /// output as the reason.
    Stop,
    /// An unhandled failure goes to this node, exactly as a `node_status:
    /// failure` edge into it would have. This is what keeps a negative finish
    /// node that composes a written failure answer working while its incoming
    /// edges are deleted. The policy never applies to the target itself: a
    /// failure of the handler has nowhere further to go and ends the run at
    /// the handler rather than routing to itself forever.
    Node(String),
}

impl FailurePolicy {
    /// For `skip_serializing_if`: the default (`Route`) is omitted from
    /// serialized YAML/JSON, matching the schema's minimal-output style.
    pub fn is_default(&self) -> bool {
        matches!(self, FailurePolicy::Route)
    }

    /// The serialized form: `route`, `stop`, or the target node id.
    pub fn as_str(&self) -> &str {
        match self {
            FailurePolicy::Route => "route",
            FailurePolicy::Stop => "stop",
            FailurePolicy::Node(id) => id,
        }
    }

    /// The node an unhandled failure of `from` routes to, if any. `None` for
    /// `route` and `stop`, and for the target's own failure (see [`Self::Node`]).
    pub fn target_for(&self, from: &str) -> Option<&str> {
        match self {
            FailurePolicy::Node(id) if id != from => Some(id),
            _ => None,
        }
    }
}

/// Written as a plain string, so `on_failure: aborted` reads the way an edge
/// target does. `route` and `stop` are the two reserved words; anything else is
/// a node id, and a misspelled reserved word therefore surfaces as validator
/// V35 (`on_failure` names an unknown node) rather than being silently ignored.
impl<'de> Deserialize<'de> for FailurePolicy {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        Ok(match raw.as_str() {
            "route" => FailurePolicy::Route,
            "stop" => FailurePolicy::Stop,
            _ => FailurePolicy::Node(raw),
        })
    }
}

impl Serialize for FailurePolicy {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Supervisor {
    #[serde(default)]
    pub profile: Option<QualifiedProfileRef>,
    #[serde(default)]
    pub policy: Option<yaml_serde::Value>, // details land in phase 3A
    /// Supervisor wake pre-triage (issue #165 Part 14.3): `enforce` lets the
    /// engine post a `retry_same` or `retry_with_note` recommendation itself
    /// (at most `uses.supervisor_triage.max_actions` per run) when the
    /// machine puts `supervisor_triage` in enforce and a threshold is
    /// stored. Additive to schema 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_triage: Option<DecisionOptIn>,
}

/// Estimated wall time of ONE execution of a node (spec 2026-07-17). Accepts
/// an integer count of seconds or a string with a single unit suffix; the
/// parse is validated (V20) and the value is read via `parsed()`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ExpectedDuration {
    Seconds(u64),
    Text(String),
    /// Any other scalar the author wrote (a float, a negative number, a
    /// boolean, ...). Kept verbatim so the playbook still loads and the
    /// validator can emit a clean V20 diagnostic instead of the load failing
    /// at deserialization. MUST stay the LAST untagged variant so it only
    /// catches values that match neither `Seconds` nor `Text`. `parsed()`
    /// returns None, so callers fall back to the per-kind default.
    Invalid(yaml_serde::Value),
}

impl ExpectedDuration {
    /// Seconds if the value parses, else None (an invalid value is caught by
    /// validator V20; callers fall back to the per-kind default).
    pub fn parsed(&self) -> Option<u64> {
        match self {
            ExpectedDuration::Seconds(n) => Some(*n),
            ExpectedDuration::Text(s) => crate::duration::parse_duration_str(s),
            ExpectedDuration::Invalid(_) => None,
        }
    }
}

/// A reference to a playbook (spec C): id + scope. Two YAML forms - a bare
/// string (shorthand, `scope: auto`) or an object `{ id, scope }`. Always
/// serialized as an object. Mirrors `QualifiedProfileRef` but keyed by `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QualifiedPlaybookRef {
    pub id: String,
    pub scope: ProfileScope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlaybookRefFull {
    id: String,
    #[serde(default)]
    scope: ProfileScope,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PlaybookRefForm {
    Short(String),
    Full(PlaybookRefFull),
}

impl<'de> Deserialize<'de> for QualifiedPlaybookRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match PlaybookRefForm::deserialize(d)? {
            PlaybookRefForm::Short(id) => Self {
                id,
                scope: ProfileScope::Auto,
            },
            PlaybookRefForm::Full(PlaybookRefFull { id, scope }) => Self { id, scope },
        })
    }
}

/// How a node with `continue_session` uses its source's session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    /// Continue the source's conversation: this node's prompt is the next
    /// message of the same session (the behaviour before modes).
    #[default]
    Continue,
    /// Start from a copy of the source's conversation; the source session
    /// is never written to.
    Fork,
}

/// `continue_session`: a bare node id (mode `continue`) or
/// `{ from, mode }`. A bare id serializes back as a bare id, so the
/// digest of every existing definition is unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinueSession {
    pub from: String,
    pub mode: SessionMode,
}

impl ContinueSession {
    pub fn from(&self) -> &str {
        &self.from
    }

    pub fn forks(&self) -> bool {
        self.mode == SessionMode::Fork
    }
}

/// Intermediate form for `ContinueSession`: a bare node id or the object.
#[derive(Deserialize)]
#[serde(untagged)]
enum ContinueSessionForm {
    Id(String),
    Full(ContinueSessionFull),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ContinueSessionFull {
    from: String,
    #[serde(default)]
    mode: SessionMode,
}

impl<'de> Deserialize<'de> for ContinueSession {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match ContinueSessionForm::deserialize(d)? {
            ContinueSessionForm::Id(from) => ContinueSession {
                from,
                mode: SessionMode::Continue,
            },
            ContinueSessionForm::Full(f) => ContinueSession {
                from: f.from,
                mode: f.mode,
            },
        })
    }
}

impl Serialize for ContinueSession {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.mode {
            SessionMode::Continue => s.serialize_str(&self.from),
            SessionMode::Fork => ContinueSessionFull {
                from: self.from.clone(),
                mode: self.mode,
            }
            .serialize(s),
        }
    }
}

/// A node's grant for one connector's `functions:` (spec
/// 2026-07-18-connectors-design section 5): `All` (default, absent field) -
/// every function callable; `ReadOnly` (`functions: read_only`) - only
/// functions the connector marks `read_only: true`
/// (`ConnectorDoc::read_only_functions`); `List` (`functions: [a, b]`) - an
/// explicit allowlist of function names.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FunctionsAllow {
    #[default]
    All,
    ReadOnly,
    List(Vec<String>),
}

/// Intermediate form for `FunctionsAllow`: a bare string (only `read_only` is
/// accepted) or a sequence of function names.
#[derive(Deserialize)]
#[serde(untagged)]
enum FunctionsAllowForm {
    Str(String),
    List(Vec<String>),
}

impl<'de> Deserialize<'de> for FunctionsAllow {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match FunctionsAllowForm::deserialize(d)? {
            FunctionsAllowForm::Str(s) if s == "read_only" => FunctionsAllow::ReadOnly,
            FunctionsAllowForm::Str(s) => {
                return Err(serde::de::Error::custom(format!(
                    "invalid `functions` value `{s}`; expected `read_only` or a list of function names"
                )));
            }
            FunctionsAllowForm::List(names) => FunctionsAllow::List(names),
        })
    }
}

/// A node's binding of one connector (spec 2026-07-18-connectors-design
/// section 5): the connector folder name, an optional restriction to a
/// subset of configured accounts (`None` - all accounts), the functions grant
/// (`FunctionsAllow`), an optional call budget counted per executor attempt
/// (`apb-engine`'s `connector::call::attempt`), and what a repeat of a send
/// with an unknown outcome does (`on_unknown`). Accepted in YAML as a bare
/// string (shorthand, everything else default) or as an object. Structural
/// checks (name format, duplicates, empty/duplicate list entries,
/// `max_calls == 0`) are validator V23-V26, the send policy V69 and V84;
/// FS-dependent checks (connector installed, account/function exists) are a
/// later task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorBinding {
    pub name: String,
    pub accounts: Option<Vec<String>>,
    pub functions: FunctionsAllow,
    pub max_calls: Option<u32>,
    /// What a repeat of a send whose outcome is unknown does (`None` reads
    /// as [`OnUnknown::Refuse`]).
    pub on_unknown: Option<OnUnknown>,
    /// What the node's calls of this connector return is outside text
    /// (V179 to V182 check what renders it).
    pub untrusted: bool,
}

/// What a repeat of a send does when an earlier attempt's outcome is not
/// known (the request timed out, the connection broke, the process died).
/// It applies to functions that declare `idempotency: none` and to a `key`
/// send whose key window has passed; a `marker` send with no match found is
/// never resent automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OnUnknown {
    /// Refuse the repeat until a person decides whether it was sent.
    #[default]
    Refuse,
    /// Send again: a duplicate is acceptable for this binding.
    Resend,
}

impl OnUnknown {
    pub fn as_str(self) -> &'static str {
        match self {
            OnUnknown::Refuse => "refuse",
            OnUnknown::Resend => "resend",
        }
    }
}

/// The object form of a connector binding. A separate struct with
/// `deny_unknown_fields`, mirroring `RefFull` in `profile.rs`, so a typo in a
/// key is a hard error rather than silently defaulting.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectorBindingFull {
    name: String,
    #[serde(default)]
    accounts: Option<Vec<String>>,
    #[serde(default)]
    functions: FunctionsAllow,
    #[serde(default)]
    max_calls: Option<u32>,
    #[serde(default)]
    on_unknown: Option<OnUnknown>,
    #[serde(default)]
    untrusted: bool,
}

/// An intermediate form for deserializing "string or object", mirroring
/// `RefForm` in `profile.rs`.
#[derive(Deserialize)]
#[serde(untagged)]
enum ConnectorBindingForm {
    Short(String),
    Full(ConnectorBindingFull),
}

impl<'de> Deserialize<'de> for ConnectorBinding {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match ConnectorBindingForm::deserialize(d)? {
            ConnectorBindingForm::Short(name) => Self {
                name,
                accounts: None,
                functions: FunctionsAllow::All,
                max_calls: None,
                on_unknown: None,
                untrusted: false,
            },
            ConnectorBindingForm::Full(ConnectorBindingFull {
                name,
                accounts,
                functions,
                max_calls,
                on_unknown,
                untrusted,
            }) => Self {
                name,
                accounts,
                functions,
                max_calls,
                on_unknown,
                untrusted,
            },
        })
    }
}

/// Serializes back to the bare-string shorthand when `accounts`, `functions`,
/// `max_calls` and `on_unknown` are all default (round-trips the web form cleanly);
/// otherwise as an object, omitting `functions` entirely when it is `All`
/// (mirrors the YAML shorthand: an absent field means "every function").
impl Serialize for ConnectorBinding {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.accounts.is_none()
            && self.functions == FunctionsAllow::All
            && self.max_calls.is_none()
            && self.on_unknown.is_none()
            && !self.untrusted
        {
            return s.serialize_str(&self.name);
        }
        let mut len = 1;
        if self.accounts.is_some() {
            len += 1;
        }
        if self.functions != FunctionsAllow::All {
            len += 1;
        }
        if self.max_calls.is_some() {
            len += 1;
        }
        if self.on_unknown.is_some() {
            len += 1;
        }
        if self.untrusted {
            len += 1;
        }
        let mut state = s.serialize_struct("ConnectorBinding", len)?;
        state.serialize_field("name", &self.name)?;
        if let Some(accounts) = &self.accounts {
            state.serialize_field("accounts", accounts)?;
        }
        match &self.functions {
            FunctionsAllow::All => {}
            FunctionsAllow::ReadOnly => state.serialize_field("functions", "read_only")?,
            FunctionsAllow::List(names) => state.serialize_field("functions", names)?,
        }
        if let Some(max_calls) = self.max_calls {
            state.serialize_field("max_calls", &max_calls)?;
        }
        if let Some(on_unknown) = self.on_unknown {
            state.serialize_field("on_unknown", &on_unknown)?;
        }
        if self.untrusted {
            state.serialize_field("untrusted", &true)?;
        }
        state.end()
    }
}

/// How many batch members (and list items) a run executes at once when
/// neither the playbook nor the run declares a cap (spec 2026-08-05 section
/// 1.3). Wide enough that a fan-out is worth batching, small enough that a
/// fan-out of twenty nodes cannot spawn twenty agent processes at once.
pub const DEFAULT_MAX_PARALLEL: usize = 4;

/// Defense-in-depth backstop for sub-playbook nesting (spec C). A child that
/// would exceed this depth fails its parent node.
pub const MAX_SUBPLAYBOOK_DEPTH: usize = 5;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Node {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    /// Effects this node declares (0.23.0), for example `[irreversible]` on
    /// a merge, deploy or publish step. Like the playbook's `effects` they
    /// only widen: they join the playbook's effective effects, and a node
    /// declaring `irreversible` or `secrets` after a `human_review` gate
    /// refuses the gate's `auto_decide` (V73) whatever the node is called.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<Effect>,
    /// Estimated time of ONE execution (spec 2026-07-17). Absent -> the per-kind
    /// default (see `expected_seconds`). Additive to schema 2; no migration.
    #[serde(default)]
    pub expected_duration: Option<ExpectedDuration>,
    #[serde(default)]
    pub inputs: Option<NodeFiles>,
    #[serde(default)]
    pub outputs: Option<NodeFiles>,
    #[serde(default)]
    pub cache: Option<CacheSpec>,
    /// Post-agent success gate layered on top of the agent's own self-report.
    /// Only meaningful on an `agent_task` node (validator V33 rejects it on any
    /// other kind). Absent -> today's behavior (the self-report is trusted as
    /// is). See `SuccessCheck` for the two accepted shapes. Additive to schema
    /// 2; no migration. Because `kind` is flattened, this serializes at the
    /// same node-mapping level as the legacy inline form did, so a playbook
    /// that already carried `success_check` on an `agent_task` node round-trips
    /// unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success_check: Option<SuccessCheck>,
    /// This node's context budget (issue #136 item 1), overriding
    /// `defaults.context` field by field. See [`ContextLimits`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextLimits>,
    /// The decision-model completion check on this node's successful
    /// attempts (issue #165 Part 8). `auto` (the default) runs it when the
    /// machine's `decisions.yaml` turns the use on; `off` switches it off for
    /// this node, for instance on a collector whose output is a list rather
    /// than a report. The field can only switch the check off, never on.
    /// Additive to schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_check: Option<CompletionCheckSetting>,
    // --- decision-model opt-ins (issue #165 Parts 11, 12 and 14) ---
    /// Executor tier routing (issue #165 Part 12) on an `agent_task`: `auto`
    /// lets a decision model pick one of the profile's `tiers` for the first
    /// attempt (in shadow it only journals which one it would pick); `off`,
    /// the default, never routes. `auto` needs a profile with `tiers`.
    /// Additive to schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<RouteSetting>,
    /// A `human_review` gate's option meanings (issue #165 Part 11): shown
    /// to the reviewer and used as the criteria of the recommendation
    /// question. Keys must be declared options. Additive to schema 2.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub option_descriptions: BTreeMap<String, String>,
    /// A `human_review` gate's automatic decision (issue #165 Part 14.4):
    /// with `review_triage` in enforce and a stored threshold, a
    /// recommendation of an allowed option at `min_confidence` or more is
    /// posted as the decision, noted `auto: <provider>/<model> p=<p>`. Only
    /// `needs_changes` may be allowed, never `approve`. The validator refuses
    /// it on a playbook that declares `irreversible` or `secrets` effects or
    /// has a merge, push, deploy or publish step after the gate, unless
    /// `auto_decide_ok: true`. Additive to schema 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_decide: Option<AutoDecide>,
    /// The author's explicit override of the `auto_decide` effects and
    /// downstream-step refusal. Additive to schema 2.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_decide_ok: bool,
    // --- end decision-model opt-ins ---
    /// The node must leave its tree as it found it (`agent_task` and
    /// `script` only). Not to be confused with `isolation.read_only` (extra
    /// paths bound read-only) or a connector binding's `functions:
    /// read_only`. Sits on the node rather than inside a kind, because a
    /// kind's unknown keys are dropped in silence. Additive to schema 2; an
    /// older apb drops it and runs the node without the check.
    #[serde(default, skip_serializing_if = "is_false")]
    pub read_only: bool,
    /// Stop retrying once the same rejection repeats this many times in a
    /// row (`agent_task` only, spec node-contracts D5). Absent: off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_after: Option<u32>,
    /// The files an `agent_task` or `script` attempt may change, relative to
    /// the node's directory: globs, or one template that renders a list
    /// (spec node-contracts D3). Checked after every attempt; a change
    /// outside the scope fails the node without a retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writes: Option<WriteScope>,
    /// At most this many files an attempt may change (within `writes` when
    /// it is declared, else anywhere in the tree).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_changed_files: Option<u32>,
    /// This node's own attempt reads outside text (its tools fetch a page,
    /// a script downloads a feed). Only on `agent_task` and `script` (V181).
    #[serde(default, skip_serializing_if = "is_false")]
    pub untrusted: bool,
    /// Why the author accepts that this node renders untrusted text and
    /// can still send outward (V179 is then not reported). 1 to 300
    /// characters (V181).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_untrusted: Option<String>,
    /// What a `human_review` gate does in an unattended run: `fail` (the
    /// default) or `{ decide: <option>, note? }`. Sits next to
    /// `auto_decide`, never inside it: that block is strict in older
    /// binaries. Additive to schema 2; an older apb drops it and waits for a
    /// person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattended: Option<UnattendedReview>,
    /// Branch-failure behavior of a forking node (issue #195). Absent: the
    /// `wait` default. Additive to schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<ForkSpec>,
    /// List mode on an `agent_task` or `script` (see [`crate::list`]): the
    /// step runs once per item. Additive to schema 2; no migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<crate::list::ListSpec>,
    /// The results this node's executions keep as snapshots (see
    /// [`crate::result_store`]): files by exact path or a glob in the last
    /// segment, in the working tree or the run directory. An empty list
    /// keeps the output and fields only. Additive to schema 2; an older apb
    /// drops it and takes no snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub results: Option<Vec<ResultDecl>>,
    /// A `human_review` or `publish` gate that only a person's channel may
    /// decide: the CLI at an interactive terminal outside a run step, or the
    /// dashboard with a signed-in browser session. Additive to schema 2; an
    /// older apb drops it and takes the gate's decision from any channel,
    /// which is why a run using it carries a run guard.
    #[serde(default, skip_serializing_if = "is_false")]
    pub person_only: bool,
    /// The results a `human_review` gate's approval is about (see
    /// [`Approves`]). Additive to schema 2; an older apb drops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approves: Option<Approves>,
    /// The approval a node that does work needs before it starts (see
    /// [`RequiresApproval`]). Additive to schema 2; an older apb drops it
    /// and runs the node without the check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_approval: Option<RequiresApproval>,
    /// An `agent_task` that reads earlier nodes' result snapshots through
    /// the engine's reader and backs its output with citations (see
    /// [`Evidence`]). Additive to schema 2; an older apb drops it, which is
    /// why a run using it carries a run guard.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
    #[serde(flatten)]
    pub kind: NodeKind,
}

/// An `agent_task`'s `evidence:` block: the nodes whose latest result
/// snapshots each attempt reads through an engine reading session, the
/// view kinds it may cite, and what an invalid claim does.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub from: Vec<String>,
    /// The view kinds the session serves and a claim may cite (`output`,
    /// `fields`, `file`, `records` or a record kind); absent: all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub claims: ClaimsRequirement,
    #[serde(default, skip_serializing_if = "is_default")]
    pub on_invalid: OnInvalidClaims,
    /// The characters the reader returns per attempt; absent: the
    /// reader's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_chars: Option<u64>,
}

/// Whether an attempt with `evidence` must write claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimsRequirement {
    Required,
    #[default]
    Optional,
}

/// What a claim that is not structurally valid does to its attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OnInvalidClaims {
    /// The node keeps its status; the claims are marked.
    #[default]
    Mark,
    /// The attempt fails (`check_rejected`) and retries with the problems.
    Fail,
}

/// A `human_review` gate's `approves:` block: the nodes whose latest result
/// snapshots a request of the gate is bound to, and the options that mean
/// approval.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Approves {
    /// The nodes whose snapshots the gate shows and binds.
    pub results: Vec<String>,
    /// The options that mean approval; absent: see
    /// [`Approves::approving_options`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
}

impl Approves {
    /// The options that mean approval for a gate declaring `gate_options`:
    /// the declared list, else `approve` when it is an effective option,
    /// else the gate's first effective option.
    pub fn approving_options(&self, gate_options: &[String]) -> Vec<String> {
        if let Some(o) = &self.options {
            return o.clone();
        }
        let effective = effective_review_options(gate_options);
        let approve = DEFAULT_REVIEW_OPTIONS[0];
        if effective.iter().any(|o| o == approve) {
            return vec![approve.to_string()];
        }
        effective.into_iter().take(1).collect()
    }
}

/// A node's `requires_approval:` block: the gate whose approval it needs,
/// and which of the gate's bound results.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RequiresApproval {
    pub gate: String,
    /// A subset of the gate's `approves.results`; absent: all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub live: ApprovalLive,
}

/// Whether a required approval also compares the bound files with the live
/// tree before the node starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalLive {
    /// Every bound file entry must still hash to its approved digest.
    #[default]
    Check,
    /// The node may act on live content that differs from what was approved.
    Ignore,
}

/// One entry of a node's `results:` list.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResultDecl {
    /// An exact relative path, or a glob whose `*` and `?` sit in the last
    /// segment only.
    pub path: String,
    #[serde(default, skip_serializing_if = "is_default")]
    pub scope: crate::result_store::ResultScope,
    #[serde(default, skip_serializing_if = "is_default")]
    pub format: crate::result_store::ResultFormat,
}

/// A node's `completion_check` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionCheckSetting {
    #[default]
    Auto,
    Off,
    /// Opt in to the enforce path (issue #165 Part 14.1): a confident "not
    /// a finished result" fails the attempt, consuming a retry. Acts only
    /// when the machine puts `completion_check` in enforce and a threshold
    /// is stored for the answering model; otherwise the same as `auto`.
    Enforce,
}

/// A node's `route` setting (issue #165 Part 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteSetting {
    #[default]
    Off,
    Auto,
}

/// A `human_review` node's `auto_decide` block (issue #165 Part 14.4).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AutoDecide {
    /// The options the engine may pick on its own: `needs_changes` only.
    pub allow: Vec<String>,
    /// The recommendation's confidence needed, in (0, 1]. Default 0.9.
    #[serde(default = "default_auto_decide_confidence")]
    pub min_confidence: f64,
}

fn default_auto_decide_confidence() -> f64 {
    0.9
}

/// The one option an `auto_decide` block may allow.
pub const AUTO_DECIDE_ALLOWED: &str = "needs_changes";

/// A `human_review` node's `unattended` outcome: in YAML either the word
/// `fail` or a `{ decide: <option>, note? }` mapping. Any other shape is
/// refused, never dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnattendedReview {
    /// The unattended run fails at the gate (`hitl_required`).
    Fail,
    /// The unattended run decides the gate with a declared option.
    Decide(UnattendedDecide),
}

/// The `{ decide, note }` form of [`UnattendedReview`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UnattendedDecide {
    /// The option the gate is decided with; must be a declared option.
    pub decide: String,
    /// The decision's note; absent gives an empty note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl UnattendedReview {
    /// The word of the `fail` form.
    pub const FAIL: &'static str = "fail";

    /// The option an unattended run decides with, if any.
    pub fn decide(&self) -> Option<&UnattendedDecide> {
        match self {
            UnattendedReview::Fail => None,
            UnattendedReview::Decide(d) => Some(d),
        }
    }
}

impl Serialize for UnattendedReview {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            UnattendedReview::Fail => s.serialize_str(Self::FAIL),
            UnattendedReview::Decide(d) => d.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for UnattendedReview {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = UnattendedReview;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "`unattended: fail` or `unattended: { decide: <option>, note: <text> }`",
                )
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if v == UnattendedReview::FAIL {
                    Ok(UnattendedReview::Fail)
                } else {
                    Err(E::custom(format!(
                        "unknown `unattended` value `{v}`: expected `fail` or `{{ decide: <option> }}`"
                    )))
                }
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                UnattendedDecide::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(UnattendedReview::Decide)
            }
        }
        d.deserialize_any(V)
    }
}

/// The decision-model mode a playbook opts a use into (`defaults.retry_advice`,
/// `supervisor.pre_triage`, issue #165 Part 14). Only `enforce` changes
/// anything, and only where the machine enables the use in enforce too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionOptIn {
    #[default]
    Advise,
    Enforce,
}

/// Post-agent success gate on an `agent_task` node (spec 6.2, plus issue 45
/// finding 1). Two shapes are accepted:
///
/// - a bare string names a deterministic `sh` script under the version's
///   `scripts/`; a non-zero exit fails the node even when the agent reported
///   success (the original `success_check` behavior, kept for backward
///   compatibility).
/// - `{ marker: "<literal string>" }` requires the literal marker string to be
///   present in the node output; a success report whose output lacks the
///   marker is rejected. This defends against a long-running orchestrator that
///   exits early at its first wait phase and records interim text as success
///   (issue 45): the completion marker is emitted only on genuine completion.
///
/// `untagged` so the bare-string form deserializes unchanged; a map is matched
/// against the `Marker` and `Scoped` forms, each refusing a key it does not
/// know, so a map mixing the forms (`{ marker, scope }`) or naming an
/// unknown key fails to parse instead of dropping the rest.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged, from = "SuccessCheckForm")]
pub enum SuccessCheck {
    /// Deterministic sh-script check: path (relative to the version's
    /// `scripts/`) whose non-zero exit fails the node.
    Script(String),
    /// Completion-marker check: the literal `marker` string must appear in the
    /// node output, otherwise the reported success is rejected.
    Marker { marker: String },
    /// The script form with the files it reads: `{ script, scope }`. The
    /// script runs as in [`SuccessCheck::Script`]; `scope` (globs relative
    /// to the tree the check runs in) is what its passing result is bound
    /// to, so the run outcome shows the pass as stale once a later node
    /// changes a file in it, and as still current after an edit elsewhere
    /// (spec 2026-11-03-evidence-freshness-design, V163).
    Scoped {
        script: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<Vec<String>>,
        /// Run the check once before the first attempt of an effect scope,
        /// as an observation: a check that changes the tree fails the node,
        /// a check that passes before the agent ran decides the node
        /// (spec node-contracts D4).
        #[serde(default, skip_serializing_if = "is_false")]
        prove_fails_first: bool,
        /// What a green proof means: `fail` (the default, the pass proves
        /// nothing and the node fails as needing a look) or `skip` (the
        /// node settles as already done).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_green_before: Option<OnGreenBefore>,
    },
}

/// What a green proof before the work means (spec node-contracts D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnGreenBefore {
    /// The node fails: a pass after the agent ran would prove nothing.
    #[default]
    Fail,
    /// The node settles `succeeded` as already done, without the agent.
    Skip,
}

/// The shapes a `success_check` is read from: the same as [`SuccessCheck`],
/// with the map forms closed to unknown keys.
#[derive(Deserialize)]
#[serde(untagged)]
enum SuccessCheckForm {
    Script(String),
    Marker(MarkerForm),
    Scoped(ScopedForm),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkerForm {
    marker: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopedForm {
    script: String,
    #[serde(default)]
    scope: Option<Vec<String>>,
    #[serde(default)]
    prove_fails_first: bool,
    #[serde(default)]
    on_green_before: Option<OnGreenBefore>,
}

impl From<SuccessCheckForm> for SuccessCheck {
    fn from(form: SuccessCheckForm) -> Self {
        match form {
            SuccessCheckForm::Script(path) => SuccessCheck::Script(path),
            SuccessCheckForm::Marker(MarkerForm { marker }) => SuccessCheck::Marker { marker },
            SuccessCheckForm::Scoped(ScopedForm {
                script,
                scope,
                prove_fails_first,
                on_green_before,
            }) => SuccessCheck::Scoped {
                script,
                scope,
                prove_fails_first,
                on_green_before,
            },
        }
    }
}

impl SuccessCheck {
    /// The script path when this is the sh-script form, else `None`.
    pub fn script_path(&self) -> Option<&str> {
        match self {
            SuccessCheck::Script(path) | SuccessCheck::Scoped { script: path, .. } => Some(path),
            SuccessCheck::Marker { .. } => None,
        }
    }

    /// The globs a script check declares it reads; empty when it declares
    /// none (and for the marker form).
    pub fn scope(&self) -> &[String] {
        match self {
            SuccessCheck::Scoped { scope, .. } => scope.as_deref().unwrap_or(&[]),
            _ => &[],
        }
    }

    /// What a green proof decides, when this check proves first: the
    /// script form with `prove_fails_first: true` only.
    pub fn prove(&self) -> Option<OnGreenBefore> {
        match self {
            SuccessCheck::Scoped {
                prove_fails_first: true,
                on_green_before,
                ..
            } => Some(on_green_before.unwrap_or_default()),
            _ => None,
        }
    }

    /// The completion marker when this is the marker form, else `None`.
    pub fn marker(&self) -> Option<&str> {
        match self {
            SuccessCheck::Marker { marker } => Some(marker),
            SuccessCheck::Script(_) | SuccessCheck::Scoped { .. } => None,
        }
    }
}

/// The decisions a `human_review` gate offers when it declares none.
pub const DEFAULT_REVIEW_OPTIONS: [&str; 2] = ["approve", "reject"];

/// The decisions a `human_review` gate actually offers: its declared
/// `options`, or [`DEFAULT_REVIEW_OPTIONS`] when it declares none. The one
/// reading every surface (the review event, `pending_review`, the owner
/// instruction) uses, so a gate without options still shows buttons.
pub fn effective_review_options(options: &[String]) -> Vec<String> {
    if options.is_empty() {
        DEFAULT_REVIEW_OPTIONS
            .iter()
            .map(|s| s.to_string())
            .collect()
    } else {
        options.to_vec()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeKind {
    Start,
    AgentTask {
        prompt: String,
        /// Profile reference (schema 2) - the only executor binding. The
        /// string YAML form (`profile: name`) is parsed as a ref with
        /// `scope: auto`; a missing profile falls back to `defaults.profile`.
        #[serde(default)]
        profile: Option<QualifiedProfileRef>,
        #[serde(default)]
        max_retries: Option<u32>,
        /// The wait before each ordinary retry ([`RetryDelay`]); wins over
        /// `defaults.retry_delay`. Not allowed on a list node.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_delay: Option<RetryDelay>,
        #[serde(default)]
        timeout_seconds: Option<u64>,
        #[serde(default)]
        workdir: Option<String>,
        /// The node's isolation (`apb_core::isolation`): the level, the
        /// network and the extra paths. `None` and `none` run unchanged.
        #[serde(default)]
        isolation: Option<IsolationSpec>,
        /// Connector bindings for this node (spec
        /// 2026-07-18-connectors-design section 5): additive to schema 2, so
        /// an old playbook without the field parses unchanged. Only
        /// `agent_task` carries connectors - `NodeKind::connector_bindings`
        /// returns an empty slice for every other kind.
        #[serde(default)]
        connectors: Vec<ConnectorBinding>,
        /// Interactive node (spec 2026-07-20): the agent may ask the user a
        /// question mid-run. Only meaningful on `agent_task`. Default false.
        #[serde(default)]
        interactive: bool,
        /// Who may answer an interactive node's questions. `human`: the
        /// supervisor must relay the question to the user and relay the answer
        /// back verbatim. `supervisor`: the supervisor may answer on its own
        /// judgment. Default `human`. Serialized only when non-default.
        #[serde(default, skip_serializing_if = "AnswerBy::is_default")]
        answer_by: AnswerBy,
        /// Wait budget for a pending question. `None` (default) waits forever,
        /// like human_review. On expiry the engine answers with `default_answer`
        /// (`answered_by: "timeout"`); expiry without a `default_answer` fails
        /// the attempt.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question_timeout_seconds: Option<u64>,
        /// The answer supplied automatically when `question_timeout_seconds`
        /// elapses. Requires `question_timeout_seconds` (validator V32).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_answer: Option<String>,
        /// Require an explicit verdict from the agent (spec 2026-08-05 section
        /// 2.2). With this set, the attempt must record its result in the
        /// per-attempt status file (`APB_STATUS_FILE`): a process that ends
        /// without a valid verdict is classified `interrupted`, consumes a
        /// retry, and the next attempt is told a previous attempt was cut off
        /// mid-work. Default `false` keeps the documented text-report contract.
        /// Falls back to `defaults.require_verdict` when unset here.
        #[serde(default, skip_serializing_if = "is_false")]
        require_verdict: bool,
        /// Warm session handoff (issue #67 item 1): the id of an earlier
        /// agent_task whose agent session this node's first attempt continues,
        /// sending this node's prompt as the next message instead of starting
        /// a fresh agent. Warm only when the source's session is known, the
        /// executor (agent and model) is the same, the agent can resume a
        /// session and both nodes run in the same directory; otherwise the
        /// node starts cold, as without the field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        continue_session: Option<ContinueSession>,
        /// Protected paths (C6): globs, relative to the node's working
        /// directory, of files an attempt must not change. The engine
        /// snapshots the matching files before every attempt and compares
        /// them after it; a change fails the attempt with `protected path
        /// modified: <path>` (a normal retry) and the files are restored from
        /// the snapshot before anything else runs. Paths git ignores are not
        /// covered. Empty (the default) checks nothing.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        protect: Vec<String>,
        /// Who reads this node's output (see [`Audience`]). Absent: agents.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audience: Option<Audience>,
    },
    Script {
        script: String,
        runner: String,
        #[serde(default)]
        timeout_seconds: Option<u64>,
        /// The directory the script runs in (issue #67 item 4), a template like
        /// the agent_task `workdir`. Absent: the execution root.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workdir: Option<String>,
    },
    Prompt {
        prompt: String,
    },
    Condition {
        #[serde(default)]
        max_loops: Option<u32>,
    },
    HumanReview {
        /// The decisions a reviewer can pick. Optional: an empty or absent list
        /// means [`DEFAULT_REVIEW_OPTIONS`]; read it through
        /// [`effective_review_options`], never directly.
        #[serde(default)]
        options: Vec<String>,
        /// Optional guidance shown to the reviewer at the gate (issue #102.9),
        /// rendered into the owner-facing review instruction above the
        /// options. Template placeholders inside are NOT rendered - the text
        /// is surfaced literally, same as the option strings themselves.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        /// Values the reviewer fills or corrects (people-in-the-loop D3). With
        /// any, the gate's output is one JSON object: `decision` and every field.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fields: Vec<crate::review_form::ReviewField>,
        /// Earlier outputs shown above the options, rendered once per request.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        show: Vec<crate::review_form::ShowEntry>,
        /// Options the gate withholds when the decision's scope is larger
        /// (people-in-the-loop D2). Absent: every option is offered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_scope: Option<crate::review_form::MaxScope>,
    },
    Wait {
        wait_for: WaitFor,
        timeout_seconds: u64,
        #[serde(default)]
        scope: Option<String>,
    },
    Finish {
        outcome: Outcome,
        /// Optional finish prompt (spec B). When set, an agent composes the run
        /// answer from the accumulated run context; the agent's output becomes
        /// this node's output. Absent -> instant, free, empty output (unchanged).
        #[serde(default)]
        prompt: Option<String>,
        /// Profile binding for the finish agent (spec B). Meaningful only with
        /// `prompt`; falls back to `defaults.profile`. Validator V21 errors on a
        /// profile without a prompt (a binding that can never execute).
        #[serde(default)]
        profile: Option<QualifiedProfileRef>,
        /// Who reads the composed answer (see [`Audience`]). Absent: people.
        /// Meaningful only with `prompt` (V101).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audience: Option<Audience>,
    },
    Playbook {
        /// The child playbook to run (spec C). `scope: auto` resolves the
        /// parent's origin registry first, then global.
        playbook: QualifiedPlaybookRef,
        /// Template rendered with the parent run's context; the result becomes
        /// the child run's `instruction` (Part A precedence: this explicit value
        /// wins over the child's draft). Absent -> the child falls back to its
        /// own draft.
        #[serde(default)]
        instruction: Option<String>,
        /// What the node's output is: the child's answer text (default) or
        /// a JSON object of its projected run outputs.
        #[serde(
            default,
            skip_serializing_if = "crate::run_outputs::ChildOutput::is_answer"
        )]
        output: crate::run_outputs::ChildOutput,
    },
    // --- issue #165 Part 5: the judge node --------------------------------
    /// Asks a decision model typed questions over a small named state and
    /// publishes the answers as a compact JSON object (see
    /// [`crate::judge`]). Routes on the answer only when the machine's
    /// `judge_node` use is at `enforce`; otherwise, and whenever no usable
    /// answer comes back, it applies `on_unavailable`. Additive to schema 2;
    /// older binaries reject the node type.
    Judge {
        /// Named state fields, each a template rendered like a prompt.
        #[serde(default)]
        state: crate::judge::OrderedMap<String>,
        /// The questions, a map from id to question.
        #[serde(default)]
        questions: crate::judge::JudgeQuestions,
        /// How an answer becomes an output value, by question id.
        #[serde(default, skip_serializing_if = "crate::judge::OrderedMap::is_empty")]
        thresholds: crate::judge::OrderedMap<crate::judge::JudgeThreshold>,
        /// What the node does without a usable answer; absent means `fail`
        /// (and a validator warning).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_unavailable: Option<crate::judge::JudgeFallback>,
        /// The profile an `emulate` fallback runs (falls back to
        /// `defaults.profile`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<QualifiedProfileRef>,
    },
    // --- end judge node ----------------------------------------------------
    /// Pushes the commits a node made to a remote branch, after a person
    /// consented to the exact plan (see [`crate::publish`]). The remote is
    /// pinned before the first acting node runs. Additive to schema 2; older
    /// binaries reject the node type.
    Publish {
        /// The `agent_task` or `script` node whose commits are published.
        from: String,
        /// A remote of the repository, by name.
        remote: String,
        /// The remote branch, a template over `params.*`, `run.id` and node
        /// outputs. Absent: the branch `from` committed on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        /// The push's own bound; default 300, at most 3600.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<u64>,
        /// Guidance for the person, shown literally.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
}

/// `wait_for: { type: inbox, ... }` (see [`crate::inbox_wait`] for the
/// wait's site, binding and matching).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InboxWait {
    pub connector: String,
    pub account: String,
    /// Conditions the event meets (all of them). Empty: every event.
    #[serde(default, rename = "match", skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
    /// Stored event types that match (`InboxEvent.event_type`). Empty:
    /// every type, typed or not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<String>,
    /// The fields of the matching event the output keeps. Empty: the
    /// output holds `seq`, `received_at` and `type` only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub take: Vec<Take>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    /// A dot path into the body (`pull_request.number`); a numeric
    /// segment indexes an array.
    pub path: String,
    /// A template over `params.*` and `nodes.<id>.output[.<field>]`,
    /// rendered once per visit. The body value matches when its text
    /// equals the rendering: a string as it is, anything else as compact
    /// JSON (so `equals: "42"` matches the number 42).
    pub equals: String,
}

/// One declared output field read out of the matching event's body.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Take {
    /// The output key, read later as `nodes.<wait>.output.<name>`.
    pub name: String,
    /// A path in the baseline observation grammar
    /// (`crate::baseline::extract::parse_path`), without a `[]` segment.
    pub path: String,
    /// `field` (the default: one string, bool or number) or `number`.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<crate::baseline::ObservationType>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WaitFor {
    Timer {
        seconds: u64,
    },
    Webhook {
        key: String,
    },
    /// The first matching event stored in a connector account's inbox
    /// (see [`crate::inbox_wait`]). Boxed: it is much larger than the
    /// other two.
    Inbox(Box<InboxWait>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    Failure,
}

/// Who reads what a node writes. `people`: the output (a message, a PR
/// description, a closing answer) is for a person, so the prompt carries
/// apb's writing brief. `agents`: it is read by the next step only. An
/// `agent_task` is `agents` unless it says otherwise; a `finish` with a
/// `prompt` is `people` unless it says otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    People,
    Agents,
}

/// Who may answer an interactive `agent_task` node's questions (spec
/// 2026-07-20-interactive-nodes). `Human` (default): the supervisor must
/// relay the question to the user and relay the answer back verbatim.
/// `Supervisor`: the supervisor may answer on its own judgment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerBy {
    #[default]
    Human,
    Supervisor,
}

impl AnswerBy {
    /// For `skip_serializing_if`: the default (`Human`) is omitted from
    /// serialized YAML/JSON, matching the schema's minimal-output style.
    pub fn is_default(&self) -> bool {
        matches!(self, AnswerBy::Human)
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            AnswerBy::Human => "human",
            AnswerBy::Supervisor => "supervisor",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Edge {
    /// An optional authored id (`[a-z0-9][a-z0-9_-]*`, at most 64
    /// characters, unique among the playbook's edges; validator V121). It
    /// gives the edge a stable address (`id:<id>`, see
    /// [`crate::edge_address`]); an edge without one is addressed by its ends
    /// and its position among the id-less edges with those ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub condition: Option<EdgeCondition>,
    #[serde(default)]
    pub fallback: bool,
    #[serde(default)]
    /// `all` | `any` ([`JoinMode`]); kept as the raw string so the validator
    /// can name a value that is neither (V36).
    pub join: Option<String>,
    /// Bounded-loop cap (spec 2026-07-20-run-reliability): the maximum number
    /// of times this edge may be traversed in a run. A cycle is legal only when
    /// it contains at least one edge carrying this field (validator V11). Once
    /// the run has traversed this edge `max_traversals` times, edge selection
    /// treats it as non-matching, so the run takes an alternative edge or hits
    /// the existing no-edge behavior. `None` - unbounded (a plain edge). A value
    /// of 0 is rejected (validator V30).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_traversals: Option<u32>,
    /// What the join this edge feeds requires of its branches (issue #195).
    /// Only valid on an edge into a node that synchronizes, and not with
    /// `join: any` (validator V79). Absent: the join judges by its mode alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require: Option<JoinRequire>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EdgeCondition {
    NodeStatus {
        node: String,
        equals: StatusEq,
    },
    ReviewStatus {
        equals: String,
    },
    OutputMatch {
        node: String,
        pattern: String,
    },
    /// Structured-verdict routing (spec 2026-08-05 section 2.5): the source
    /// node's output is parsed as JSON and ONE top-level field is compared to
    /// `equals` as a string. The intended producer is an agent's status file
    /// (`APB_STATUS_FILE`), whose `outputs` object becomes the node output as
    /// compact JSON, so a route can read a verdict the agent wrote deliberately
    /// instead of substring-matching prose.
    ///
    /// Every shape the condition cannot read is a NON-match, never an error: an
    /// output that is not JSON or not a JSON object, an absent field, and a value
    /// with no unambiguous string form (null, array, object). Strings, booleans
    /// and numbers compare by their JSON textual form, exactly (no substring, no
    /// case folding - that is what `OutputMatch` is for).
    OutputField {
        node: String,
        field: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        equals: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lt: Option<Threshold>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lte: Option<Threshold>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gt: Option<Threshold>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gte: Option<Threshold>,
    },
    // --- issue #165 Part 7: the judge edge condition -------------------------
    /// Matches once the last `rounds` successful visits of `node` each output
    /// only keys that an earlier successful visit of this run had already
    /// output. Everything ever output counts as seen. The fold lives in
    /// [`crate::loop_items`]; failed, timed-out and cancelled visits are not
    /// passed in at all. YAML:
    /// `{ type: no_new_items, node: hunt, field: findings, key: id, rounds: 2 }`.
    NoNewItems {
        node: String,
        field: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        rounds: u32,
    },
    /// A yes/no question to a decision model about the SOURCE node's output
    /// (its only state, with the source's title as `step`), asked once when
    /// the source finishes, together with every other judge edge of that
    /// node, and journaled before routing. The edge matches when the answer's
    /// probability is at least `min_p`; without a usable answer (no provider,
    /// the `judge_edge` use below enforce, an error) it matches exactly when
    /// `on_unavailable` is true. `on_unavailable` is mandatory (validator
    /// V59); it is optional here only so a missing value is a validation
    /// error rather than a parse error.
    Judge {
        question: String,
        min_p: crate::judge::Probability,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_unavailable: Option<bool>,
    },
    // --- end judge edge condition ----------------------------------------------
}

/// One top-level field of a node output that parses as a JSON object, as the
/// string an [`EdgeCondition::OutputField`] compares against and a
/// `{{nodes.<id>.output.<field>}}` template renders (spec 2026-08-05 section
/// 2.5). `None` for every shape that cannot be read as one unambiguous string:
/// output that is not JSON, JSON that is not an object, an absent field, and a
/// value that is null, an array or an object. A string is taken verbatim; a bool
/// and a number take their JSON textual form (`true`, `3`, `3.5`).
///
/// Total by construction, because neither a routing decision nor a prompt render
/// may panic on whatever an agent happened to print: for the edge an unreadable
/// output simply means the condition does not apply, and for a template it
/// renders as the empty string, exactly like every other unresolved reference.
///
/// Lives beside the variant so the two consumers (edge selection in
/// `apb-engine::parallel`, template rendering in `apb-engine::context`) and the
/// validator grammar that admits the template form share one definition of what
/// "one top-level field" means.
pub fn output_field_value(output: &str, field: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(output).ok()?;
    match parsed.as_object()?.get(field)? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Null | serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            None
        }
    }
}

/// A numeric threshold of an `output_field` condition (`lt: 80`). Compared
/// and hashed by its bits, so an edge condition carrying one can still be a
/// routing key, exactly like [`crate::judge::Probability`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Threshold(pub f64);

impl PartialEq for Threshold {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}
impl Eq for Threshold {}
impl std::hash::Hash for Threshold {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.0.to_bits().hash(h);
    }
}

/// The one comparator of an [`EdgeCondition::OutputField`] condition.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldCompare<'a> {
    Equals(&'a str),
    Lt(f64),
    Lte(f64),
    Gt(f64),
    Gte(f64),
}

impl FieldCompare<'_> {
    /// The condition key that carries it: `equals`, `lt`, `lte`, `gt` or
    /// `gte`.
    pub fn key(&self) -> &'static str {
        match self {
            FieldCompare::Equals(_) => "equals",
            FieldCompare::Lt(_) => "lt",
            FieldCompare::Lte(_) => "lte",
            FieldCompare::Gt(_) => "gt",
            FieldCompare::Gte(_) => "gte",
        }
    }

    /// The threshold of a numeric comparator; `None` for `equals`.
    pub fn threshold(&self) -> Option<f64> {
        match self {
            FieldCompare::Equals(_) => None,
            FieldCompare::Lt(t)
            | FieldCompare::Lte(t)
            | FieldCompare::Gt(t)
            | FieldCompare::Gte(t) => Some(*t),
        }
    }

    /// The label a graph shows for an edge reading `field`: `field: x`
    /// for `equals`, `field < 80` (and `<=`, `>`, `>=`) for a threshold,
    /// the number in Rust's shortest form (the dashboard's `edgeLabel`
    /// writes the same).
    pub fn label(&self, field: &str) -> String {
        let op = match self {
            FieldCompare::Equals(e) => return format!("{field}: {e}"),
            FieldCompare::Lt(_) => "<",
            FieldCompare::Lte(_) => "<=",
            FieldCompare::Gt(_) => ">",
            FieldCompare::Gte(_) => ">=",
        };
        format!("{field} {op} {}", self.threshold().unwrap_or_default())
    }

    /// The comparator as a routing key names it: ``equals=`x` `` or
    /// `lt=80`.
    pub fn route_key(&self) -> String {
        match self {
            FieldCompare::Equals(e) => format!("equals=`{e}`"),
            _ => format!("{}={}", self.key(), self.threshold().unwrap_or_default()),
        }
    }
}

impl EdgeCondition {
    /// Whether the condition reads the result of `node` (its status or its
    /// output). A `review_status` or a `judge` condition reads its own
    /// source's decision or output, never a named node, so it reads none.
    pub fn reads(&self, node: &str) -> bool {
        match self {
            EdgeCondition::NodeStatus { node: n, .. }
            | EdgeCondition::OutputMatch { node: n, .. }
            | EdgeCondition::OutputField { node: n, .. }
            | EdgeCondition::NoNewItems { node: n, .. } => n == node,
            EdgeCondition::ReviewStatus { .. } | EdgeCondition::Judge { .. } => false,
        }
    }

    /// How many of `equals`, `lt`, `lte`, `gt`, `gte` an `output_field`
    /// condition carries; 0 for any other variant.
    pub fn comparator_count(&self) -> usize {
        let EdgeCondition::OutputField {
            equals,
            lt,
            lte,
            gt,
            gte,
            ..
        } = self
        else {
            return 0;
        };
        usize::from(equals.is_some())
            + [lt, lte, gt, gte]
                .into_iter()
                .filter(|t| t.is_some())
                .count()
    }

    /// The one comparator of an `output_field` condition; `None` for any
    /// other variant and for zero or several comparators (V169).
    pub fn field_compare(&self) -> Option<FieldCompare<'_>> {
        let EdgeCondition::OutputField {
            equals,
            lt,
            lte,
            gt,
            gte,
            ..
        } = self
        else {
            return None;
        };
        if self.comparator_count() != 1 {
            return None;
        }
        if let Some(e) = equals {
            return Some(FieldCompare::Equals(e));
        }
        lt.map(|t| FieldCompare::Lt(t.0))
            .or(lte.map(|t| FieldCompare::Lte(t.0)))
            .or(gt.map(|t| FieldCompare::Gt(t.0)))
            .or(gte.map(|t| FieldCompare::Gte(t.0)))
    }
}

/// Whether field `field` of `output` satisfies `cmp`. `Equals` is today's
/// `output_field_value(..) == equals`. A threshold reads the field with
/// [`crate::output_contract::numeric`]; anything it cannot read is a
/// non-match, never an error.
pub fn output_field_matches(output: &str, field: &str, cmp: &FieldCompare<'_>) -> bool {
    match cmp {
        FieldCompare::Equals(equals) => {
            output_field_value(output, field).is_some_and(|v| v == *equals)
        }
        FieldCompare::Lt(t) => threshold_matches(output, field, |v| v < *t),
        FieldCompare::Lte(t) => threshold_matches(output, field, |v| v <= *t),
        FieldCompare::Gt(t) => threshold_matches(output, field, |v| v > *t),
        FieldCompare::Gte(t) => threshold_matches(output, field, |v| v >= *t),
    }
}

/// The comparison of the field's numeric reading against a threshold.
fn threshold_matches(output: &str, field: &str, f: impl Fn(f64) -> bool) -> bool {
    output_field_number(output, field).is_some_and(f)
}

/// The numeric reading of `field` in a JSON-object output, as a threshold
/// edge compares it ([`crate::output_contract::numeric`] over the raw
/// value); `None` when the output, the field or the number cannot be read.
pub fn output_field_number(output: &str, field: &str) -> Option<f64> {
    let parsed: serde_json::Value = serde_json::from_str(output).ok()?;
    crate::output_contract::numeric(parsed.as_object()?.get(field)?)
}

/// The text a `{{nodes.<id>.output.<field>}}` template renders: what
/// [`output_field_value`] returns, plus an array or an object as compact
/// JSON. Edge conditions keep [`output_field_value`].
pub fn output_field_text(output: &str, field: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(output).ok()?;
    let value = parsed.as_object()?.get(field)?;
    match value {
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            serde_json::to_string(value).ok()
        }
        _ => output_field_value(output, field),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusEq {
    Success,
    Failure,
    /// The node's latest execution ended stalled (the same rejection
    /// repeated `stall_after` times in a row). The node's status stays
    /// `failed` in the journal; this label only routes.
    Stalled,
}

/// What `run.previous_success.*` renders when no earlier run of this
/// playbook succeeded. Additive to schema 2; no migration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreviousSuccessBlock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_none: Option<WhenNone>,
}

/// The times a run renders when there is no earlier success: a literal
/// RFC 3339 time or a template over `params.*` only. `id` and node outputs
/// render empty then.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WhenNone {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

/// The template-bearing texts of a playbook as `(owner node id, text)` pairs.
/// The single place that knows which node kinds carry a template, so V13 and
/// V38 always scan exactly the same texts, and the readers of earlier runs
/// (`crate::previous_success`) can use it without reaching into the
/// validator.
pub fn template_texts(playbook: &Playbook) -> Vec<(&str, &str)> {
    // A judge node's state fields are templates too (issue #165 Part 5).
    let judge_state = playbook.nodes.iter().flat_map(|n| match &n.kind {
        NodeKind::Judge { state, .. } => state
            .iter()
            .map(|(_, text)| (n.id.as_str(), text.as_str()))
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    });
    // A review gate's field defaults are templates over earlier outputs
    // (people-in-the-loop D3): rendered once per request.
    let field_defaults = playbook.nodes.iter().flat_map(|n| match &n.kind {
        NodeKind::HumanReview { fields, .. } => fields
            .iter()
            .filter_map(|f| {
                f.default
                    .as_ref()
                    .filter(|d| d.contains("{{"))
                    .map(|d| (n.id.as_str(), d.as_str()))
            })
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    });
    // An inbox wait's condition texts are templates over `params.*` and
    // node outputs, rendered once per visit (inbox-waits D4 "Schema"),
    // so V13 resolves their references.
    let inbox_conditions = playbook.nodes.iter().flat_map(|n| match &n.kind {
        NodeKind::Wait {
            wait_for: WaitFor::Inbox(w),
            ..
        } => w
            .conditions
            .iter()
            .map(|c| (n.id.as_str(), c.equals.as_str()))
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    });
    playbook
        .nodes
        .iter()
        .filter_map(|n| {
            let text = match &n.kind {
                NodeKind::AgentTask { prompt, .. } | NodeKind::Prompt { prompt } => prompt.as_str(),
                NodeKind::Playbook {
                    instruction: Some(instruction),
                    ..
                } => instruction.as_str(),
                NodeKind::Finish {
                    prompt: Some(prompt),
                    ..
                } => prompt.as_str(),
                _ => return None,
            };
            Some((n.id.as_str(), text))
        })
        .chain(judge_state)
        .chain(field_defaults)
        .chain(inbox_conditions)
        .collect()
}

/// The `show` texts of a playbook's review gates as `(owner node id,
/// text)` pairs (people-in-the-loop D3): shown to a person, never passed
/// on, so they resolve like templates (V13) but are not part of a node's
/// own prompt texts.
pub fn review_show_texts(playbook: &Playbook) -> Vec<(&str, &str)> {
    playbook
        .nodes
        .iter()
        .flat_map(|n| match &n.kind {
            NodeKind::HumanReview { show, .. } => show
                .iter()
                .map(|s| (n.id.as_str(), s.text.as_str()))
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect()
}

/// The `workdir` templates of a playbook as `(owner node id, text)` pairs.
pub fn workdir_texts(playbook: &Playbook) -> Vec<(&str, &str)> {
    playbook
        .nodes
        .iter()
        .filter_map(|n| n.kind.workdir_template().map(|w| (n.id.as_str(), w)))
        .collect()
}

/// The declared cache key templates of a playbook (issue #67 item 6) as
/// `(owner node id, text)` pairs.
pub fn cache_key_texts(playbook: &Playbook) -> Vec<(&str, &str)> {
    playbook
        .nodes
        .iter()
        .filter_map(|n| n.cache_key_template().map(|k| (n.id.as_str(), k)))
        .collect()
}
#[cfg(test)]
mod tests {
    fn session_playbook(field: &str) -> Result<Playbook, String> {
        Playbook::from_yaml(&format!(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndefaults: {{ profile: dev }}\nnodes:\n  - {{ id: start, type: start }}\n  - {{ id: a, type: agent_task, prompt: x }}\n  - {{ id: b, type: agent_task, prompt: y, continue_session: {field} }}\n  - {{ id: done, type: finish, outcome: success }}\nedges:\n  - {{ from: start, to: a }}\n  - {{ from: a, to: b }}\n  - {{ from: b, to: done }}\n"
        ))
        .map_err(|e| e.to_string())
    }

    fn continue_session_of(pb: &Playbook) -> Option<ContinueSession> {
        pb.nodes.iter().find_map(|n| match &n.kind {
            NodeKind::AgentTask {
                continue_session, ..
            } if n.id == "b" => continue_session.clone(),
            _ => None,
        })
    }

    /// A bare id reads as a continuation and writes back as the bare id, so
    /// the digest of every existing definition is unchanged; an explicit
    /// `mode: continue` writes as the bare id too.
    #[test]
    fn a_bare_continue_session_round_trips_as_a_string() {
        for field in ["a", "{ from: a, mode: continue }", "{ from: a }"] {
            let pb = session_playbook(field).unwrap();
            let cs = continue_session_of(&pb).expect("the field must read");
            assert_eq!(cs.from(), "a");
            assert!(!cs.forks());
            let yaml = yaml_serde::to_string(&pb).unwrap();
            assert!(yaml.contains("continue_session: a\n"), "{field}: {yaml}");
            assert!(!yaml.contains("mode:"), "{field}: {yaml}");
        }
    }

    /// The object form reads `fork` and `continue`; a fork writes back as
    /// the object and reads the same again.
    #[test]
    fn the_object_form_reads_fork_and_continue() {
        let pb = session_playbook("{ from: a, mode: fork }").unwrap();
        let cs = continue_session_of(&pb).unwrap();
        assert_eq!(cs.from(), "a");
        assert!(cs.forks());
        assert_eq!(cs.mode, SessionMode::Fork);
        let yaml = yaml_serde::to_string(&pb).unwrap();
        let again = Playbook::from_yaml(&yaml).unwrap();
        assert_eq!(continue_session_of(&again), Some(cs));
        let cont = session_playbook("{ from: a, mode: continue }").unwrap();
        assert_eq!(
            continue_session_of(&cont).unwrap().mode,
            SessionMode::Continue
        );
    }

    /// An unknown mode or an unknown key of the object form is a parse
    /// error.
    #[test]
    fn an_unknown_mode_is_a_parse_error() {
        assert!(session_playbook("{ from: a, mode: branch }").is_err());
        assert!(session_playbook("{ from: a, mode: fork, extra: 1 }").is_err());
        assert!(session_playbook("{ mode: fork }").is_err());
    }

    /// A playbook with a `concurrency:` block reads it; one without reads
    /// `None`.
    #[test]
    fn a_playbook_reads_its_concurrency_block() {
        let pb = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nconcurrency: { key: \"{{params.a}}\", on_busy: refuse }\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n",
        )
        .unwrap();
        let block = pb
            .concurrency
            .as_ref()
            .expect("the concurrency block must read");
        assert_eq!(block.key.as_deref(), Some("{{params.a}}"));
        assert_eq!(block.on_busy, crate::concurrency::OnBusy::Refuse);
        let plain = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n",
        )
        .unwrap();
        assert!(plain.concurrency.is_none());
    }

    #[test]
    fn a_playbook_reads_its_health_block() {
        let pb = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nhealth:\n  consecutive_failures: 3\n  failure_rate: { at_least: 0.5, window: 10, min_runs: 5 }\n  overdue: 26h\n  on_trip: hold\n  cooldown: 24h\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n",
        )
        .unwrap();
        let h = pb.health.as_ref().expect("the health block must read");
        assert_eq!(h.consecutive_failures, Some(3));
        assert_eq!(h.overdue.as_deref(), Some("26h"));
        assert_eq!(h.on_trip, crate::health::OnTrip::Hold);
        assert_eq!(h.failure_rate.as_ref().map(|f| f.window), Some(10));
        let bad = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nhealth: { overdue: 26h, extra: 1 }\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n",
        );
        assert!(bad.is_err(), "an unknown health field is refused");
    }

    /// A bare-string binding still round-trips to the bare string; a
    /// binding marked `untrusted` round-trips as an object and an older
    /// apb's object without the key reads as not untrusted.
    #[test]
    fn a_connector_binding_round_trips_its_untrusted_marker() {
        let pb = |bindings: &str| {
            Playbook::from_yaml(&format!(
                "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndefaults: {{ profile: dev }}\nnodes:\n  - {{ id: start, type: start }}\n  - {{ id: w, type: agent_task, prompt: p, connectors: {bindings} }}\n  - {{ id: done, type: finish, outcome: success }}\nedges:\n  - {{ from: start, to: w }}\n  - {{ from: w, to: done }}\n"
            ))
            .unwrap()
        };
        // The bare string keeps its shorthand.
        let plain = pb("[{ name: gh }]");
        let yaml = yaml_serde::to_string(&plain).unwrap();
        assert!(
            yaml.contains("- gh") || yaml.contains("connector:\n      - gh"),
            "{yaml}"
        );
        assert!(!yaml.contains("untrusted"), "{yaml}");

        // An `untrusted: true` binding round-trips as an object.
        let marked = pb("[{ name: gh, untrusted: true }]");
        assert!(marked.node("w").unwrap().kind.connector_bindings()[0].untrusted);
        let yaml = yaml_serde::to_string(&marked).unwrap();
        assert!(yaml.contains("untrusted: true"), "{yaml}");

        // An object without the key reads as false (an older apb's save).
        let older = pb("[{ name: gh, max_calls: 3 }]");
        assert!(!older.node("w").unwrap().kind.connector_bindings()[0].untrusted);
    }

    /// A `pattern` on a param round-trips; a param without one writes
    /// none.
    #[test]
    fn a_param_pattern_round_trips() {
        let pb = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nparams:\n  - { name: repo, type: text, pattern: '[A-Za-z0-9._-]{1,100}' }\n  - { name: plain, type: text }\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n",
        )
        .unwrap();
        assert_eq!(
            pb.params[0].pattern.as_deref(),
            Some("[A-Za-z0-9._-]{1,100}")
        );
        assert_eq!(pb.params[1].pattern, None);
        let wire = serde_json::to_value(&pb).unwrap();
        assert_eq!(wire["params"][0]["pattern"], "[A-Za-z0-9._-]{1,100}");
        assert!(wire["params"][1].get("pattern").is_none());
        let yaml = yaml_serde::to_string(&pb).unwrap();
        assert!(yaml.contains("pattern:"), "{yaml}");
    }

    use super::*;

    /// NODE_TYPES is the one list of node type tags (the dashboard's generated
    /// types and the authoring guide are checked against it): every tag in it
    /// must parse as that node kind, and every kind must report its own tag.
    #[test]
    fn node_types_are_exactly_the_serde_tags() {
        let body = [
            "{ id: n0, type: start }",
            "{ id: n1, type: agent_task, prompt: p }",
            "{ id: n2, type: script, script: s, runner: sh }",
            "{ id: n3, type: prompt, prompt: p }",
            "{ id: n4, type: condition }",
            "{ id: n5, type: human_review }",
            "{ id: n6, type: wait, wait_for: { type: timer, seconds: 1 }, timeout_seconds: 5 }",
            "{ id: n7, type: finish, outcome: success }",
            "{ id: n8, type: playbook, playbook: other }",
            "{ id: n9, type: judge, state: { s: x }, questions: { q: { type: noul, instructions: i } } }",
            "{ id: n10, type: publish, from: n1, remote: origin }",
        ]
        .map(|n| format!("  - {n}\n"))
        .concat();
        let pb = Playbook::from_yaml(&format!(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n{body}edges: []\n"
        ))
        .unwrap();
        let tags: Vec<&str> = pb.nodes.iter().map(|n| n.kind.type_str()).collect();
        assert_eq!(tags, NODE_TYPES);
    }

    /// An inbox wait parses with its fields (inbox-waits design D4
    /// "Schema"): connector, account, conditions, types and take entries.
    #[test]
    fn an_inbox_wait_parses() {
        let pb = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - { id: w, type: wait, wait_for: { type: inbox, connector: echo-hooks, account: main, match: [{ path: from, equals: \"{{params.customer}}\" }], types: [push], take: [{ name: action, path: action, type: field }] }, timeout_seconds: 60 }\nedges: []\n",
        )
        .unwrap();
        let NodeKind::Wait { wait_for, .. } = &pb.node("w").unwrap().kind else {
            panic!("the node is a wait");
        };
        let WaitFor::Inbox(w) = wait_for else {
            panic!("the wait is an inbox wait: {wait_for:?}");
        };
        assert_eq!(w.connector, "echo-hooks");
        assert_eq!(w.account, "main");
        assert_eq!(w.conditions.len(), 1);
        assert_eq!(w.conditions[0].path, "from");
        assert_eq!(w.conditions[0].equals, "{{params.customer}}");
        assert_eq!(w.types, ["push"]);
        assert_eq!(w.take.len(), 1);
        assert_eq!(w.take[0].name, "action");
        assert_eq!(w.take[0].path, "action");
        assert_eq!(
            w.take[0].kind,
            Some(crate::baseline::ObservationType::Field)
        );
    }

    /// A key the inbox block does not know is refused, never dropped
    /// (`deny_unknown_fields`).
    #[test]
    fn an_inbox_wait_with_an_unknown_key_is_refused() {
        assert!(Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - { id: w, type: wait, wait_for: { type: inbox, connector: echo, account: main, poll_seconds: 5 }, timeout_seconds: 60 }\nedges: []\n",
        )
        .is_err());
    }

    /// The wait node's `timeout_seconds` is a required field, so a wait
    /// without one is a parse error before any validator runs (D4
    /// "Validator" item 1).
    #[test]
    fn an_inbox_wait_without_a_timeout_is_a_parse_error() {
        assert!(Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - { id: w, type: wait, wait_for: { type: inbox, connector: echo, account: main } }\nedges: []\n",
        )
        .is_err());
    }

    /// The approval and person-only declarations (PR 20b) sit on the node:
    /// they parse with their defaults, a typo inside either block is refused
    /// rather than dropped, and a node without them writes none of the keys.
    #[test]
    fn approval_declarations_parse_with_defaults_and_refuse_typos() {
        let pb = |extra_gate: &str, extra_work: &str| {
            Playbook::from_yaml(&format!(
                "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - {{ id: w, type: script, script: s, runner: sh }}\n  - {{ id: g, type: human_review{extra_gate} }}\n  - {{ id: d, type: script, script: s, runner: sh{extra_work} }}\nedges: []\n"
            ))
        };
        let parsed = pb(
            ", person_only: true, approves: { results: [w] }",
            ", requires_approval: { gate: g }",
        )
        .unwrap();
        let g = parsed.node("g").unwrap();
        assert!(g.person_only);
        let approves = g.approves.as_ref().unwrap();
        assert_eq!(approves.results, ["w"]);
        assert_eq!(approves.options, None);
        let req = parsed
            .node("d")
            .unwrap()
            .requires_approval
            .as_ref()
            .unwrap();
        assert_eq!(req.gate, "g");
        assert_eq!(req.of, None);
        assert_eq!(req.live, ApprovalLive::Check);

        for (gate, work) in [
            (", approves: { results: [w], option: [ok] }", ""),
            ("", ", requires_approval: { gate: g, live: maybe }"),
            ("", ", requires_approval: { gate: g, liv: ignore }"),
        ] {
            assert!(pb(gate, work).is_err(), "{gate}{work}");
        }

        let plain = pb("", "").unwrap();
        let wire = serde_json::to_value(plain.node("g").unwrap()).unwrap();
        for key in ["person_only", "approves", "requires_approval"] {
            assert!(wire.get(key).is_none(), "{key}");
        }
    }

    /// The options that mean approval: the declared list, else `approve`
    /// when the gate offers it, else the gate's first option.
    #[test]
    fn approving_options_default_to_approve_or_the_first_option() {
        let approves = |options: Option<Vec<&str>>| Approves {
            results: vec!["w".into()],
            options: options.map(|o| o.into_iter().map(String::from).collect()),
        };
        let gate = |o: &[&str]| o.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(approves(None).approving_options(&[]), ["approve"]);
        assert_eq!(
            approves(None).approving_options(&gate(&["ship", "approve"])),
            ["approve"]
        );
        assert_eq!(
            approves(None).approving_options(&gate(&["ship", "hold"])),
            ["ship"]
        );
        assert_eq!(
            approves(Some(vec!["ship", "ship_now"]))
                .approving_options(&gate(&["ship", "ship_now", "hold"])),
            ["ship", "ship_now"]
        );
    }

    /// The new-playbook starter is a current, valid playbook.
    #[test]
    fn new_playbook_template_is_current_and_valid() {
        let pb = Playbook::from_yaml(&new_playbook_template()).unwrap();
        assert_eq!(pb.schema, CURRENT_SCHEMA);
        let report = crate::validate::validate(&pb, &Default::default());
        assert!(report.is_valid(), "{:?}", report.issues);
    }

    #[test]
    fn parses_cache_shorthand_and_full_form() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - id: a
    type: agent_task
    prompt: hi
    cache: auto
    inputs: { files: ["src/**", "Cargo.toml"] }
    outputs: { files: ["findings.json"] }
  - id: b
    type: script
    script: lint.sh
    runner: sh
    cache: { mode: auto, ttl: 2d }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        let a = pb.node("a").unwrap();
        assert_eq!(a.cache_mode(), CacheMode::Auto);
        assert_eq!(a.cache_ttl_seconds(), None);
        assert_eq!(a.inputs.as_ref().unwrap().files.len(), 2);
        assert_eq!(a.outputs.as_ref().unwrap().files, vec!["findings.json"]);
        let b = pb.node("b").unwrap();
        assert_eq!(b.cache_mode(), CacheMode::Auto);
        assert_eq!(b.cache_ttl_seconds(), Some(172_800));
        assert_eq!(pb.node("s").unwrap().cache_mode(), CacheMode::Off);
    }

    #[test]
    fn expected_seconds_uses_value_or_kind_default() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, profile: x }
  - { id: b, type: agent_task, prompt: hi, profile: x, expected_duration: 5m }
  - { id: c, type: agent_task, prompt: hi, profile: x, expected_duration: 90 }
  - { id: p1, type: prompt, prompt: hi }
  - { id: f, type: finish, outcome: success }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        assert_eq!(pb.node("a").unwrap().expected_seconds(), 120);
        assert_eq!(pb.node("b").unwrap().expected_seconds(), 300);
        assert_eq!(pb.node("c").unwrap().expected_seconds(), 90);
        assert_eq!(pb.node("p1").unwrap().expected_seconds(), 0);
    }

    #[test]
    fn finish_with_prompt_defaults_to_task_seconds() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: f1, type: finish, outcome: success }
  - { id: f2, type: finish, outcome: success, prompt: "x" }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        assert_eq!(pb.node("f1").unwrap().expected_seconds(), 0);
        assert_eq!(pb.node("f2").unwrap().expected_seconds(), 120);
    }

    #[test]
    fn playbook_node_parses_both_ref_forms() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: c1, type: playbook, playbook: child, instruction: "go" }
  - { id: c2, type: playbook, playbook: { id: child, scope: global } }
  - { id: f, type: finish, outcome: success }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        match &pb.node("c1").unwrap().kind {
            NodeKind::Playbook {
                playbook,
                instruction,
                ..
            } => {
                assert_eq!(playbook.id, "child");
                assert_eq!(playbook.scope, crate::profile::ProfileScope::Auto);
                assert_eq!(instruction.as_deref(), Some("go"));
            }
            _ => panic!("c1 not a playbook node"),
        }
        match &pb.node("c2").unwrap().kind {
            NodeKind::Playbook { playbook, .. } => {
                assert_eq!(playbook.scope, crate::profile::ProfileScope::Global);
            }
            _ => panic!("c2 not a playbook node"),
        }
        assert_eq!(pb.node("c1").unwrap().expected_seconds(), 120);
    }

    #[test]
    fn finish_parses_with_and_without_prompt_profile() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: f1, type: finish, outcome: success }
  - { id: f2, type: finish, outcome: success, prompt: "compose", profile: writer }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        let f1 = &pb.node("f1").unwrap().kind;
        let f2 = &pb.node("f2").unwrap().kind;
        assert!(matches!(
            f1,
            NodeKind::Finish {
                prompt: None,
                profile: None,
                ..
            }
        ));
        match f2 {
            NodeKind::Finish {
                prompt: Some(p),
                profile: Some(pr),
                ..
            } => {
                assert_eq!(p, "compose");
                assert_eq!(pr.name, "writer");
            }
            _ => panic!("expected finish with prompt+profile"),
        }
    }

    #[test]
    fn connector_bindings_parse_shorthand_and_full_forms() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: a, type: agent_task, prompt: hi, profile: x, connectors: [jira] }
  - id: b
    type: agent_task
    prompt: hi
    profile: x
    connectors:
      - { name: telegram, accounts: [team-bot], functions: [send_message], max_calls: 50 }
      - { name: github, functions: read_only }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();

        let a = pb.node("a").unwrap().kind.connector_bindings();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].name, "jira");
        assert!(a[0].accounts.is_none());
        assert_eq!(a[0].functions, FunctionsAllow::All);
        assert!(a[0].max_calls.is_none());

        let b = pb.node("b").unwrap().kind.connector_bindings();
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].name, "telegram");
        assert_eq!(b[0].accounts, Some(vec!["team-bot".to_string()]));
        assert_eq!(
            b[0].functions,
            FunctionsAllow::List(vec!["send_message".to_string()])
        );
        assert_eq!(b[0].max_calls, Some(50));
        assert_eq!(b[1].name, "github");
        assert!(b[1].accounts.is_none());
        assert_eq!(b[1].functions, FunctionsAllow::ReadOnly);
    }

    #[test]
    fn connector_binding_unknown_field_is_rejected() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: a, type: agent_task, prompt: hi, profile: x, connectors: [{ name: jira, bogus: 1 }] }
edges: []
"#;
        assert!(Playbook::from_yaml(yaml).is_err());
    }

    #[test]
    fn nodes_without_connectors_have_empty_bindings() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, profile: x }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        assert!(pb.node("s").unwrap().kind.connector_bindings().is_empty());
        assert!(pb.node("a").unwrap().kind.connector_bindings().is_empty());
    }

    #[test]
    fn connector_binding_serializes_to_bare_string_when_all_default() {
        let bare = ConnectorBinding {
            name: "jira".into(),
            accounts: None,
            functions: FunctionsAllow::All,
            max_calls: None,
            on_unknown: None,
            untrusted: false,
        };
        let yaml = yaml_serde::to_string(&bare).unwrap();
        assert_eq!(yaml.trim(), "jira");
    }

    #[test]
    fn connector_binding_serializes_to_object_when_non_default() {
        let full = ConnectorBinding {
            name: "telegram".into(),
            accounts: Some(vec!["team-bot".into()]),
            functions: FunctionsAllow::List(vec!["send_message".into()]),
            max_calls: Some(50),
            on_unknown: None,
            untrusted: false,
        };
        let yaml = yaml_serde::to_string(&full).unwrap();
        assert!(yaml.contains("name: telegram"));
        assert!(yaml.contains("team-bot"));
        assert!(yaml.contains("send_message"));
        assert!(yaml.contains("max_calls: 50"));
    }

    #[test]
    fn connector_binding_read_only_functions_serializes_as_string_and_omits_default_functions() {
        let read_only = ConnectorBinding {
            name: "github".into(),
            accounts: None,
            functions: FunctionsAllow::ReadOnly,
            max_calls: None,
            on_unknown: None,
            untrusted: false,
        };
        let yaml = yaml_serde::to_string(&read_only).unwrap();
        assert!(yaml.contains("functions: read_only"));
        assert!(!yaml.contains("accounts"));
        assert!(!yaml.contains("max_calls"));
    }

    #[test]
    fn goal_fields_round_trip() {
        let yaml = r#"
schema: 2
id: demo
name: Demo
version: 1.0.0
goal:
  statement: the invoice is recorded and sent for approval
  criteria:
    - description: a row with the invoice amount appears in the sheet
      check: { type: marker, marker: INVOICE_ROW_ADDED }
    - description: the email is in Sent
    - description: a script confirms the ledger balance
      check: { type: script, path: scripts/ledger.sh }
nodes: []
edges: []
"#;
        let p = Playbook::from_yaml(yaml).unwrap();
        let goal = p.goal.clone().unwrap();
        assert_eq!(
            goal.statement,
            "the invoice is recorded and sent for approval"
        );
        assert_eq!(goal.criteria.len(), 3);
        assert_eq!(
            goal.criteria[0].check,
            GoalCheck::Marker {
                marker: "INVOICE_ROW_ADDED".into()
            }
        );
        assert_eq!(goal.criteria[1].check, GoalCheck::Manual);
        assert_eq!(
            goal.criteria[2].check,
            GoalCheck::Script {
                path: "scripts/ledger.sh".into()
            }
        );

        let back = yaml_serde::to_string(&p).unwrap();
        let again = Playbook::from_yaml(&back).unwrap();
        assert_eq!(again.goal, p.goal);
    }

    #[test]
    fn playbook_without_goal_serializes_without_goal_key() {
        let yaml = "schema: 2\nid: demo\nname: Demo\nversion: 1.0.0\nnodes: []\nedges: []\n";
        let p = Playbook::from_yaml(yaml).unwrap();
        assert!(p.goal.is_none());
        let back = yaml_serde::to_string(&p).unwrap();
        assert!(
            !back.contains("goal"),
            "goal-less playbook grew a goal key: {back}"
        );
    }

    #[test]
    fn interactive_companion_fields_round_trip() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - id: a
    type: agent_task
    prompt: hi
    profile: x
    interactive: true
    answer_by: supervisor
    question_timeout_seconds: 120
    default_answer: "proceed"
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        match &pb.node("a").unwrap().kind {
            NodeKind::AgentTask {
                interactive,
                answer_by,
                question_timeout_seconds,
                default_answer,
                ..
            } => {
                assert!(*interactive);
                assert_eq!(*answer_by, AnswerBy::Supervisor);
                assert_eq!(*question_timeout_seconds, Some(120));
                assert_eq!(default_answer.as_deref(), Some("proceed"));
            }
            other => panic!("expected agent_task, got {other:?}"),
        }

        // Re-serialize and re-parse: the four fields survive the round trip.
        let reserialized = yaml_serde::to_string(&pb).unwrap();
        let pb2 = Playbook::from_yaml(&reserialized).unwrap();
        match &pb2.node("a").unwrap().kind {
            NodeKind::AgentTask {
                interactive,
                answer_by,
                question_timeout_seconds,
                default_answer,
                ..
            } => {
                assert!(*interactive);
                assert_eq!(*answer_by, AnswerBy::Supervisor);
                assert_eq!(*question_timeout_seconds, Some(120));
                assert_eq!(default_answer.as_deref(), Some("proceed"));
            }
            other => panic!("expected agent_task, got {other:?}"),
        }
    }

    #[test]
    fn interactive_companion_fields_omitted_when_default() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, profile: x }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        match &pb.node("a").unwrap().kind {
            NodeKind::AgentTask {
                interactive,
                answer_by,
                question_timeout_seconds,
                default_answer,
                ..
            } => {
                assert!(!*interactive);
                assert_eq!(*answer_by, AnswerBy::Human);
                assert_eq!(*question_timeout_seconds, None);
                assert_eq!(*default_answer, None);
            }
            other => panic!("expected agent_task, got {other:?}"),
        }

        // The default `answer_by` (Human), an absent `question_timeout_seconds`,
        // and an absent `default_answer` are all omitted from the serialized
        // form (skip_serializing_if); only `interactive: false` is written.
        let out = yaml_serde::to_string(&pb).unwrap();
        assert!(!out.contains("answer_by"), "got: {out}");
        assert!(!out.contains("question_timeout_seconds"), "got: {out}");
        assert!(!out.contains("default_answer"), "got: {out}");
        assert!(out.contains("interactive: false"), "got: {out}");
    }

    // Spec 2026-07-26: the policy round-trips, an absent key means today's
    // behavior, and the default never appears in written YAML (so re-saving an
    // existing playbook does not sprout `on_failure: route`).
    #[test]
    fn on_failure_policy_round_trips_and_defaults_to_route() {
        let without = r#"schema: 2
id: p
name: P
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: f, type: finish, outcome: success }
edges:
  - { from: s, to: f }
"#;
        let pb = Playbook::from_yaml(without).unwrap();
        assert_eq!(pb.defaults.on_failure, FailurePolicy::Route);
        let out = yaml_serde::to_string(&pb).unwrap();
        assert!(!out.contains("on_failure"), "got: {out}");

        let with = without.replace("nodes:", "defaults:\n  on_failure: stop\nnodes:");
        let pb = Playbook::from_yaml(&with).unwrap();
        assert_eq!(pb.defaults.on_failure, FailurePolicy::Stop);
        let out = yaml_serde::to_string(&pb).unwrap();
        assert!(out.contains("on_failure: stop"), "got: {out}");

        // Anything that is not a reserved word is a node id, written back as
        // the same bare string it was read from.
        let routed = without.replace("nodes:", "defaults:\n  on_failure: aborted\nnodes:");
        let pb = Playbook::from_yaml(&routed).unwrap();
        assert_eq!(
            pb.defaults.on_failure,
            FailurePolicy::Node("aborted".into())
        );
        let out = yaml_serde::to_string(&pb).unwrap();
        assert!(out.contains("on_failure: aborted"), "got: {out}");
    }

    // Spec 2026-08-05 section 2.2: `require_verdict` is additive on both the
    // node and `defaults`, absent by default, and the default never appears in
    // written YAML (so re-saving an existing playbook does not sprout the key).
    #[test]
    fn require_verdict_is_additive_on_the_node_and_defaults() {
        let plain = r#"schema: 2
id: p
name: P
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, profile: x }
edges:
  - { from: s, to: a }
"#;
        let pb = Playbook::from_yaml(plain).unwrap();
        assert_eq!(pb.defaults.require_verdict, None);
        match &pb.node("a").unwrap().kind {
            NodeKind::AgentTask {
                require_verdict, ..
            } => assert!(!*require_verdict, "the node default must be false"),
            other => panic!("expected agent_task, got {other:?}"),
        }
        let out = yaml_serde::to_string(&pb).unwrap();
        assert!(!out.contains("require_verdict"), "got: {out}");

        // On the node.
        let on_node = plain.replace(
            "type: agent_task, prompt: hi, profile: x",
            "type: agent_task, prompt: hi, profile: x, require_verdict: true",
        );
        let pb = Playbook::from_yaml(&on_node).unwrap();
        match &pb.node("a").unwrap().kind {
            NodeKind::AgentTask {
                require_verdict, ..
            } => assert!(*require_verdict),
            other => panic!("expected agent_task, got {other:?}"),
        }
        let out = yaml_serde::to_string(&pb).unwrap();
        assert!(out.contains("require_verdict: true"), "got: {out}");

        // Playbook-wide, through defaults.
        let on_defaults = plain.replace("nodes:", "defaults:\n  require_verdict: true\nnodes:");
        let pb = Playbook::from_yaml(&on_defaults).unwrap();
        assert_eq!(pb.defaults.require_verdict, Some(true));
    }

    // The policy never sends the handler to itself: a failure of the handler
    // has nowhere further to go (spec 2026-07-26).
    #[test]
    fn a_node_policy_targets_every_node_but_itself() {
        let policy = FailurePolicy::Node("aborted".into());
        assert_eq!(policy.target_for("work"), Some("aborted"));
        assert_eq!(policy.target_for("aborted"), None);
        assert_eq!(FailurePolicy::Stop.target_for("work"), None);
        assert_eq!(FailurePolicy::Route.target_for("work"), None);
    }

    #[test]
    fn answer_by_is_default_and_as_str() {
        assert!(AnswerBy::Human.is_default());
        assert!(!AnswerBy::Supervisor.is_default());
        assert_eq!(AnswerBy::Human.as_str(), "human");
        assert_eq!(AnswerBy::Supervisor.as_str(), "supervisor");
        assert_eq!(AnswerBy::default(), AnswerBy::Human);
    }

    #[test]
    fn success_check_script_string_form_backward_compatible() {
        // The legacy bare-string form still parses into the Script variant and
        // round-trips as a plain string (no map wrapper).
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, profile: x, success_check: "scripts/check.sh" }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        let sc = pb.node("a").unwrap().success_check.as_ref().unwrap();
        assert_eq!(sc.script_path(), Some("scripts/check.sh"));
        assert_eq!(sc.marker(), None);

        let out = yaml_serde::to_string(&pb).unwrap();
        assert!(
            out.contains("success_check: scripts/check.sh"),
            "got: {out}"
        );
        let pb2 = Playbook::from_yaml(&out).unwrap();
        assert_eq!(
            pb2.node("a").unwrap().success_check,
            Some(SuccessCheck::Script("scripts/check.sh".to_string()))
        );
    }

    #[test]
    fn success_check_scoped_form_parses_and_round_trips() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, profile: x, success_check: { script: scripts/check.sh, scope: ["src/**"] } }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        let sc = pb.node("a").unwrap().success_check.clone().unwrap();
        assert_eq!(sc.script_path(), Some("scripts/check.sh"));
        assert_eq!(sc.scope(), ["src/**".to_string()]);
        assert_eq!(sc.marker(), None);
        let out = yaml_serde::to_string(&pb).unwrap();
        let pb2 = Playbook::from_yaml(&out).unwrap();
        assert_eq!(pb2.node("a").unwrap().success_check, Some(sc));
        // The bare form declares no scope.
        assert!(
            SuccessCheck::Script("scripts/c.sh".into())
                .scope()
                .is_empty()
        );
    }

    #[test]
    fn success_check_marker_map_form_parses_and_round_trips() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, profile: x, success_check: { marker: "WAVE-COMPLETE" } }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        let sc = pb.node("a").unwrap().success_check.as_ref().unwrap();
        assert_eq!(sc.marker(), Some("WAVE-COMPLETE"));
        assert_eq!(sc.script_path(), None);

        let out = yaml_serde::to_string(&pb).unwrap();
        let pb2 = Playbook::from_yaml(&out).unwrap();
        assert_eq!(
            pb2.node("a").unwrap().success_check,
            Some(SuccessCheck::Marker {
                marker: "WAVE-COMPLETE".to_string()
            })
        );
    }

    #[test]
    fn success_check_absent_is_none() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, profile: x }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        assert_eq!(pb.node("a").unwrap().success_check, None);
        // Omitted from the serialized form (skip_serializing_if).
        let out = yaml_serde::to_string(&pb).unwrap();
        assert!(!out.contains("success_check"), "got: {out}");
    }

    #[test]
    fn success_check_unknown_shape_rejected() {
        // A map that is neither the script string nor a `{ marker: ... }`
        // matches no untagged variant, so parsing fails.
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, profile: x, success_check: { bogus: "y" } }
edges: []
"#;
        assert!(
            Playbook::from_yaml(yaml).is_err(),
            "an unknown success_check shape must be rejected"
        );
    }

    /// The YAML form of the `no_new_items` condition round-trips, with and
    /// without `key`.
    #[test]
    fn no_new_items_round_trips_with_and_without_key() {
        let yaml = "{ type: no_new_items, node: hunt, field: findings, key: id, rounds: 2 }";
        let c: EdgeCondition = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(
            c,
            EdgeCondition::NoNewItems {
                node: "hunt".into(),
                field: "findings".into(),
                key: Some("id".into()),
                rounds: 2,
            }
        );
        let back = yaml_serde::to_string(&c).unwrap();
        let c2: EdgeCondition = yaml_serde::from_str(&back).unwrap();
        assert_eq!(c2, c);

        let no_key: EdgeCondition =
            yaml_serde::from_str("{ type: no_new_items, node: h, field: f, rounds: 1 }").unwrap();
        assert_eq!(
            no_key,
            EdgeCondition::NoNewItems {
                node: "h".into(),
                field: "f".into(),
                key: None,
                rounds: 1,
            }
        );
    }

    #[test]
    fn success_check_mixed_maps_are_refused() {
        // A map naming keys of two forms used to parse as the marker form and
        // drop the rest: the scope (or the whole script) silently ignored.
        for check in [
            r#"{ marker: DONE, scope: ["src/**"] }"#,
            r#"{ script: scripts/check.sh, scope: ["src/**"], marker: DONE }"#,
            r#"{ script: scripts/check.sh, scope: ["src/**"], extra: 1 }"#,
            r#"{ marker: DONE, extra: 1 }"#,
        ] {
            let yaml = format!(
                "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - {{ id: s, type: start }}\n  - {{ id: a, type: agent_task, prompt: hi, profile: x, success_check: {check} }}\nedges: []\n"
            );
            assert!(
                Playbook::from_yaml(&yaml).is_err(),
                "{check} must be refused"
            );
        }
    }

    /// `output_field_text` is what a `{{nodes.<id>.output.<field>}}` template
    /// renders: everything `output_field_value` reads, plus an array or an
    /// object as compact JSON. Null, absent and non-object output stay `None`.
    #[test]
    fn output_field_text_renders_array_and_object_as_compact_json() {
        let cases: &[(&str, &str, Option<&str>)] = &[
            // array: compact JSON, never pretty
            (
                r#"{"findings":[{"id":"a"},{"id":"b"}]}"#,
                "findings",
                Some(r#"[{"id":"a"},{"id":"b"}]"#),
            ),
            // empty array
            (r#"{"items":[]}"#, "items", Some("[]")),
            // object: compact JSON
            (
                r#"{"meta":{"k":"v","n":3}}"#,
                "meta",
                Some(r#"{"k":"v","n":3}"#),
            ),
            // string: same as output_field_value, verbatim
            (r#"{"s":"hello"}"#, "s", Some("hello")),
            (r#"{"s":""}"#, "s", Some("")),
            // bool and number: JSON textual form
            (r#"{"b":true}"#, "b", Some("true")),
            (r#"{"n":3}"#, "n", Some("3")),
            (r#"{"n":3.5}"#, "n", Some("3.5")),
            // null: None (renders empty)
            (r#"{"x":null}"#, "x", None),
            // absent field: None
            (r#"{"x":1}"#, "missing", None),
            // output that is not a JSON object: None
            ("not json", "x", None),
            // output that is a JSON array, not an object: None
            (r#"[1,2]"#, "x", None),
            // output that is a bare JSON scalar: None
            ("3", "x", None),
        ];
        for (output, field, want) in cases {
            let got = output_field_text(output, field);
            assert_eq!(
                got.as_deref(),
                *want,
                "output_field_text({output:?}, {field:?})"
            );
        }
    }

    /// The template reader renders an array or an object field; the edge
    /// condition's reader keeps the stricter reading and does not match one.
    #[test]
    fn output_field_text_reads_arrays_and_objects_output_field_value_does_not() {
        for (output, field, text) in [
            (r#"{"a":[1]}"#, "a", "[1]"),
            (r#"{"o":{"k":1}}"#, "o", r#"{"k":1}"#),
        ] {
            assert_eq!(output_field_value(output, field), None, "{output}");
            assert_eq!(
                output_field_text(output, field).as_deref(),
                Some(text),
                "{output}"
            );
        }
    }

    // --- D2: numeric thresholds on an output_field edge -----------------------

    /// The one comparator of a condition built in YAML, matched inside the
    /// scope that owns the parsed condition.
    macro_rules! assert_compare {
        ($yaml:expr, $pat:pat $(if $guard:expr)?) => {{
            let cond: EdgeCondition = yaml_serde::from_str($yaml).unwrap();
            let got = cond.field_compare();
            let ok = match got {
                $pat $(if $guard)? => true,
                _ => false,
            };
            assert!(ok, "{:?} -> {:?}", $yaml, got);
        }};
    }

    #[test]
    fn field_compare_reads_each_comparator_alone() {
        assert_compare!(
            r#"{ type: output_field, node: n, field: f, equals: x }"#,
            Some(FieldCompare::Equals("x"))
        );
        assert_compare!(
            r#"{ type: output_field, node: n, field: f, lt: 80 }"#,
            Some(FieldCompare::Lt(t)) if t == 80.0
        );
        assert_compare!(
            r#"{ type: output_field, node: n, field: f, lte: 80 }"#,
            Some(FieldCompare::Lte(t)) if t == 80.0
        );
        assert_compare!(
            r#"{ type: output_field, node: n, field: f, gt: 10 }"#,
            Some(FieldCompare::Gt(t)) if t == 10.0
        );
        assert_compare!(
            r#"{ type: output_field, node: n, field: f, gte: 10 }"#,
            Some(FieldCompare::Gte(t)) if t == 10.0
        );
    }

    #[test]
    fn field_compare_is_none_for_other_variants_and_malformed_output_field() {
        assert_compare!(r#"{ type: node_status, node: n, equals: success }"#, None);
        // Zero comparators (V169 catches it; the reader answers None).
        assert_compare!(r#"{ type: output_field, node: n, field: f }"#, None);
        // Two comparators.
        assert_compare!(
            r#"{ type: output_field, node: n, field: f, equals: x, lt: 5 }"#,
            None
        );
    }

    #[test]
    fn output_field_matches_thresholds_by_number_or_numeric_string() {
        let cases: [(FieldCompare, &str, bool); 12] = [
            (FieldCompare::Lt(80.0), r#"{"coverage": 72.5}"#, true),
            (FieldCompare::Lt(80.0), r#"{"coverage": "72.5"}"#, true),
            (FieldCompare::Lt(80.0), r#"{"coverage": 80}"#, false),
            (FieldCompare::Lte(80.0), r#"{"coverage": 80}"#, true),
            (FieldCompare::Lte(80.0), r#"{"coverage": 80.5}"#, false),
            (FieldCompare::Gt(80.0), r#"{"coverage": 80}"#, false),
            (FieldCompare::Gt(80.0), r#"{"coverage": 91}"#, true),
            (FieldCompare::Gte(80.0), r#"{"coverage": "91"}"#, true),
            (FieldCompare::Gte(80.0), r#"{"coverage": 79.9}"#, false),
            // 9 is below 10 as a number, where text comparison would lie.
            (FieldCompare::Lt(10.0), r#"{"n": 9}"#, true),
            (FieldCompare::Lt(10.0), r#"{"n": "9"}"#, true),
            (FieldCompare::Lt(10.0), r#"{"n": 10}"#, false),
        ];
        for (cmp, output, want) in cases {
            assert_eq!(
                output_field_matches(output, "coverage", &cmp)
                    || output_field_matches(output, "n", &cmp),
                want,
                "{cmp:?} on {output}"
            );
        }
    }

    #[test]
    fn output_field_matches_never_errors_on_unreadable_values() {
        for output in [
            r#"{"coverage": true}"#,
            r#"{"coverage": null}"#,
            r#"{"coverage": [1]}"#,
            r#"{"coverage": {}}"#,
            r#"{"coverage": "large"}"#,
            r#"{"other": 1}"#,
            "x",
            "not json",
        ] {
            assert!(
                !output_field_matches(output, "coverage", &FieldCompare::Lt(80.0)),
                "{output}"
            );
        }
    }

    #[test]
    fn output_field_matches_equals_exactly_as_output_field_value() {
        for (output, field, equals, want) in [
            (r#"{"v": "x"}"#, "v", "x", true),
            (r#"{"v": "x"}"#, "v", "y", false),
            (r#"{"v": true}"#, "v", "true", true),
            (r#"{"v": 3}"#, "v", "3", true),
            (r#"{"v": [1]}"#, "v", "x", false),
            (r#"{"v": null}"#, "v", "x", false),
            ("x", "v", "x", false),
        ] {
            assert_eq!(
                output_field_matches(output, field, &FieldCompare::Equals(equals)),
                want,
                "{output} {equals}"
            );
        }
    }

    #[test]
    fn a_threshold_condition_round_trips_through_yaml() {
        let yaml = "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - { id: s, type: start }\n  - { id: a, type: agent_task, prompt: p }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: s, to: a }\n  - { from: a, to: done, condition: { type: output_field, node: a, field: coverage, lt: 80 } }\n";
        let pb = Playbook::from_yaml(yaml).unwrap();
        let back = yaml_serde::to_string(&pb).unwrap();
        assert!(back.contains("lt: 80"), "{back}");
        let reparsed = Playbook::from_yaml(&back).unwrap();
        let EdgeCondition::OutputField { lt, .. } = &reparsed.edges[1].condition.as_ref().unwrap()
        else {
            panic!("not an output_field edge");
        };
        assert_eq!(*lt, Some(Threshold(80.0)));
    }

    #[test]
    fn a_threshold_compares_and_hashes_by_its_bits() {
        use std::collections::HashSet;
        let a = Threshold(80.0);
        let b = Threshold(80.0);
        assert_eq!(a, b);
        let mut set = HashSet::new();
        set.insert(a);
        assert!(set.contains(&b));
        assert_ne!(Threshold(80.0), Threshold(80.5));
    }

    /// A plain `fields` list parses, serializes and keys the node JSON
    /// exactly as the old `Vec<String>` did (D1 wrong implementation 1).
    #[test]
    fn plain_output_fields_round_trip_exactly_as_before() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: n1, type: agent_task, prompt: p, outputs: { fields: [a, b] } }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        let node = pb.node("n1").unwrap();
        assert_eq!(
            serde_json::to_string(node.outputs.as_ref().unwrap()).unwrap(),
            r#"{"files":[],"fields":["a","b"]}"#
        );
        let back = Playbook::from_yaml(&yaml_serde::to_string(&pb).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_string(back.node("n1").unwrap()).unwrap(),
            serde_json::to_string(node).unwrap()
        );
    }

    #[test]
    fn typed_output_fields_round_trip() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: n1, type: agent_task, prompt: p, outputs: { fields: [ { name: blocking, type: number, required: true }, notes ] } }
edges: []
"#;
        let pb = Playbook::from_yaml(yaml).unwrap();
        let node = pb.node("n1").unwrap();
        assert_eq!(
            serde_json::to_string(node.outputs.as_ref().unwrap()).unwrap(),
            r##"{"files":[],"fields":[{"name":"blocking","type":"number","required":true},"notes"]}"##
        );
        let back = Playbook::from_yaml(&yaml_serde::to_string(&pb).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_string(back.node("n1").unwrap()).unwrap(),
            serde_json::to_string(node).unwrap()
        );
    }

    // --- D4: a check that must fail first -------------------------------------

    fn node_with_check(check: &str) -> Result<Playbook, crate::schema::SchemaError> {
        Playbook::from_yaml(&format!(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - {{ id: n1, type: agent_task, prompt: p, success_check: {check} }}\n  - {{ id: d, type: finish, outcome: success }}\nedges:\n  - {{ from: n1, to: d }}\n"
        ))
    }

    #[test]
    fn a_scoped_check_with_a_scope_parses_and_serializes_as_today() {
        let yaml = "{ script: scripts/x.sh, scope: [src/**] }";
        let pb = node_with_check(yaml).unwrap();
        let sc = pb.node("n1").unwrap().success_check.as_ref().unwrap();
        assert_eq!(sc.script_path(), Some("scripts/x.sh"));
        assert_eq!(sc.scope(), &["src/**".to_string()]);
        let back = yaml_serde::to_string(&pb).unwrap();
        assert!(back.contains("scope:"), "{back}");
        assert!(!back.contains("prove_fails_first"), "{back}");
        let reparsed = Playbook::from_yaml(&back).unwrap();
        assert_eq!(
            reparsed
                .node("n1")
                .unwrap()
                .success_check
                .as_ref()
                .unwrap()
                .scope(),
            &["src/**".to_string()]
        );
    }

    #[test]
    fn a_proving_check_parses_with_and_without_on_green_before() {
        let pb = node_with_check("{ script: scripts/x.sh, prove_fails_first: true }").unwrap();
        let sc = pb.node("n1").unwrap().success_check.as_ref().unwrap();
        assert_eq!(sc.prove(), Some(crate::schema::OnGreenBefore::Fail));
        assert!(sc.scope().is_empty());
        let pb = node_with_check(
            "{ script: scripts/x.sh, prove_fails_first: true, on_green_before: skip }",
        )
        .unwrap();
        let sc = pb.node("n1").unwrap().success_check.as_ref().unwrap();
        assert_eq!(sc.prove(), Some(crate::schema::OnGreenBefore::Skip));
    }

    #[test]
    fn a_marker_check_cannot_prove() {
        assert!(node_with_check("{ marker: m, prove_fails_first: true }").is_err());
        // And a plain script form never proves.
        let pb = node_with_check("'scripts/x.sh'").unwrap();
        let sc = pb.node("n1").unwrap().success_check.as_ref().unwrap();
        assert_eq!(sc.prove(), None);
    }

    // --- D3: the declared write scope -----------------------------------------

    #[test]
    fn the_write_scope_forms_round_trip() {
        let yaml = "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - { id: s, type: start }\n  - { id: w, type: agent_task, prompt: p, writes: [\"src/**\"], max_changed_files: 5 }\n  - { id: t, type: script, script: s, runner: sh, writes: \"{{nodes.w.output.files}}\" }\n  - { id: d, type: finish, outcome: success }\nedges:\n  - { from: s, to: w }\n  - { from: w, to: t }\n  - { from: t, to: d }\n";
        let pb = Playbook::from_yaml(yaml).unwrap();
        let w = pb.node("w").unwrap();
        assert_eq!(
            w.writes,
            Some(WriteScope::Globs(vec!["src/**".to_string()]))
        );
        assert_eq!(w.max_changed_files, Some(5));
        let t = pb.node("t").unwrap();
        assert_eq!(
            t.writes,
            Some(WriteScope::Template("{{nodes.w.output.files}}".to_string()))
        );
        assert_eq!(t.max_changed_files, None);
        let back = Playbook::from_yaml(&yaml_serde::to_string(&pb).unwrap()).unwrap();
        assert_eq!(back.node("w").unwrap().writes, w.writes);
        assert_eq!(back.node("t").unwrap().writes, t.writes);
        // A node without either key serializes without them.
        let plain = serde_json::to_value(back.node("d").unwrap()).unwrap();
        assert!(plain.get("writes").is_none(), "{plain}");
        assert!(plain.get("max_changed_files").is_none(), "{plain}");
        let t = serde_json::to_value(back.node("t").unwrap()).unwrap();
        assert!(t.get("max_changed_files").is_none(), "{t}");
    }

    #[test]
    fn unknown_key_in_a_typed_entry_is_a_parse_error() {
        let yaml = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: n1, type: agent_task, prompt: p, outputs: { fields: [ { name: n, type: number, bogus: 1 } ] } }
edges: []
"#;
        assert!(Playbook::from_yaml(yaml).is_err());
    }

    #[test]
    fn edge_condition_reads_names_its_node() {
        let field = |node: &str| EdgeCondition::OutputField {
            node: node.into(),
            field: "verdict".into(),
            equals: Some("ok".into()),
            lt: None,
            lte: None,
            gt: None,
            gte: None,
        };
        let reading = [
            EdgeCondition::NodeStatus {
                node: "check".into(),
                equals: StatusEq::Failure,
            },
            EdgeCondition::OutputMatch {
                node: "check".into(),
                pattern: "FAIL".into(),
            },
            field("check"),
            EdgeCondition::NoNewItems {
                node: "check".into(),
                field: "items".into(),
                key: None,
                rounds: 1,
            },
        ];
        for c in &reading {
            assert!(c.reads("check"), "{c:?}");
            assert!(!c.reads("other"), "{c:?}");
        }
        let review = EdgeCondition::ReviewStatus {
            equals: "approve".into(),
        };
        let judge: EdgeCondition = yaml_serde::from_str(
            "{ type: judge, question: \"done?\", min_p: 0.5, on_unavailable: false }",
        )
        .unwrap();
        for c in [&review, &judge] {
            assert!(!c.reads("check"), "{c:?}");
        }
    }
}
