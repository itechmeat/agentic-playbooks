//! Playbook validation: the V-coded rules a definition must satisfy before it
//! can be stored or run.
//!
//! [`validate`] is the orchestrator; each rule family lives in its own module
//! ([`graph`] for graph shape and routing, [`nodes`] for per-node fields,
//! [`connectors`] for grants, [`templates`] for reference resolution), so a
//! new rule lands next to the rules it is related to instead of at the end of
//! one long file.

mod approval;
mod baseline;
mod budget;
pub mod cloud_models;
pub mod codes;
mod concurrency;
mod connectors;
mod deadline;
mod decisions;
mod edges;
mod evidence;
mod follow_up;
mod forks;
mod graph;
pub mod guarded;
mod health;
mod inbox_wait;
mod isolation;
mod judge;
mod known_problems;
mod list;
mod loop_items;
mod mcp;
mod node_io;
pub(crate) mod nodes;
mod output_types;
mod outputs;
mod params;
mod pilot;
mod previous_success;
mod publish;
mod quality;
mod read_only;
mod readiness;
mod results;
mod retry;
mod review;
mod review_form;
pub(crate) mod templates;
mod unattended;
mod untrusted;
mod write_scope;

use std::collections::{HashMap, HashSet, VecDeque};

use crate::profile::{ProfileScope, QualifiedProfileRef};
use crate::profile_store::PlaybookOrigin;
use crate::schema::{
    CacheMode, CacheSpec, Edge, EdgeCondition, FailurePolicy, FieldDecl, FieldType, FunctionsAllow,
    GoalCheck, Node, NodeKind, Playbook, SuccessCheck, TypedFieldDecl, WriteScope,
};

use connectors::check_connectors;
use decisions::check_decision_opt_ins;
pub use decisions::{
    auto_decide_refusal, auto_decide_refusal_with, auto_decide_run_refusal, downstream_nodes,
    granted as granted_functions, node_shipping_reason,
};
use forks::{check_forks, check_join_requires};
use graph::{
    check_conditions, check_cycles, check_edges, check_edges_exist, check_failure_gates,
    check_failure_policy, check_joins, check_reachability, check_start_finish, check_unique_ids,
};
pub use guarded::{GuardedFeature, guarded_features};
use judge::{check_judge_edges, check_judge_nodes};
use node_io::{
    check_cache_key, check_declared_fields, check_session_handoff, check_workdir, check_worktree,
};
use nodes::{
    check_audience, check_cache, check_engine_ids, check_expected_duration, check_finish,
    check_goal, check_interactive, check_playbook_ref, check_scripts, check_success_check,
    check_trigger,
};
pub use params::{SecretParamRef, SecretWalkError, secret_param_refs};
pub use publish::{OpenAgent, publish_only_violations};
pub use results::snapshotted_nodes;
use templates::{check_cross_branch_reads, check_refs, check_templates};
pub use unattended::{unattended_decide_refusal, unattended_reach};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Issue {
    pub code: &'static str,
    pub severity: Severity,
    pub message: String,
    pub node: Option<String>,
    /// The rendered addresses ([`crate::edge_address`]) of the existing
    /// edges the issue is about, in declaration order; empty when it
    /// concerns no edge. An address is never made up for an edge that does
    /// not exist.
    pub edges: Vec<String>,
}

impl Issue {
    /// An issue about no edge.
    pub fn new<N: Into<String>>(
        code: &'static str,
        severity: Severity,
        node: Option<N>,
        message: String,
    ) -> Self {
        Self {
            code,
            severity,
            message,
            node: node.map(Into::into),
            edges: Vec::new(),
        }
    }

    /// The same issue about the edges at these rendered addresses.
    pub fn with_edges(mut self, edges: Vec<String>) -> Self {
        self.edges = edges;
        self
    }
}

/// One issue as every surface shows it (the dashboard's playbook view, MCP
/// `playbook_validate`, a refused save): `node` is left out when the issue
/// has none, `edges` is always present.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IssueView {
    pub code: String,
    /// `error` or `warning`.
    pub severity: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub node: Option<String>,
    #[serde(default)]
    pub edges: Vec<String>,
}

impl From<&Issue> for IssueView {
    fn from(i: &Issue) -> Self {
        Self {
            code: i.code.to_string(),
            severity: severity_word(i.severity).to_string(),
            message: i.message.clone(),
            node: i.node.clone(),
            edges: i.edges.clone(),
        }
    }
}

/// `error` or `warning`.
pub fn severity_word(s: Severity) -> &'static str {
    match s {
        Severity::Error => "error",
        Severity::Warning => "warning",
    }
}

/// The `` (edges `a`, `b`)`` segment of an issue line, empty without edges.
pub fn edges_segment(edges: &[String]) -> String {
    if edges.is_empty() {
        return String::new();
    }
    let list: Vec<String> = edges.iter().map(|e| format!("`{e}`")).collect();
    format!(" (edges {})", list.join(", "))
}

/// Renders a validation failure as `validation failed:` followed by one line
/// per issue: `- <code> <severity> (node \`<id>\`) (edges \`<a>\`): <message>`,
/// omitting the `(node ...)` segment when the issue has no node and the
/// `(edges ...)` segment when it concerns no edge. This is the single
/// canonical rendering for a `Vec<Issue>` becoming user-facing text:
/// `VersioningError::Validation`'s `Display` goes through it (so every
/// transitive wrapper - `BundleError`, `EngineError`, ... - renders the same
/// lines for free), and the MCP layer delegates to it too, so the format
/// never drifts between surfaces.
pub fn render_issues(issues: &[Issue]) -> String {
    let mut out = String::from("validation failed:");
    for issue in issues {
        out.push_str("\n- ");
        out.push_str(issue.code);
        out.push(' ');
        out.push_str(severity_word(issue.severity));
        if let Some(node) = &issue.node {
            out.push_str(" (node `");
            out.push_str(node);
            out.push_str("`)");
        }
        out.push_str(&edges_segment(&issue.edges));
        out.push_str(": ");
        out.push_str(&issue.message);
    }
    out
}

#[derive(Debug, Default)]
pub struct ValidationReport {
    pub issues: Vec<Issue>,
}

impl ValidationReport {
    pub fn is_valid(&self) -> bool {
        !self.issues.iter().any(|i| i.severity == Severity::Error)
    }
    fn error(&mut self, code: &'static str, node: Option<&str>, msg: String) {
        self.issues
            .push(Issue::new(code, Severity::Error, node, msg));
    }
    fn warn(&mut self, code: &'static str, node: Option<&str>, msg: String) {
        self.issues
            .push(Issue::new(code, Severity::Warning, node, msg));
    }
    /// An error about these edges of `playbook` (each one of its own
    /// `edges`, found by identity).
    fn error_edges(
        &mut self,
        playbook: &Playbook,
        code: &'static str,
        node: Option<&str>,
        edges: &[&Edge],
        msg: String,
    ) {
        let rendered = rendered_edges(playbook, edges);
        self.issues
            .push(Issue::new(code, Severity::Error, node, msg).with_edges(rendered));
    }
    /// A warning about these edges of `playbook`.
    fn warn_edges(
        &mut self,
        playbook: &Playbook,
        code: &'static str,
        node: Option<&str>,
        edges: &[&Edge],
        msg: String,
    ) {
        let rendered = rendered_edges(playbook, edges);
        self.issues
            .push(Issue::new(code, Severity::Warning, node, msg).with_edges(rendered));
    }
}

/// The rendered addresses of `edges`, each found in `playbook.edges` by
/// identity, without repeats and in declaration order. An edge that is not one
/// of the playbook's own gets no address.
fn rendered_edges(playbook: &Playbook, edges: &[&Edge]) -> Vec<String> {
    let mut indexes: Vec<usize> = edges
        .iter()
        .filter_map(|e| playbook.edges.iter().position(|x| std::ptr::eq(x, *e)))
        .collect();
    indexes.sort_unstable();
    indexes.dedup();
    if indexes.is_empty() {
        return Vec::new();
    }
    let addressed = crate::edge_address::edge_addresses(playbook);
    let mut out: Vec<String> = Vec::new();
    for i in indexes {
        // Two edges sharing one id (V121) share its address: named once. An
        // address that does not parse back (a malformed authored id, V121)
        // is left out: an issue never carries a made-up address.
        if let Some(a) = addressed.get(i)
            && !out.contains(&a.rendered)
            && crate::edge_address::EdgeAddress::parse(&a.rendered).is_ok()
        {
            out.push(a.rendered.clone());
        }
    }
    out
}

#[derive(Debug, Default)]
pub struct ValidationContext {
    /// Names of the available project profiles (for a structural existence
    /// check). Full scope-aware resolution happens at run start.
    pub profiles: Vec<String>,
    /// Origin of the playbook being checked: a global playbook cannot
    /// reference a profile with `scope: project` (V14).
    pub playbook_origin: PlaybookOrigin,
    /// Non-secret facts about the installed connectors (spec
    /// 2026-08-16-webhook-ingest-design), keyed by connector name. Empty
    /// means the caller has no connector store to check against, in which
    /// case the connector rules that need it (V42, V43) stay silent, the
    /// same way `profiles` being empty leaves a global profile reference to
    /// the run-start resolver.
    pub connectors: std::collections::BTreeMap<String, crate::connector::resolve::ConnectorFacts>,
    /// The declared run output names of each `type: playbook` node's child
    /// with `output: outputs`, keyed by node id, for the children that
    /// resolved ([`ValidationContext::with_child_outputs`]). A node absent
    /// here is not checked (V46, V133).
    pub child_outputs: std::collections::BTreeMap<String, Vec<String>>,
    /// The executor pairs (agent, model) of each resolvable profile, keyed
    /// by `<scope>:<name>` (`project:` and `global:`), for the cloud rules
    /// (V220-V222). Empty means no check.
    pub profile_chains: std::collections::BTreeMap<String, Vec<(String, String)>>,
    /// The cloud catalogs as this machine has them (`crate::cloud_models`).
    pub cloud: Vec<crate::cloud_models::catalog::CatalogSnapshot>,
}

impl ValidationContext {
    /// The facts a stored definition is validated against: the profiles of the
    /// registry it lives in, its origin, and the installed connectors (so V42
    /// and V43 fire). The one constructor every validating surface uses -
    /// `apb validate`, MCP `playbook_validate`, the dashboard's playbook view,
    /// save, doctor and run start - so none of them checks against fewer facts
    /// than run start does.
    pub fn for_registry(reg: &crate::registry::Registry, origin: PlaybookOrigin) -> Self {
        Self {
            profiles: reg.profiles(),
            playbook_origin: origin,
            connectors: crate::connector::resolve::validation_facts(),
            child_outputs: Default::default(),
            profile_chains: profile_chains(reg, origin),
            cloud: crate::cloud_models::catalog::load_all(),
        }
    }

    /// Adds the declared run output names of every child of `playbook`
    /// that a `type: playbook` node with `output: outputs` reads, so V46 and
    /// V133 check reads of them. The child resolves as a run resolves it:
    /// its current version in the first scope of
    /// [`crate::scope::scope_candidates`] (the node's `scope`, from the
    /// parent's origin) that has it, `reg` standing for the parent's own
    /// store. A child that does not resolve is left unchecked.
    pub fn with_child_outputs(
        mut self,
        playbook: &Playbook,
        reg: &crate::registry::Registry,
    ) -> Self {
        use crate::scope::Origin;
        let parent = match self.playbook_origin {
            PlaybookOrigin::Project => Origin::Project { workspace_id: None },
            PlaybookOrigin::Global => Origin::Global,
        };
        let load = |id: &str, cand: &Origin| -> Option<crate::registry::LoadedPlaybook> {
            match (cand, &parent) {
                // The parent's own store.
                (Origin::Global, Origin::Global)
                | (Origin::Project { .. }, Origin::Project { .. }) => reg.load(id, None).ok(),
                (Origin::Global, _) => crate::store::global_playbooks_parent()
                    .and_then(|dir| crate::registry::Registry::open_dir(&dir).ok())
                    .and_then(|g| g.load(id, None).ok()),
                // A global parent names no project here.
                (Origin::Project { .. }, _) => None,
            }
        };
        for n in &playbook.nodes {
            let NodeKind::Playbook {
                playbook: child,
                output: crate::run_outputs::ChildOutput::Outputs,
                ..
            } = &n.kind
            else {
                continue;
            };
            let found = crate::scope::scope_candidates(child.scope, &parent)
                .iter()
                .find_map(|cand| load(&child.id, cand));
            if let Some(loaded) = found {
                let names = loaded.playbook.outputs.keys().map(String::from).collect();
                self.child_outputs.insert(n.id.clone(), names);
            }
        }
        self
    }
}

/// The executor pairs of every profile a definition in `reg` can bind: the
/// registry's own profiles (`project:`, for a project registry) and the
/// global ones (`global:`). An unreadable profile is left out (V14 and run
/// start report it).
fn profile_chains(
    reg: &crate::registry::Registry,
    origin: PlaybookOrigin,
) -> std::collections::BTreeMap<String, Vec<(String, String)>> {
    let mut out = std::collections::BTreeMap::new();
    let mut add = |scope: &str, dir: &std::path::Path| {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.filter_map(Result::ok) {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(doc) = std::fs::read_to_string(e.path().join("profile.yaml"))
                .ok()
                .and_then(|y| crate::profile::ProfileDoc::from_yaml(&y).ok())
            else {
                continue;
            };
            let pairs = doc
                .executor_pairs()
                .into_iter()
                .map(|(a, m)| (a.to_string(), m.to_string()))
                .collect();
            out.insert(cloud_models::chain_key(scope, &name), pairs);
        }
    };
    if origin == PlaybookOrigin::Project {
        add("project", &reg.base().join("profiles"));
    }
    if let Some(g) = crate::profile_store::global_dir() {
        add("global", &g);
    }
    out
}

pub fn validate(playbook: &Playbook, ctx: &ValidationContext) -> ValidationReport {
    let mut r = ValidationReport::default();
    check_unique_ids(playbook, &mut r); // V01, V02
    check_engine_ids(playbook, &mut r); // V68
    check_expected_duration(playbook, &mut r); // V19, V20
    check_finish(playbook, &mut r); // V21
    check_audience(playbook, &mut r); // V101
    check_playbook_ref(playbook, &mut r); // V22
    check_connectors(playbook, ctx, &mut r); // V23-V26, V42, V43, V69, V84
    connectors::check_untrusted_output(playbook, ctx, &mut r); // V187
    mcp::check_mcp_bindings(playbook, ctx, &mut r); // V300 to V303
    baseline::check_baseline(playbook, ctx, &mut r); // V62-V67
    follow_up::check_follow_up(playbook, ctx, &mut r); // V183-V186
    check_cache(playbook, &mut r); // V27, V28, V29
    check_edges(playbook, &mut r); // V30, V34
    check_interactive(playbook, &mut r); // V31, V32
    check_success_check(playbook, &mut r); // V33, V163
    nodes::check_protect(playbook, &mut r); // V75 (C6)
    check_start_finish(playbook, &mut r); // V03, V04, V05
    check_edges_exist(playbook, &mut r); // V06
    check_failure_policy(playbook, &mut r); // V35
    check_judge_nodes(playbook, &mut r); // V50-V58, V61 (issue #165 Part 5)
    check_judge_edges(playbook, &mut r); // V59, V60 (issue #165 Part 7)
    check_decision_opt_ins(playbook, ctx, &mut r); // V70, V71, V72, V73, V74
    decisions::check_undeclared_shipping(playbook, &mut r); // V90
    list::check_lists(playbook, ctx, &mut r); // V85-V89, V93-V95, V283, V288, V289
    budget::check_budget(playbook, &mut r); // V96-V98
    params::check_params(playbook, &mut r); // V99, V100, V177, V178, V340
    quality::check_quality(playbook, &mut r); // V102-V107
    known_problems::check_known_problems(playbook, &mut r); // V108-V111
    publish::check_publish(playbook, &mut r); // V116-V120, V140
    edges::check_edge_ids(playbook, &mut r); // V121
    edges::check_pair_caps(playbook, &mut r); // V122
    edges::check_one_of_order(playbook, &mut r); // V123, V124
    loop_items::check_loop_items(playbook, &mut r); // V164-V166
    edges::check_judge_values(playbook, &mut r); // V125
    edges::check_output_field_comparators(playbook, &mut r); // V169
    review::check_review_caps(playbook, &mut r); // V136
    review::check_review_status_values(playbook, &mut r); // V144
    review::check_review_options_routed(playbook, &mut r); // V145
    retry::check_retry_delay(playbook, &mut r); // V126-V130
    retry::check_stall_after(playbook, &mut r); // V174, V175
    outputs::check_outputs(playbook, ctx, &mut r); // V131-V135
    read_only::check_read_only(playbook, &mut r); // V137-V139
    results::check_results(playbook, &mut r); // V152-V154
    approval::check_approvals(playbook, &mut r); // V155-V158
    evidence::check_evidence(playbook, &mut r); // V159
    unattended::check_unattended(playbook, ctx, &mut r); // V141-V143
    output_types::check_output_types(playbook, &mut r); // V167, V168
    write_scope::check_write_scope(playbook, &mut r); // V170-V172
    deadline::check_deadline(playbook, &mut r); // V200
    concurrency::check_concurrency(playbook, &mut r); // V210, V211
    health::check_health(playbook, &mut r); // V212
    cloud_models::check_cloud_models(playbook, ctx, &mut r); // V220-V222
    review_form::check_review_form(playbook, &mut r); // V243-V247
    pilot::check_pilot(playbook, &mut r); // V240-V242
    readiness::check_readiness(playbook, &mut r); // V249, V250
    inbox_wait::check_inbox_waits(playbook, ctx, &mut r); // V284-V286
    inbox_wait::check_site_ids(playbook, &mut r); // V287
    if r.is_valid() {
        check_reachability(playbook, &mut r); // V07, V08
        check_conditions(playbook, &mut r); // V09, V10
        check_failure_gates(playbook, &mut r); // V350
        check_cycles(playbook, &mut r); // V11
        check_joins(playbook, &mut r); // V36, V37
        check_forks(playbook, &mut r); // V77, V78 (issue #195)
        check_join_requires(playbook, &mut r); // V79 (issue #195)
        check_scripts(playbook, &mut r); // V12
        check_templates(playbook, &mut r); // V13
        check_cross_branch_reads(playbook, &mut r); // V38
        previous_success::check_previous_success(playbook, &mut r); // V176
        check_refs(playbook, ctx, &mut r); // V14
        // V16 is retired (isolation is enforced now); V15 was never emitted.
        // Both are listed in codes::RETIRED_CODES, which keeps their numbers
        // from reuse.
        isolation::check_isolation(playbook, ctx, &mut r); // V112-V115
        untrusted::check_untrusted(playbook, &mut r); // V179-V182
        check_trigger(playbook, &mut r); // V17
        check_goal(playbook, &mut r); // V41
        check_session_handoff(playbook, &mut r); // V44, V45
        check_declared_fields(playbook, ctx, &mut r); // V46
        check_workdir(playbook, &mut r); // V47
        check_worktree(playbook, &mut r); // V48
        check_cache_key(playbook, &mut r); // V49
    }
    r
}

/// Whether a run of `playbook` can ask a decision model on its own: a
/// `judge` node, a `judge` edge condition, a list item check with `judge`,
/// or a `human_review` with `auto_decide`. A run of such a playbook
/// snapshots the machine's decisions settings at start even when no node
/// runs an agent; without a snapshot every such ask reads
/// `not_configured`. Here rather than in [`crate::judge`], which the schema
/// itself depends on.
pub fn asks_decision_models(playbook: &Playbook) -> bool {
    playbook.nodes.iter().any(|n| {
        matches!(n.kind, NodeKind::Judge { .. })
            || (matches!(n.kind, NodeKind::HumanReview { .. }) && n.auto_decide.is_some())
            || n.list
                .as_ref()
                .and_then(|l| l.check.as_ref())
                .is_some_and(|c| c.judge.is_some())
    }) || playbook
        .edges
        .iter()
        .any(|e| matches!(e.condition, Some(EdgeCondition::Judge { .. })))
}

/// Compiles glob patterns into a `GlobSet`. Shared by the validator (V29)
/// and by later cache-fingerprinting tasks, so the compiled matcher and the
/// error reporting stay identical between validate-time and run-time. On
/// failure, returns the offending pattern rather than the underlying
/// `globset` error so callers can report exactly which glob is invalid.
pub fn build_globset(globs: &[String]) -> Result<globset::GlobSet, String> {
    let mut builder = globset::GlobSetBuilder::new();
    for g in globs {
        builder.add(globset::Glob::new(g).map_err(|_| g.clone())?);
    }
    builder.build().map_err(|_| globs.join(","))
}

#[cfg(test)]
mod connector_tests {
    use super::*;
    use crate::schema::Playbook;

    fn ctx() -> ValidationContext {
        ValidationContext::default()
    }

    fn codes(yaml: &str) -> Vec<&'static str> {
        let playbook = Playbook::from_yaml(yaml).unwrap();
        validate(&playbook, &ctx())
            .issues
            .iter()
            .filter(|i| i.severity == Severity::Error)
            .map(|i| i.code)
            .collect()
    }

    const GOOD: &str = r#"
schema: 2
id: p
name: p
version: 1.0.0
nodes:
  - { id: start, type: start }
  - id: a
    type: agent_task
    prompt: hi
    profile: x
    connectors:
      - { name: telegram, accounts: [team-bot], functions: [send_message], max_calls: 50 }
      - jira
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: a, to: done }
"#;

    #[test]
    fn valid_connector_bindings_have_no_errors() {
        let c = codes(GOOD);
        assert!(c.is_empty(), "expected no errors, got {c:?}");
    }

    #[test]
    fn v23_invalid_connector_name_is_rejected() {
        let bad = GOOD.replace("name: telegram", "name: Telegram");
        assert!(codes(&bad).contains(&"V23"));
    }

    #[test]
    fn v23_invalid_account_entry_is_rejected() {
        let bad = GOOD.replace("accounts: [team-bot]", "accounts: [Team-Bot]");
        assert!(codes(&bad).contains(&"V23"));
    }

    #[test]
    fn v23_invalid_function_entry_is_rejected() {
        let bad = GOOD.replace("functions: [send_message]", "functions: [send-message]");
        assert!(codes(&bad).contains(&"V23"));
    }

    #[test]
    fn v24_duplicate_connector_name_is_rejected() {
        let bad = GOOD.replace("      - jira", "      - jira\n      - jira");
        assert!(codes(&bad).contains(&"V24"));
    }

    #[test]
    fn v25_duplicate_account_entry_is_rejected() {
        let bad = GOOD.replace("accounts: [team-bot]", "accounts: [team-bot, team-bot]");
        assert!(codes(&bad).contains(&"V25"));
    }

    #[test]
    fn v25_empty_function_entry_is_rejected() {
        let bad = GOOD.replace("functions: [send_message]", r#"functions: [""]"#);
        assert!(codes(&bad).contains(&"V25"));
    }

    #[test]
    fn v26_max_calls_zero_is_rejected() {
        let bad = GOOD.replace("max_calls: 50", "max_calls: 0");
        assert!(codes(&bad).contains(&"V26"));
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use crate::schema::Playbook;

    fn ctx() -> ValidationContext {
        ValidationContext::default()
    }

    /// Wraps a `nodes:`/`edges:` YAML fragment with the schema 2 preamble
    /// every playbook needs (schema/id/name/version), following the style of
    /// `connector_tests::GOOD` above.
    fn pb_yaml(body: &str) -> Playbook {
        let yaml = format!("schema: 2\nid: p\nname: p\nversion: 1.0.0\n{body}\n");
        Playbook::from_yaml(&yaml).unwrap()
    }

    /// All issues (errors and warnings) as `(code, severity)` pairs, so a
    /// warning-only code like V28 can be asserted without losing severity.
    fn codes(pb: &Playbook) -> Vec<(&'static str, Severity)> {
        validate(pb, &ctx())
            .issues
            .iter()
            .map(|i| (i.code, i.severity))
            .collect()
    }

    #[test]
    fn v27_cache_on_uncacheable_kind() {
        let pb = pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: c, type: condition, cache: auto }
edges: []"#,
        );
        assert!(codes(&pb).contains(&("V27", Severity::Error)));
    }

    #[test]
    fn v28_ttl_without_auto_mode() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, cache: { mode: off, ttl: 1h } }
edges: []"#,
        );
        assert!(codes(&pb).contains(&("V28", Severity::Warning)));
    }

    #[test]
    fn v29_invalid_glob() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - id: a
    type: agent_task
    prompt: hi
    cache: auto
    inputs: { files: ["src/[**"] }
edges: []"#,
        );
        assert!(codes(&pb).contains(&("V29", Severity::Error)));
    }
}

#[cfg(test)]
mod interactive_tests {
    use super::*;
    use crate::schema::Playbook;

    fn ctx() -> ValidationContext {
        ValidationContext::default()
    }

    /// Wraps a `nodes:`/`edges:` YAML fragment with the schema 2 preamble,
    /// mirroring `cache_tests::pb_yaml` above.
    fn pb_yaml(body: &str) -> Playbook {
        let yaml = format!("schema: 2\nid: p\nname: p\nversion: 1.0.0\n{body}\n");
        Playbook::from_yaml(&yaml).unwrap()
    }

    /// All issues as `(code, severity)` pairs, mirroring `cache_tests::codes`.
    fn codes(pb: &Playbook) -> Vec<(&'static str, Severity)> {
        validate(pb, &ctx())
            .issues
            .iter()
            .map(|i| (i.code, i.severity))
            .collect()
    }

    #[test]
    fn v31_companion_field_without_interactive_true() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, answer_by: supervisor }
edges: []"#,
        );
        assert!(codes(&pb).contains(&("V31", Severity::Error)));
        let report = validate(&pb, &ctx());
        let issue = report
            .issues
            .iter()
            .find(|i| i.code == "V31")
            .expect("expected a V31 error");
        assert!(
            issue.message.contains("interactive: true"),
            "V31 message must mention `interactive: true`, got: {}",
            issue.message
        );
    }

    #[test]
    fn v32_default_answer_without_timeout() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, interactive: true, default_answer: "x" }
edges: []"#,
        );
        assert!(codes(&pb).contains(&("V32", Severity::Error)));
        let report = validate(&pb, &ctx());
        let issue = report
            .issues
            .iter()
            .find(|i| i.code == "V32")
            .expect("expected a V32 error");
        assert!(
            issue.message.contains("question_timeout_seconds"),
            "V32 message must mention `question_timeout_seconds`, got: {}",
            issue.message
        );
    }

    #[test]
    fn well_formed_interactive_node_has_no_v31_or_v32() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, interactive: true, question_timeout_seconds: 60, default_answer: "x" }
edges: []"#,
        );
        let c = codes(&pb);
        assert!(!c.contains(&("V31", Severity::Error)), "got {c:?}");
        assert!(!c.contains(&("V32", Severity::Error)), "got {c:?}");
    }
}

#[cfg(test)]
mod success_check_tests {
    use super::*;
    use crate::schema::Playbook;

    fn ctx() -> ValidationContext {
        ValidationContext::default()
    }

    fn pb_yaml(body: &str) -> Playbook {
        let yaml = format!("schema: 2\nid: p\nname: p\nversion: 1.0.0\n{body}\n");
        Playbook::from_yaml(&yaml).unwrap()
    }

    fn error_codes(pb: &Playbook) -> Vec<&'static str> {
        validate(pb, &ctx())
            .issues
            .iter()
            .filter(|i| i.severity == Severity::Error)
            .map(|i| i.code)
            .collect()
    }

    #[test]
    fn v33_success_check_on_non_agent_task_is_rejected() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: sc, type: script, script: "scripts/x.sh", runner: sh, success_check: { marker: "DONE" } }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: sc }
  - { from: sc, to: done }"#,
        );
        assert!(error_codes(&pb).contains(&"V33"), "expected V33");
    }

    #[test]
    fn v33_empty_marker_is_rejected() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, success_check: { marker: "" } }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: a, to: done }"#,
        );
        assert!(error_codes(&pb).contains(&"V33"), "expected V33");
    }

    #[test]
    fn v33_whitespace_only_marker_is_rejected() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, success_check: { marker: "   " } }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: a, to: done }"#,
        );
        assert!(error_codes(&pb).contains(&"V33"), "expected V33");
    }

    #[test]
    fn valid_marker_on_agent_task_has_no_v33() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, success_check: { marker: "WAVE-COMPLETE" } }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: a, to: done }"#,
        );
        let c = error_codes(&pb);
        assert!(!c.contains(&"V33"), "got {c:?}");
    }

    #[test]
    fn valid_script_form_on_agent_task_has_no_v33_or_v12() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, success_check: "scripts/check.sh" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: a, to: done }"#,
        );
        let c = error_codes(&pb);
        assert!(!c.contains(&"V33"), "got {c:?}");
        assert!(!c.contains(&"V12"), "got {c:?}");
    }

    /// V163: a declared check scope names a glob, and each compiles; the
    /// scoped form is the script form (V12 applies to its path).
    #[test]
    fn v159_a_check_scope_names_valid_globs() {
        let with = |check: &str| {
            error_codes(&pb_yaml(&format!(
                "\ndefaults: {{ profile: x }}\nnodes:\n  - {{ id: s, type: start }}\n  - {{ id: a, type: agent_task, prompt: hi, success_check: {check} }}\n  - {{ id: done, type: finish, outcome: success }}\nedges:\n  - {{ from: s, to: a }}\n  - {{ from: a, to: done }}"
            )))
        };
        let ok = with(r#"{ script: scripts/check.sh, scope: ["src/**", "Cargo.toml"] }"#);
        assert!(!ok.contains(&"V163") && !ok.contains(&"V12"), "got {ok:?}");
        for bad in [
            r#"{ script: scripts/check.sh, scope: [] }"#,
            r#"{ script: scripts/check.sh, scope: [" "] }"#,
            r#"{ script: scripts/check.sh, scope: ["src/[" ] }"#,
        ] {
            assert!(with(bad).contains(&"V163"), "{bad}: {:?}", with(bad));
        }
        assert!(with(r#"{ script: ../check.sh, scope: ["src/**"] }"#).contains(&"V12"));
    }

    #[test]
    fn v12_script_form_outside_scripts_dir_is_rejected() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, success_check: "check.sh" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: a, to: done }"#,
        );
        assert!(error_codes(&pb).contains(&"V12"), "expected V12");
    }
}

#[cfg(test)]
mod join_value_tests {
    use super::*;
    use crate::schema::Playbook;

    fn pb_yaml(body: &str) -> Playbook {
        let yaml = format!("schema: 2\nid: p\nname: p\nversion: 1.0.0\n{body}\n");
        Playbook::from_yaml(&yaml).unwrap()
    }

    fn issues(pb: &Playbook) -> Vec<(&'static str, Severity)> {
        validate(pb, &ValidationContext::default())
            .issues
            .iter()
            .map(|i| (i.code, i.severity))
            .collect()
    }

    fn messages(pb: &Playbook, code: &str) -> Vec<String> {
        validate(pb, &ValidationContext::default())
            .issues
            .iter()
            .filter(|i| i.code == code)
            .map(|i| i.message.clone())
            .collect()
    }

    /// The classic diamond, with each merge edge's `join` suffix supplied by the
    /// caller (`", join: all"`, or `""` for a barrier-less fan-in).
    fn diamond(join_a: &str, join_b: &str) -> Playbook {
        pb_yaml(&format!(
            r#"
nodes:
  - {{ id: s, type: start }}
  - {{ id: a, type: prompt, prompt: "a" }}
  - {{ id: b, type: prompt, prompt: "b" }}
  - {{ id: j, type: prompt, prompt: "j" }}
  - {{ id: done, type: finish, outcome: success }}
edges:
  - {{ from: s, to: a }}
  - {{ from: s, to: b }}
  - {{ from: a, to: j{join_a} }}
  - {{ from: b, to: j{join_b} }}
  - {{ from: j, to: done }}"#
        ))
    }

    #[test]
    fn v36_unknown_join_value_is_an_error() {
        let pb = diamond(", join: al", ", join: all");
        assert!(
            issues(&pb).contains(&("V36", Severity::Error)),
            "expected V36 for `join: al`, got {:?}",
            issues(&pb)
        );
        let msgs = messages(&pb, "V36");
        assert!(
            msgs.iter().any(|m| m.contains("al") && m.contains("all")),
            "V36 must name the bad value and the expected ones, got: {msgs:?}"
        );
    }

    #[test]
    fn valid_join_values_have_no_join_issues() {
        for pb in [diamond(", join: all", ", join: all"), diamond("", "")] {
            let c = issues(&pb);
            assert!(!c.iter().any(|(code, _)| *code == "V36"), "got {c:?}");
            assert!(!c.iter().any(|(code, _)| *code == "V37"), "got {c:?}");
        }
    }

    #[test]
    fn v37_mixed_join_modes_on_one_node_warn() {
        let pb = diamond(", join: all", ", join: any");
        let c = issues(&pb);
        assert!(
            c.contains(&("V37", Severity::Warning)),
            "expected V37 for mixed all/any, got {c:?}"
        );
        assert!(
            !c.iter().any(|(code, _)| *code == "V36"),
            "valid values must not be V36, got {c:?}"
        );
        let msgs = messages(&pb, "V37");
        assert!(
            msgs.iter()
                .any(|m| m.contains("j") && m.contains("all") && m.contains("any")),
            "V37 must name the node and both modes, got: {msgs:?}"
        );
    }

    #[test]
    fn v37_does_not_fire_across_different_nodes() {
        // `join: all` into one node and `join: any` into another is not a mix.
        let pb = pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b" }
  - { id: j1, type: prompt, prompt: "j1" }
  - { id: j2, type: prompt, prompt: "j2" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: s, to: b }
  - { from: a, to: j1, join: all }
  - { from: b, to: j1, join: all }
  - { from: a, to: j2, join: any }
  - { from: b, to: j2, join: any }
  - { from: j1, to: done }
  - { from: j2, to: done }"#,
        );
        let c = issues(&pb);
        assert!(!c.iter().any(|(code, _)| *code == "V37"), "got {c:?}");
    }
}

#[cfg(test)]
mod cross_branch_read_tests {
    use super::*;
    use crate::schema::Playbook;

    fn pb_yaml(body: &str) -> Playbook {
        let yaml = format!("schema: 2\nid: p\nname: p\nversion: 1.0.0\n{body}\n");
        Playbook::from_yaml(&yaml).unwrap()
    }

    fn issues(pb: &Playbook) -> Vec<(&'static str, Severity)> {
        validate(pb, &ValidationContext::default())
            .issues
            .iter()
            .map(|i| (i.code, i.severity))
            .collect()
    }

    fn v38(pb: &Playbook) -> Vec<(Option<String>, String)> {
        validate(pb, &ValidationContext::default())
            .issues
            .iter()
            .filter(|i| i.code == "V38")
            .map(|i| (i.node.clone(), i.message.clone()))
            .collect()
    }

    fn assert_no_v38(pb: &Playbook) {
        let found = v38(pb);
        assert!(found.is_empty(), "expected no V38, got {found:?}");
    }

    /// Two parallel branches with no barrier between them: `b` reading `a` is a
    /// race, the two run concurrently.
    #[test]
    fn v38_read_of_a_parallel_sibling_warns() {
        let pb = pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b needs {{nodes.a.output}}" }
  - { id: j, type: prompt, prompt: "j" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: s, to: b }
  - { from: a, to: j }
  - { from: b, to: j }
  - { from: j, to: done }"#,
        );
        let found = v38(&pb);
        assert_eq!(found.len(), 1, "expected exactly one V38, got {found:?}");
        assert_eq!(found[0].0.as_deref(), Some("b"), "V38 owner is the reader");
        assert!(
            found[0].1.contains("nodes.a.output") && found[0].1.contains('b'),
            "V38 must name the reference and the reader, got: {found:?}"
        );
        assert!(
            issues(&pb).contains(&("V38", Severity::Warning)),
            "V38 is a warning, not an error"
        );
    }

    /// A field selector does not change what the read races with: the reader
    /// still needs `a` to have finished, so the 4-part form must warn exactly
    /// like the bare `nodes.a.output`.
    #[test]
    fn v38_read_of_a_parallel_sibling_with_a_field_selector_warns() {
        let pb = pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b needs {{nodes.a.output.verdict}}" }
  - { id: j, type: prompt, prompt: "j" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: s, to: b }
  - { from: a, to: j }
  - { from: b, to: j }
  - { from: j, to: done }"#,
        );
        let found = v38(&pb);
        assert_eq!(found.len(), 1, "expected exactly one V38, got {found:?}");
        assert_eq!(found[0].0.as_deref(), Some("b"), "V38 owner is the reader");
        assert!(
            found[0].1.contains("nodes.a.output"),
            "V38 must name the reference, got: {found:?}"
        );
    }

    /// The other half of the widening: a field selector must not manufacture a
    /// warning where the bare read has none. `b` runs strictly after `a` on a
    /// linear chain, so the 4-part read is as safely ordered as the 3-part one.
    #[test]
    fn a_field_selector_read_in_chain_order_is_clean() {
        assert_no_v38(&pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b needs {{nodes.a.output.verdict}}" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: a, to: b }
  - { from: b, to: done }"#,
        ));
    }

    /// The barrier-less diamond's merge point is an implicit all-join (Task 1),
    /// so it waits for both branches: reading both is safe.
    #[test]
    fn read_at_an_implicit_join_is_clean() {
        assert_no_v38(&pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b" }
  - { id: j, type: prompt, prompt: "{{nodes.a.output}} + {{nodes.b.report}}" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: s, to: b }
  - { from: a, to: j }
  - { from: b, to: j }
  - { from: j, to: done }"#,
        ));
    }

    /// Behind an explicit `join: all` the read is safe even one hop further
    /// downstream of the barrier.
    #[test]
    fn read_behind_an_explicit_join_is_clean() {
        assert_no_v38(&pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b" }
  - { id: j, type: prompt, prompt: "j" }
  - { id: after, type: prompt, prompt: "{{nodes.a.output}} and {{nodes.b.output}}" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: s, to: b }
  - { from: a, to: j, join: all }
  - { from: b, to: j, join: all }
  - { from: j, to: after }
  - { from: after, to: done }"#,
        ));
    }

    /// `join: any` fires on first arrival, so the other branch may still be
    /// running when the join node reads it.
    #[test]
    fn v38_read_at_an_any_join_warns() {
        let pb = pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b" }
  - { id: j, type: prompt, prompt: "{{nodes.a.output}}" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: s, to: b }
  - { from: a, to: j, join: any }
  - { from: b, to: j, join: any }
  - { from: j, to: done }"#,
        );
        let found = v38(&pb);
        assert_eq!(
            found.len(),
            1,
            "expected one V38 at an any-join, got {found:?}"
        );
        assert_eq!(found[0].0.as_deref(), Some("j"));
    }

    /// A linear chain guarantees every upstream node finished.
    #[test]
    fn linear_chain_read_is_clean() {
        assert_no_v38(&pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b saw {{nodes.a.output}}" }
  - { id: done, type: finish, outcome: success, prompt: "sum of {{nodes.a.output}} and {{nodes.b.output}}" }
edges:
  - { from: s, to: a }
  - { from: a, to: b }
  - { from: b, to: done }"#,
        ));
    }

    /// An either-or conditional fork merging back: the merge legitimately
    /// references both branches even though only one of them ran.
    #[test]
    fn either_or_conditional_merge_reading_both_branches_is_clean() {
        assert_no_v38(&pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: gate, type: condition }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b" }
  - { id: m, type: prompt, prompt: "{{nodes.a.output}} or {{nodes.b.output}}" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: gate }
  - { from: gate, to: a, condition: { type: node_status, node: gate, equals: success } }
  - { from: gate, to: b, condition: { type: node_status, node: gate, equals: failure } }
  - { from: a, to: m }
  - { from: b, to: m }
  - { from: m, to: done }"#,
        ));
    }

    /// A loop-carried read (reader and source inside one cycle) keeps
    /// first-arrival semantics on purpose and is an authoring idiom, not a race.
    #[test]
    fn loop_carried_read_is_clean() {
        assert_no_v38(&pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: work, type: prompt, prompt: "improve on {{nodes.review.output}}" }
  - { id: review, type: prompt, prompt: "review" }
  - { id: gate, type: condition, max_loops: 3 }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: work }
  - { from: work, to: review }
  - { from: review, to: gate }
  - { from: gate, to: work, condition: { type: node_status, node: gate, equals: failure } }
  - { from: gate, to: done, condition: { type: node_status, node: gate, equals: success } }"#,
        ));
    }

    /// The `defaults.on_failure` handler is entered from anywhere in the graph,
    /// so no drawn edge describes what preceded it and V38 stays silent. This is
    /// a SILENCE rule: a regression here is a false warning, not a missed one.
    #[test]
    fn v38_silent_for_the_on_failure_handler() {
        let pb = pb_yaml(
            r#"
defaults: { on_failure: h }
nodes:
  - { id: s, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: h, type: prompt, prompt: "handler reads {{nodes.a.output}}" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: s, to: h }
  - { from: a, to: done }
  - { from: h, to: done }"#,
        );
        assert_no_v38(&pb);
    }

    /// A node reading its own output is loop-carried by definition, never racy.
    #[test]
    fn v38_silent_for_a_self_read() {
        let pb = pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: a, type: prompt, prompt: "a rereads {{nodes.a.output}}" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: a, to: done }"#,
        );
        assert_no_v38(&pb);
    }

    /// An unknown source is V13's business. V38 defers rather than piling a
    /// second, less useful diagnosis on the same line.
    #[test]
    fn v38_silent_for_an_unknown_source_already_v13() {
        let pb = pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: b, type: prompt, prompt: "b needs {{nodes.missing.output}}" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: b }
  - { from: b, to: done }"#,
        );
        assert!(
            issues(&pb).contains(&("V13", Severity::Error)),
            "an unknown template source must still be V13"
        );
        assert_no_v38(&pb);
    }

    /// Not a sibling race but a strictly backwards read: `owner` is a genuine
    /// ancestor of `source`, so `source` cannot possibly have run yet.
    #[test]
    fn v38_read_of_a_strictly_downstream_node_warns() {
        let pb = pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: owner, type: prompt, prompt: "owner needs {{nodes.source.output}}" }
  - { id: source, type: prompt, prompt: "source" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: owner }
  - { from: owner, to: source }
  - { from: source, to: done }"#,
        );
        let found = v38(&pb);
        assert_eq!(found.len(), 1, "expected exactly one V38, got {found:?}");
        assert_eq!(
            found[0].0.as_deref(),
            Some("owner"),
            "V38 owner is the reader"
        );
    }

    /// The either-or merge is already pinned for the IMPLICIT acyclic fan-in.
    /// The explicit `join: all` branch must produce the same silence.
    #[test]
    fn either_or_merge_reading_both_branches_behind_explicit_join_all_is_clean() {
        let pb = pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: gate, type: condition }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b" }
  - { id: m, type: prompt, prompt: "merge {{nodes.a.output}} and {{nodes.b.output}}" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: gate }
  - { from: gate, to: a, condition: { type: node_status, node: gate, equals: success } }
  - { from: gate, to: b, condition: { type: node_status, node: gate, equals: failure } }
  - { from: a, to: m, join: all }
  - { from: b, to: m, join: all }
  - { from: m, to: done }"#,
        );
        assert_no_v38(&pb);
    }

    /// The old remedy told the author to put `join: all` on the edges into the
    /// reader, but the shape this rule most often catches gives the reader ONE
    /// incoming edge, and a join needs at least two to do anything at all.
    #[test]
    fn v38_message_does_not_advise_join_all_on_a_single_input_reader() {
        let pb = pb_yaml(
            r#"
nodes:
  - { id: s, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b needs {{nodes.a.output}}" }
  - { id: j, type: prompt, prompt: "j" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: s, to: b }
  - { from: a, to: j }
  - { from: b, to: j }
  - { from: j, to: done }"#,
        );
        let found = v38(&pb);
        assert_eq!(found.len(), 1, "expected exactly one V38, got {found:?}");
        let msg = &found[0].1;
        assert!(
            msg.contains("nodes.a.output"),
            "the message names the read: {msg}"
        );
        assert!(
            !msg.contains("join: all"),
            "V38 must not advise a join on a reader with one incoming edge: {msg}"
        );
        assert!(
            msg.contains("route the read behind"),
            "V38 must name the remedy that works: {msg}"
        );
    }
}

#[cfg(test)]
mod duplicate_route_tests {
    use super::*;
    use crate::schema::Playbook;

    fn ctx() -> ValidationContext {
        ValidationContext::default()
    }

    fn pb_yaml(body: &str) -> Playbook {
        let yaml = format!("schema: 2\nid: p\nname: p\nversion: 1.0.0\n{body}\n");
        Playbook::from_yaml(&yaml).unwrap()
    }

    fn error_codes(pb: &Playbook) -> Vec<&'static str> {
        validate(pb, &ctx())
            .issues
            .iter()
            .filter(|i| i.severity == Severity::Error)
            .map(|i| i.code)
            .collect()
    }

    fn v34_messages(pb: &Playbook) -> Vec<String> {
        validate(pb, &ctx())
            .issues
            .iter()
            .filter(|i| i.code == "V34")
            .map(|i| i.message.clone())
            .collect()
    }

    /// The issue-45 finding 7 shape: two edges from `finalize` both matching
    /// `failure`, pointing at different targets. First-match would send a
    /// failed finalize into the success finish.
    #[test]
    fn v34_identical_failure_conditions_different_targets() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: finalize, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
  - { id: aborted, type: finish, outcome: failure }
edges:
  - { from: s, to: finalize }
  - { from: finalize, to: done, condition: { type: node_status, node: finalize, equals: failure } }
  - { from: finalize, to: aborted, condition: { type: node_status, node: finalize, equals: failure } }"#,
        );
        assert!(error_codes(&pb).contains(&"V34"), "expected V34");
        let msgs = v34_messages(&pb);
        assert!(
            msgs.iter()
                .any(|m| m.contains("finalize") && m.contains("done") && m.contains("aborted")),
            "V34 must name the node and both targets, got: {msgs:?}"
        );
    }

    /// Success vs failure are different conditions; that is the normal branch shape.
    #[test]
    fn different_conditions_to_different_targets_is_ok() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: finalize, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
  - { id: aborted, type: finish, outcome: failure }
edges:
  - { from: s, to: finalize }
  - { from: finalize, to: done, condition: { type: node_status, node: finalize, equals: success } }
  - { from: finalize, to: aborted, condition: { type: node_status, node: finalize, equals: failure } }"#,
        );
        let c = error_codes(&pb);
        assert!(!c.contains(&"V34"), "got {c:?}");
    }

    /// Identical condition and the same target is redundant, not contradictory.
    #[test]
    fn identical_condition_same_target_is_ok() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: a, to: done, condition: { type: node_status, node: a, equals: success } }
  - { from: a, to: done, condition: { type: node_status, node: a, equals: success } }"#,
        );
        let c = error_codes(&pb);
        assert!(
            !c.contains(&"V34"),
            "same-target duplicates must not be V34, got {c:?}"
        );
    }

    /// Several unconditional edges from one node are parallel fan-out, not V34.
    #[test]
    fn parallel_unconditional_edges_are_ok() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi }
  - { id: b, type: agent_task, prompt: hi }
  - { id: join, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: s, to: b }
  - { from: a, to: join, join: all }
  - { from: b, to: join, join: all }
  - { from: join, to: done }"#,
        );
        let c = error_codes(&pb);
        assert!(
            !c.contains(&"V34"),
            "parallel fan-out must not be V34, got {c:?}"
        );
    }

    /// Two fallback edges with different targets: first-match takes only the first.
    #[test]
    fn v34_two_fallbacks_different_targets() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
  - { id: aborted, type: finish, outcome: failure }
edges:
  - { from: s, to: a }
  - { from: a, to: done, fallback: true }
  - { from: a, to: aborted, fallback: true }"#,
        );
        assert!(
            error_codes(&pb).contains(&"V34"),
            "expected V34 for dual fallbacks"
        );
    }

    /// An unconditional edge makes every conditional edge from the same node
    /// unreachable under first-match routing.
    #[test]
    fn v34_unconditional_shadows_conditional() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
  - { id: aborted, type: finish, outcome: failure }
edges:
  - { from: s, to: a }
  - { from: a, to: done }
  - { from: a, to: aborted, condition: { type: node_status, node: a, equals: failure } }"#,
        );
        assert!(
            error_codes(&pb).contains(&"V34"),
            "expected V34 for shadowing"
        );
        let msgs = v34_messages(&pb);
        assert!(
            msgs.iter().any(|m| m.contains("unreachable")),
            "V34 shadowing message must say unreachable, got: {msgs:?}"
        );
    }
}

/// The `output_field` condition variant (spec 2026-08-05 section 2.5): it names
/// a source node exactly like `node_status` and `output_match` do, so it must be
/// covered by the same V10 source checks (existence and happens-before) and take
/// part in V34 first-match duplicate detection.
#[cfg(test)]
mod output_field_condition_tests {
    use super::*;
    use crate::schema::Playbook;

    fn pb_yaml(body: &str) -> Playbook {
        let yaml = format!("schema: 2\nid: p\nname: p\nversion: 1.0.0\n{body}\n");
        Playbook::from_yaml(&yaml).unwrap()
    }

    fn error_codes(pb: &Playbook) -> Vec<&'static str> {
        validate(pb, &ValidationContext::default())
            .issues
            .iter()
            .filter(|i| i.severity == Severity::Error)
            .map(|i| i.code)
            .collect()
    }

    /// `check` routes on one field of `verify`'s structured output. `SOURCE` is
    /// the node the two conditions read, `SECOND` the second edge's `equals`.
    fn graph(source: &str, second: &str) -> Playbook {
        pb_yaml(&format!(
            r#"
defaults: {{ profile: x }}
nodes:
  - {{ id: s, type: start }}
  - {{ id: verify, type: agent_task, prompt: hi }}
  - {{ id: check, type: condition }}
  - {{ id: fix, type: agent_task, prompt: hi }}
  - {{ id: done, type: finish, outcome: success }}
edges:
  - {{ from: s, to: verify }}
  - {{ from: verify, to: check }}
  - {{ from: check, to: fix, condition: {{ type: output_field, node: {source}, field: verdict, equals: failed }} }}
  - {{ from: check, to: done, condition: {{ type: output_field, node: {source}, field: verdict, equals: {second} }} }}
  - {{ from: fix, to: done }}"#
        ))
    }

    #[test]
    fn a_valid_output_field_route_raises_nothing() {
        let c = error_codes(&graph("verify", "ok"));
        assert!(c.is_empty(), "expected a clean playbook, got {c:?}");
    }

    #[test]
    fn v10_output_field_referencing_an_unknown_node() {
        let c = error_codes(&graph("nope", "ok"));
        assert!(
            c.contains(&"V10"),
            "an output_field condition on an unknown node must be V10, got {c:?}"
        );
    }

    #[test]
    fn v10_output_field_referencing_a_node_that_cannot_run_first() {
        // `fix` only runs AFTER `check` routes to it, so its output can never be
        // available to `check`'s own routing decision.
        let c = error_codes(&graph("fix", "ok"));
        assert!(
            c.contains(&"V10"),
            "an output_field condition on a downstream node must be V10, got {c:?}"
        );
    }

    #[test]
    fn v34_two_identical_output_field_conditions_to_different_targets() {
        // Same node, field AND value: first-match takes only the first edge, so
        // the second target is unreachable.
        let c = error_codes(&graph("verify", "failed"));
        assert!(
            c.contains(&"V34"),
            "identical output_field routes to different targets must be V34, got {c:?}"
        );
    }
}

#[cfg(test)]
mod widened_condition_checks_tests {
    use super::*;
    use crate::schema::Playbook;

    fn pb_yaml(body: &str) -> Playbook {
        let yaml = format!("schema: 2\nid: p\nname: p\nversion: 1.0.0\n{body}\n");
        Playbook::from_yaml(&yaml).unwrap()
    }

    fn codes(pb: &Playbook) -> Vec<(&'static str, Severity)> {
        validate(pb, &ValidationContext::default())
            .issues
            .iter()
            .map(|i| (i.code, i.severity))
            .collect()
    }

    /// The conditions hang off `verify`, an agent_task, not off a condition node.
    /// `SOURCE` is the node the two conditions read.
    fn agent_owned(source: &str) -> Playbook {
        pb_yaml(&format!(
            r#"
defaults: {{ profile: x }}
nodes:
  - {{ id: s, type: start }}
  - {{ id: verify, type: agent_task, prompt: hi, expected_duration: 5m }}
  - {{ id: fix, type: agent_task, prompt: hi, expected_duration: 5m }}
  - {{ id: done, type: finish, outcome: success }}
edges:
  - {{ from: s, to: verify }}
  - {{ from: verify, to: fix, condition: {{ type: output_field, node: {source}, field: verdict, equals: failed }} }}
  - {{ from: verify, to: done, condition: {{ type: output_field, node: {source}, field: verdict, equals: ok }} }}
  - {{ from: fix, to: done }}"#
        ))
    }

    #[test]
    fn a_valid_output_field_route_off_an_agent_task_raises_nothing() {
        let c = codes(&agent_owned("verify"));
        assert!(c.is_empty(), "expected a clean playbook, got {c:?}");
    }

    #[test]
    fn v40_output_field_off_an_agent_task_referencing_an_unknown_node() {
        let c = codes(&agent_owned("nope"));
        assert!(
            c.contains(&("V40", Severity::Warning)),
            "an unknown condition source off a non-condition node must warn V40, got {c:?}"
        );
        assert!(
            !c.iter().any(|(code, _)| *code == "V10"),
            "V10 stays an error reserved for condition nodes, got {c:?}"
        );
    }

    #[test]
    fn v40_output_field_off_an_agent_task_referencing_a_downstream_node() {
        // `fix` only runs after `verify` routes to it, so its output can never
        // be available to `verify`'s own routing decision.
        let c = codes(&agent_owned("fix"));
        assert!(
            c.contains(&("V40", Severity::Warning)),
            "a downstream condition source off a non-condition node must warn V40, got {c:?}"
        );
    }

    #[test]
    fn v39_node_status_off_an_agent_task_missing_failure_branch_warns() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: verify, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: verify }
  - { from: verify, to: done, condition: { type: node_status, node: verify, equals: success } }"#,
        );
        let c = codes(&pb);
        assert!(
            c.contains(&("V39", Severity::Warning)),
            "node_status branches off a non-condition node that cover only one outcome must warn V39, got {c:?}"
        );
    }

    #[test]
    fn v10_and_v40_do_not_both_fire_on_the_same_condition_node() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: verify, type: agent_task, prompt: hi }
  - { id: check, type: condition }
  - { id: fix, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: verify }
  - { from: verify, to: check }
  - { from: check, to: fix, condition: { type: output_field, node: nope, field: verdict, equals: failed } }
  - { from: check, to: done, condition: { type: output_field, node: nope, field: verdict, equals: ok } }
  - { from: fix, to: done }"#,
        );
        let c = codes(&pb);
        assert!(
            c.iter()
                .any(|(code, sev)| *code == "V10" && *sev == Severity::Error),
            "a condition node keeps the V10 error, got {c:?}"
        );
        assert!(
            !c.iter().any(|(code, _)| *code == "V40"),
            "the owner-kind branch is exclusive, not additive, got {c:?}"
        );
    }

    /// A playbook with no conditional edges anywhere must be untouched by the
    /// widening: the loop now visits every node, so the early skip matters.
    #[test]
    fn a_plain_linear_playbook_gains_no_new_warning() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi, expected_duration: 5m }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: a, to: done }"#,
        );
        let c = codes(&pb);
        assert!(c.is_empty(), "expected a clean playbook, got {c:?}");
    }

    /// #88a: the issue asked for an unconditional edge to "count as V39
    /// coverage" for a `node_status` fan-out that only names `success`. That
    /// shape is already unreachable: an unconditional non-fallback edge
    /// alongside a conditional non-fallback edge out of the same node is a
    /// V34 duplicate-route error (`check_duplicate_route_edges`), and V34
    /// runs before `check_conditions` even starts (`validate` only calls it
    /// inside `if r.is_valid()`, which V34 as an error makes false). So the
    /// author sees V34, never V39, and `covered` does not need to also treat
    /// an unconditional edge as a covering branch.
    #[test]
    fn v34_fires_instead_of_v39_for_an_unconditional_edge_beside_a_node_status_fan_out() {
        let pb = pb_yaml(
            r#"
defaults: { profile: x }
nodes:
  - { id: s, type: start }
  - { id: verify, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
  - { id: aborted, type: finish, outcome: failure }
edges:
  - { from: s, to: verify }
  - { from: verify, to: done, condition: { type: node_status, node: verify, equals: success } }
  - { from: verify, to: aborted }"#,
        );
        let c = codes(&pb);
        assert!(
            c.iter()
                .any(|(code, sev)| *code == "V34" && *sev == Severity::Error),
            "expected V34 for the unconditional/conditional shadow, got {c:?}"
        );
        assert!(
            !c.iter().any(|(code, _)| *code == "V39"),
            "check_conditions must not run once V34 has made the report invalid, got {c:?}"
        );
    }

    /// #88b: `defaults.on_failure: stop` already handles any node whose
    /// failure has no explicit edge, so the "missing failure branch" warning
    /// would be false. Mirrors the V38 precedent at
    /// `v38_silent_for_the_on_failure_handler`.
    #[test]
    fn v39_silent_when_on_failure_is_stop() {
        let pb = pb_yaml(
            r#"
defaults: { on_failure: stop, profile: x }
nodes:
  - { id: s, type: start }
  - { id: verify, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: verify }
  - { from: verify, to: done, condition: { type: node_status, node: verify, equals: success } }"#,
        );
        let c = codes(&pb);
        assert!(
            !c.iter().any(|(code, _)| *code == "V39"),
            "on_failure: stop already handles an unrouted failure, V39 must stay silent, got {c:?}"
        );
    }

    /// #88b: same as above, but the policy routes to a node instead of
    /// stopping. Both `Stop` and `Node(_)` handle an unrouted failure; only
    /// `Route` (the default) leaves it unhandled.
    #[test]
    fn v39_silent_when_on_failure_routes_to_a_node() {
        let pb = pb_yaml(
            r#"
defaults: { on_failure: h, profile: x }
nodes:
  - { id: s, type: start }
  - { id: verify, type: agent_task, prompt: hi }
  - { id: h, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: verify }
  - { from: s, to: h }
  - { from: verify, to: done, condition: { type: node_status, node: verify, equals: success } }
  - { from: h, to: done }"#,
        );
        let c = codes(&pb);
        assert!(
            !c.iter().any(|(code, _)| *code == "V39"),
            "on_failure routing to a node already handles an unrouted failure, V39 must stay silent, got {c:?}"
        );
    }

    /// The `on_failure` policy disposes of an unrouted FAILURE and nothing
    /// else, so it may only silence the missing-failure branch. A fan-out that
    /// covers failure but not success leaves the success outcome with no route
    /// at all, which no policy handles, and must still warn under `stop` (and
    /// equally under a node policy).
    #[test]
    fn v39_still_fires_when_success_is_the_uncovered_outcome() {
        let pb = pb_yaml(
            r#"
defaults: { on_failure: stop, profile: x }
nodes:
  - { id: s, type: start }
  - { id: verify, type: agent_task, prompt: hi }
  - { id: aborted, type: finish, outcome: failure }
edges:
  - { from: s, to: verify }
  - { from: verify, to: aborted, condition: { type: node_status, node: verify, equals: failure } }"#,
        );
        let c = codes(&pb);
        assert!(
            c.contains(&("V39", Severity::Warning)),
            "an uncovered success outcome is not disposed of by on_failure, V39 should warn, got {c:?}"
        );
    }

    /// Positive counterpart to the two silence tests above: an explicit
    /// `route` policy (the default) leaves the failure unhandled, so V39 must
    /// not be over-suppressed.
    #[test]
    fn v39_still_fires_when_on_failure_is_route() {
        let pb = pb_yaml(
            r#"
defaults: { on_failure: route, profile: x }
nodes:
  - { id: s, type: start }
  - { id: verify, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: verify }
  - { from: verify, to: done, condition: { type: node_status, node: verify, equals: success } }"#,
        );
        let c = codes(&pb);
        assert!(
            c.contains(&("V39", Severity::Warning)),
            "an explicit route policy must not be over-suppressed, V39 should still warn, got {c:?}"
        );
    }

    /// #88b: the `on_failure` handler is entered from anywhere in the graph,
    /// so no drawn edge describes what preceded it, and a condition on the
    /// handler reading another node must not be told that node "cannot
    /// execute before" it. Mirrors the V38 precedent at
    /// `v38_silent_for_the_on_failure_handler`.
    #[test]
    fn v40_silent_for_the_on_failure_handler() {
        let pb = pb_yaml(
            r#"
defaults: { on_failure: h, profile: x }
nodes:
  - { id: s, type: start }
  - { id: a, type: agent_task, prompt: hi }
  - { id: h, type: agent_task, prompt: hi }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: s, to: a }
  - { from: s, to: h }
  - { from: a, to: done }
  - { from: h, to: done, condition: { type: output_field, node: a, field: verdict, equals: ok } }"#,
        );
        let c = codes(&pb);
        assert!(
            !c.iter().any(|(code, _)| *code == "V40"),
            "the on_failure handler is entered from anywhere, no drawn edge describes what preceded it, V40 must stay silent, got {c:?}"
        );
    }
}

#[cfg(test)]
mod decision_model_tests {
    use super::*;

    const JUDGE_PB: &str = "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - id: check\n    type: judge\n    state: { task: x }\n    questions:\n      risky: { type: noul, instructions: Is it risky }\n    on_unavailable: fail\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: check }\n  - { from: check, to: done }\n";

    /// Every way a run asks a decision model on its own makes the playbook
    /// one that asks; a playbook of agents, scripts and plain reviews does
    /// not.
    #[test]
    fn asks_decision_models_sees_every_judge_site() {
        let plain = "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - { id: work, type: agent_task, prompt: hi, profile: x }\n  - { id: gate, type: human_review }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: work }\n  - { from: work, to: gate }\n  - { from: gate, to: done }\n";
        let ask = |yaml: &str| asks_decision_models(&Playbook::from_yaml(yaml).unwrap());
        assert!(!ask(plain));
        assert!(ask(JUDGE_PB));
        let edge = plain.replace(
            "  - { from: work, to: gate }\n",
            "  - { from: work, to: gate, condition: { type: judge, question: ok, min_p: 0.5, on_unavailable: true } }\n",
        );
        assert!(ask(&edge));
        let list = plain.replace(
            "  - { id: work, type: agent_task, prompt: hi, profile: x }\n",
            "  - id: work\n    type: agent_task\n    prompt: hi\n    profile: x\n    list:\n      items: { inline: [ { id: a } ] }\n      check: { judge: { state: { out: x }, instructions: ok, criteria: { pass: null, fail: null } } }\n",
        );
        assert!(ask(&list));
        let auto = plain.replace(
            "  - { id: gate, type: human_review }\n",
            "  - { id: gate, type: human_review, options: [approve, needs_changes], auto_decide: { allow: [needs_changes] } }\n",
        );
        assert!(ask(&auto));
    }
}

#[cfg(test)]
mod failure_gate_tests {
    use super::*;
    use crate::schema::Playbook;

    /// A script gate `check` with one unconditional edge into the agent step
    /// `write` before the finish; `head` adds top-level keys, `extra` nodes
    /// and `edges` edges.
    fn gate(head: &str, extra: &str, edges: &str) -> Playbook {
        Playbook::from_yaml(&format!(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndefaults: {{ profile: x{head} }}\nnodes:\n  - {{ id: start, type: start }}\n  - {{ id: check, type: script, script: scripts/check.sh, runner: sh }}\n  - {{ id: write, type: agent_task, prompt: write }}\n{extra}  - {{ id: done, type: finish, outcome: success }}\nedges:\n  - {{ from: start, to: check }}\n{edges}  - {{ from: write, to: done }}\n"
        ))
        .unwrap()
    }

    const CARRY: &str = "  - { from: check, to: write }\n";

    fn issues(pb: &Playbook) -> Vec<(&'static str, Severity, String)> {
        validate(pb, &ValidationContext::default())
            .issues
            .into_iter()
            .map(|i| (i.code, i.severity, i.message))
            .collect()
    }

    fn v350(pb: &Playbook) -> Vec<(Severity, String)> {
        issues(pb)
            .into_iter()
            .filter(|(c, _, _)| *c == "V350")
            .map(|(_, s, m)| (s, m))
            .collect()
    }

    #[test]
    fn v350_fires_on_a_script_gate_before_a_writer() {
        let found = v350(&gate("", "", CARRY));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, Severity::Warning);
    }

    #[test]
    fn v350_names_the_gate_and_the_target() {
        let found = v350(&gate("", "", CARRY));
        let message = &found[0].1;
        for part in [
            "`check`",
            "`write`",
            "defaults.on_failure: stop",
            "`fallback` edge",
            "pair of `node_status` edges",
        ] {
            assert!(message.contains(part), "{part}: {message}");
        }
        let issue = validate(&gate("", "", CARRY), &ValidationContext::default())
            .issues
            .into_iter()
            .find(|i| i.code == "V350")
            .unwrap();
        assert_eq!(issue.node.as_deref(), Some("check"));
    }

    #[test]
    fn v350_is_silent_with_on_failure_stop() {
        assert!(v350(&gate(", on_failure: stop", "", CARRY)).is_empty());
    }

    #[test]
    fn v350_is_silent_with_a_named_handler() {
        let pb = gate(
            ", on_failure: rescue",
            "  - { id: rescue, type: finish, outcome: failure }\n",
            CARRY,
        );
        assert!(v350(&pb).is_empty());
    }

    #[test]
    fn v350_is_silent_with_a_fallback_edge() {
        let pb = gate(
            "",
            "  - { id: bad, type: finish, outcome: failure }\n",
            "  - { from: check, to: write }\n  - { from: check, to: bad, fallback: true }\n",
        );
        assert!(v350(&pb).is_empty(), "{:?}", issues(&pb));
    }

    #[test]
    fn v350_is_silent_when_the_target_routes_on_the_script() {
        let pb = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - { id: build, type: script, script: scripts/b.sh, runner: sh }\n  - { id: check, type: condition }\n  - { id: done, type: finish, outcome: success }\n  - { id: bad, type: finish, outcome: failure }\nedges:\n  - { from: start, to: build }\n  - { from: build, to: check }\n  - { from: check, to: done, condition: { type: node_status, node: build, equals: success } }\n  - { from: check, to: bad, condition: { type: node_status, node: build, equals: failure } }\n",
        )
        .unwrap();
        assert!(v350(&pb).is_empty(), "{:?}", issues(&pb));
    }

    #[test]
    fn v350_is_silent_before_a_finish() {
        let pb = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - { id: check, type: script, script: scripts/c.sh, runner: sh }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: check }\n  - { from: check, to: done }\n",
        )
        .unwrap();
        assert!(v350(&pb).is_empty(), "{:?}", issues(&pb));
    }

    #[test]
    fn v350_is_silent_on_an_agent_task() {
        let pb = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndefaults: { profile: x }\nnodes:\n  - { id: start, type: start }\n  - { id: check, type: agent_task, prompt: check }\n  - { id: write, type: agent_task, prompt: write }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: check }\n  - { from: check, to: write }\n  - { from: write, to: done }\n",
        )
        .unwrap();
        assert!(v350(&pb).is_empty(), "{:?}", issues(&pb));
    }

    #[test]
    fn v350_is_silent_on_a_definition_with_an_error() {
        // An edge into a node that does not exist (an error) beside the
        // carrying edge.
        let pb = gate(
            "",
            "",
            "  - { from: check, to: write }\n  - { from: check, to: nowhere }\n",
        );
        let all = issues(&pb);
        assert!(all.iter().any(|(_, s, _)| *s == Severity::Error), "{all:?}");
        assert!(v350(&pb).is_empty(), "{all:?}");
    }

    #[test]
    fn the_pair_of_status_edges_to_one_target_validates_without_v34_v39_or_v350() {
        let pb = gate(
            "",
            "",
            "  - { from: check, to: write, condition: { type: node_status, node: check, equals: success } }\n  - { from: check, to: write, condition: { type: node_status, node: check, equals: failure } }\n",
        );
        let all = issues(&pb);
        for code in ["V34", "V39", "V350"] {
            assert!(!all.iter().any(|(c, _, _)| *c == code), "{code}: {all:?}");
        }
        assert!(
            validate(&pb, &ValidationContext::default()).is_valid(),
            "{all:?}"
        );
    }
}
