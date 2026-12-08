//! The repair actions of a run that ended `failed` (spec failure-gate D6,
//! playbook-scope D5): patch the playbook where it lives (a project or a
//! global run that did not read external data, see
//! [`RepairView::patchable`]), start it again as a new run linked to this
//! one, and re-run the failed node in the run's own definition. Built from
//! the run's repair object ([`crate::run_view::RepairView`]).

use super::args::{given, optional, supplied};
use super::types::{ActionCode, ActionTarget, NextAction, Principal};
use crate::run_view::RepairView;

/// The hint of `patch_playbook`'s optional `scripts`.
const SCRIPTS_HINT: &str = "the scripts to write over the version's scripts, each path relative to scripts/, when the cause is in a script; remove_scripts deletes one";

/// The hint of `rerun_from_run`'s `params`.
const PARAMS_HINT: &str = "the params of this run are in repair.params; give the redacted ones again; a param left out takes its remembered value or default, and a required one without either is refused param_needs_value";

/// The repair actions of `repair`, the repair object of run `run_id`, in
/// their order: `patch_playbook` when the driver may patch the playbook,
/// `rerun_from_run` when the run's scope is known, and `resume_run` with
/// `from_node` when a failed node is named.
pub(super) fn actions(run_id: &str, repair: &RepairView) -> Vec<NextAction> {
    let node = repair.node.as_deref();
    let what = match node {
        Some(n) => format!("what failed at `{n}`"),
        None => "what failed".to_string(),
    };
    let target = ActionTarget {
        node: repair.node.clone(),
        ..ActionTarget::default()
    };
    let action = |code, args, principals, reason| NextAction {
        code,
        run_id: run_id.to_string(),
        target: target.clone(),
        args,
        principals,
        ready: true,
        not_ready: None,
        auto: None,
        command: None,
        unattended: None,
        person_only: false,
        caller_refusal: None,
        reason,
    };
    let host_or_person = || vec![Principal::Person, Principal::Host];
    let id = repair.playbook_id.as_str();
    let scope = repair.scope.as_str();
    let mut out = Vec::new();
    if repair.patchable {
        out.push(action(
            ActionCode::PatchPlaybook,
            vec![
                given("id", id),
                given("scope", scope),
                supplied(
                    "yaml",
                    &format!(
                        "the corrected definition: read the current one, its scripts included, with playbook_get detail full and scope {scope}, change {what}"
                    ),
                ),
                optional("scripts", SCRIPTS_HINT),
            ],
            host_or_person(),
            format!(
                "patch the {scope} playbook `{id}`: read it with playbook_get, change {what}, write a new version with playbook_update, both with scope {scope}"
            ),
        ));
    }
    if repair.scope != crate::run_view::SCOPE_UNKNOWN {
        out.push(action(
            ActionCode::RerunFromRun,
            vec![
                given("id", id),
                given("scope", &repair.scope),
                given("continued_from", run_id),
                optional("params", PARAMS_HINT),
            ],
            host_or_person(),
            "start the playbook again as a new run linked to this one".to_string(),
        ));
    }
    if let Some(n) = node {
        out.push(action(
            ActionCode::ResumeRun,
            vec![given("from_node", n)],
            vec![Principal::Person, Principal::Operator, Principal::Host],
            format!(
                "re-run `{n}` in the run's own definition (or a step of repair.fed_by, whose output it checked, with run_resume from_node)"
            ),
        ));
    }
    out
}
