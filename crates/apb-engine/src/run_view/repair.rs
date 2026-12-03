//! What the agent driving a failed run needs to repair it (spec
//! failure-gate D6): the failed node, its status and output tail, the steps
//! that fed it, the run's playbook and version, its scope, its params with
//! the sensitive ones redacted, and whether the driver may patch the
//! playbook. The output is redacted before it is clipped, so a cut never
//! splits a secret value the redactor would then miss; every surface still
//! passes the whole object through the run redaction it already applies to
//! its answer.

use std::collections::BTreeMap;
use std::path::Path;

use crate::event::EventPayload;
use crate::run_origin::RunScope;
use crate::run_redact::RunRedactor;
use crate::state::{NodeStatus, RunStatus};

use super::RunView;

/// How many bytes of the failed node's output `repair.output` keeps: the
/// last ones, where a script prints why it failed.
pub const REPAIR_OUTPUT_MAX_BYTES: usize = 4096;

/// Why a global run's playbook cannot be patched by this apb version.
pub const WHY_NOT_GLOBAL: &str = "a global playbook cannot be updated by this apb version; rerun or resume it, or ask the person to change it";

/// Why a run whose journal does not read whole is not patched: its scope
/// is unknown.
pub const WHY_NOT_UNREADABLE: &str = "the run's journal does not read whole, so apb cannot tell whether its playbook is a project or a global one; ask the person before changing or starting it again";

/// The scope of a run whose journal does not read whole.
pub const SCOPE_UNKNOWN: &str = "unknown";

/// Why a run that read external data is not patched, whatever its scope:
/// nothing it produced steers a later run (`docs/EXTERNAL-DATA.md`).
pub const WHY_NOT_EXTERNAL_DATA: &str = "the run read external data, and a run that read external data does not steer a playbook change; rerun or resume it, or ask the person to change the playbook";

/// Why a shipped playbook is not patched.
pub const WHY_NOT_SHIPPED: &str = "the playbook ships with apb: a defect in it is an apb defect, report it (see docs/FEEDBACK-LOOP.md) instead of patching it";

/// The repair object of a run that ended `failed`.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RepairView {
    /// The node the run failed at, `null` when none is named (a goal
    /// check, a drive error).
    pub node: Option<String>,
    /// `failed` or `timed_out`; `null` with `node`.
    pub status: Option<String>,
    /// The node's latest output, its last [`REPAIR_OUTPUT_MAX_BYTES`].
    pub output: String,
    pub output_clipped: bool,
    /// The sources of the latest traversals into the node: the steps whose
    /// output it received.
    pub fed_by: Vec<String>,
    pub playbook_id: String,
    pub playbook_version: String,
    /// `project` or `global`, the scope of the run's recorded definition;
    /// `unknown` when the run's journal does not read whole.
    pub scope: String,
    /// The run's params, sensitive values redacted; `null` when the run's
    /// `run.yaml` does not read.
    pub params: Option<BTreeMap<String, String>>,
    /// Whether the driver may patch the playbook (a project playbook whose
    /// id is not reserved for the playbooks apb ships, in a run that did
    /// not read external data).
    pub patchable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub why_not: Option<String>,
}

impl RunView {
    /// The node a run that ended `failed` failed at: the node of the latest
    /// `run_error` naming one whose latest `node_finished` is `failed` or
    /// `timed_out`, with that status. `None` for any other end, and for a
    /// failure that names no failed node (a goal check, a drive error).
    pub fn failed_node(&self) -> Option<(String, NodeStatus)> {
        if self.run_status != RunStatus::Failed {
            return None;
        }
        self.events.iter().rev().find_map(|e| match &e.payload {
            EventPayload::RunError {
                node: Some(node), ..
            } => {
                let status = latest_finish(self, node).map(|(s, _)| NodeStatus::from_label(s))?;
                matches!(status, NodeStatus::Failed | NodeStatus::TimedOut)
                    .then(|| (node.clone(), status))
            }
            _ => None,
        })
    }

    /// The repair object of a run that ended `failed`; `None` for any other
    /// end. `run_dir` is read for the run's params and its scope (the
    /// journal read whole, as a patch of the run reads it); `redactor`
    /// redacts the output before it is clipped and names the declared
    /// secret params.
    pub fn repair(&self, run_dir: &Path, redactor: &RunRedactor) -> Option<RepairView> {
        let mut view = self.repair_with(run_dir, |out| redactor.redact_str(out))?;
        view.params = crate::run_config::read_run_config(run_dir)
            .ok()
            .map(|cfg| redactor.params(&cfg.params).0);
        Some(view)
    }

    /// The repair object with `redact` applied to the failed node's output
    /// before the clip, and the params left out: the next actions, which
    /// read neither, drop the output.
    pub(crate) fn repair_with(
        &self,
        run_dir: &Path,
        redact: impl Fn(&str) -> String,
    ) -> Option<RepairView> {
        if self.run_status != RunStatus::Failed {
            return None;
        }
        let failed = self.failed_node();
        let (output, output_clipped) = failed
            .as_ref()
            .and_then(|(node, _)| latest_finish(self, node))
            .map(|(_, out)| crate::run_wait::clip::clip_tail(&redact(out), REPAIR_OUTPUT_MAX_BYTES))
            .unwrap_or_default();
        let fed_by = failed
            .as_ref()
            .map(|(node, _)| fed_by(self, node))
            .unwrap_or_default();
        let (playbook_id, playbook_version) =
            crate::scheduler::playbook_ref_of(&self.events).unwrap_or_default();
        let scope = crate::run_origin::run_scope(run_dir);
        let why_not = match scope {
            _ if crate::external_data::is_flagged(run_dir) => Some(WHY_NOT_EXTERNAL_DATA),
            _ if apb_core::bundled::is_reserved_id(&playbook_id) => Some(WHY_NOT_SHIPPED),
            RunScope::Global => Some(WHY_NOT_GLOBAL),
            RunScope::Unreadable => Some(WHY_NOT_UNREADABLE),
            RunScope::Project => None,
        };
        Some(RepairView {
            status: failed.as_ref().map(|(_, s)| s.as_str().to_string()),
            node: failed.map(|(n, _)| n),
            output,
            output_clipped,
            fed_by,
            playbook_id,
            playbook_version,
            scope: match scope {
                RunScope::Global => "global",
                RunScope::Project => "project",
                RunScope::Unreadable => SCOPE_UNKNOWN,
            }
            .to_string(),
            params: None,
            patchable: scope == RunScope::Project && why_not.is_none(),
            why_not: why_not.map(str::to_string),
        })
    }
}

/// The status and output of `node`'s latest `node_finished`.
fn latest_finish<'a>(view: &'a RunView, node: &str) -> Option<(&'a str, &'a str)> {
    view.events.iter().rev().find_map(|e| match &e.payload {
        EventPayload::NodeFinished {
            node: n,
            status,
            output,
            ..
        } if n == node => Some((status.as_str(), output.as_str())),
        _ => None,
    })
}

/// The sources of the traversals into `node` that fed its latest execution:
/// those after its previous start and before its latest one (before its
/// latest finish for a node that journals no start), each once, in journal
/// order.
fn fed_by(view: &RunView, node: &str) -> Vec<String> {
    let marks: Vec<u64> = view
        .events
        .iter()
        .filter(|e| matches!(&e.payload, EventPayload::NodeStarted { node: n, .. } if n == node))
        .map(|e| e.seq)
        .collect();
    let (from, to) = match marks.as_slice() {
        [] => (
            0,
            view.events
                .iter()
                .rev()
                .find(|e| {
                    matches!(&e.payload, EventPayload::NodeFinished { node: n, .. } if n == node)
                })
                .map_or(u64::MAX, |e| e.seq),
        ),
        [.., prev, last] => (*prev, *last),
        [last] => (0, *last),
    };
    let mut out: Vec<String> = Vec::new();
    for e in &view.events {
        if let EventPayload::EdgeTraversed { from: f, to: t, .. } = &e.payload
            && t == node
            && e.seq > from
            && e.seq < to
            && !out.contains(f)
        {
            out.push(f.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::EventLog;

    /// A run directory under a fresh project with the journal `events` and,
    /// when given, its `playbook.yaml` and `run.yaml`.
    struct Run {
        _tmp: tempfile::TempDir,
        dir: std::path::PathBuf,
    }

    impl Run {
        fn new(events: Vec<EventPayload>) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join(".apb/runs/r1");
            std::fs::create_dir_all(&dir).unwrap();
            let mut log = EventLog::create(&dir).unwrap();
            for p in events {
                log.append(p).unwrap();
            }
            Run { _tmp: tmp, dir }
        }

        fn view(&self) -> RunView {
            RunView::load(&self.dir, "r1").unwrap()
        }

        fn repair(&self) -> Option<RepairView> {
            let redactor = RunRedactor::for_run(self._tmp.path(), &self.dir);
            self.view().repair(&self.dir, &redactor)
        }
    }

    fn started(playbook: &str, version: &str) -> EventPayload {
        EventPayload::RunStarted {
            playbook: playbook.into(),
            version: version.into(),
            definition: None,
            external_data: false,
        }
    }

    fn json(v: serde_json::Value) -> EventPayload {
        serde_json::from_value(v).unwrap()
    }

    fn node_started(node: &str) -> EventPayload {
        EventPayload::NodeStarted {
            node: node.into(),
            attempt: 1,
        }
    }

    fn finished(node: &str, status: &str, output: &str) -> EventPayload {
        EventPayload::node_finished(node, status, 1, output)
    }

    fn hop(from: &str, to: &str) -> EventPayload {
        EventPayload::hop(from, to, false, true, Vec::new())
    }

    fn run_error(node: Option<&str>, reason: &str) -> EventPayload {
        EventPayload::RunError {
            node: node.map(str::to_string),
            reason: reason.into(),
        }
    }

    fn run_finished(outcome: &str) -> EventPayload {
        EventPayload::RunFinished {
            outcome: outcome.into(),
        }
    }

    /// `start -> check`, `check` failed with `output`, the run stopped there.
    fn stopped_at_check(playbook: &str, output: &str) -> Vec<EventPayload> {
        vec![
            started(playbook, "1.2.0"),
            node_started("start"),
            finished("start", "succeeded", ""),
            hop("start", "check"),
            node_started("check"),
            finished("check", "failed", output),
            run_error(Some("check"), "gate refused"),
            run_finished("failed"),
        ]
    }

    fn global_origin() -> EventPayload {
        json(serde_json::json!({"type": "run_provenance", "origin": "global"}))
    }

    #[test]
    fn failed_node_is_the_run_errors_failed_node() {
        let run = Run::new(stopped_at_check("p", "gate refused"));
        assert_eq!(
            run.view().failed_node(),
            Some(("check".to_string(), NodeStatus::Failed))
        );
        let mut timed = stopped_at_check("p", "slow");
        timed[5] = finished("check", "timed_out", "slow");
        let run = Run::new(timed);
        assert_eq!(
            run.view().failed_node(),
            Some(("check".to_string(), NodeStatus::TimedOut))
        );
    }

    #[test]
    fn failed_node_is_none_for_a_goal_failure() {
        let run = Run::new(vec![
            started("p", "1.0.0"),
            node_started("start"),
            finished("start", "succeeded", ""),
            run_error(None, "goal not met"),
            run_finished("failed"),
        ]);
        assert_eq!(run.view().failed_node(), None);
        let repair = run.repair().expect("a failed run has a repair object");
        assert_eq!(repair.node, None);
        assert_eq!(repair.status, None);
        assert_eq!(repair.output, "");
        // A run error naming a node that succeeded (a dead end) names none.
        let run = Run::new(vec![
            started("p", "1.0.0"),
            node_started("work"),
            finished("work", "succeeded", "ok"),
            run_error(Some("work"), "no edge can be taken from `work`"),
            run_finished("failed"),
        ]);
        assert_eq!(run.view().failed_node(), None);
    }

    #[test]
    fn repair_of_a_project_run_is_patchable() {
        let run = Run::new(stopped_at_check("p", "gate refused"));
        let repair = run.repair().unwrap();
        assert_eq!(repair.node.as_deref(), Some("check"));
        assert_eq!(repair.status.as_deref(), Some("failed"));
        assert_eq!(repair.output, "gate refused");
        assert!(!repair.output_clipped);
        assert_eq!(repair.playbook_id, "p");
        assert_eq!(repair.playbook_version, "1.2.0");
        assert_eq!(repair.scope, "project");
        assert!(repair.patchable);
        assert_eq!(repair.why_not, None);
    }

    #[test]
    fn repair_of_a_global_run_is_not_patchable() {
        let mut events = stopped_at_check("p", "gate refused");
        events.insert(1, global_origin());
        let repair = Run::new(events).repair().unwrap();
        assert_eq!(repair.scope, "global");
        assert!(!repair.patchable);
        assert_eq!(repair.why_not.as_deref(), Some(WHY_NOT_GLOBAL));
    }

    /// A run that read external data does not steer a playbook change,
    /// whatever its scope; the rerun and the resume stay.
    #[test]
    fn repair_of_an_external_data_run_is_not_patchable() {
        for global in [false, true] {
            let mut events = stopped_at_check("p", "gate refused");
            events[0] = EventPayload::RunStarted {
                playbook: "p".into(),
                version: "1.2.0".into(),
                definition: None,
                external_data: true,
            };
            if global {
                events.insert(1, global_origin());
            }
            let repair = Run::new(events).repair().unwrap();
            assert!(!repair.patchable);
            assert_eq!(repair.why_not.as_deref(), Some(WHY_NOT_EXTERNAL_DATA));
            assert_eq!(repair.node.as_deref(), Some("check"));
        }
    }

    #[test]
    fn repair_of_an_apb_prefixed_id_is_not_patchable() {
        let repair = Run::new(stopped_at_check("apb-review", "x"))
            .repair()
            .unwrap();
        assert!(!repair.patchable);
        let why = repair.why_not.unwrap();
        assert!(
            why.contains("apb defect") && why.contains("FEEDBACK-LOOP"),
            "{why}"
        );
    }

    #[test]
    fn repair_output_keeps_the_tail() {
        let long = format!("{}THE END", "x".repeat(REPAIR_OUTPUT_MAX_BYTES * 2));
        let repair = Run::new(stopped_at_check("p", &long)).repair().unwrap();
        assert!(repair.output_clipped);
        assert!(repair.output.ends_with("THE END"));
        assert!(repair.output.len() < long.len());
    }

    /// A secret value the clip would cut in two is redacted whole first:
    /// no tail of it survives in the output.
    #[test]
    fn repair_output_is_redacted_before_it_is_clipped() {
        let secret = "s3cr3t-value-0123456789-abcdefghij-KLMNOP";
        let tail = "y".repeat(REPAIR_OUTPUT_MAX_BYTES - 20);
        let run = Run::new(stopped_at_check("p", &format!("{secret}{tail}")));
        crate::run_config::write_run_config(
            &run.dir,
            &crate::run_config::RunConfig {
                params: [("token".to_string(), secret.to_string())].into(),
                ..Default::default()
            },
        )
        .unwrap();
        std::fs::write(
            run.dir.join("playbook.yaml"),
            "schema: 2\nid: p\nname: p\nversion: 1.2.0\nparams:\n  - { name: token, type: text, secret: true }\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n",
        )
        .unwrap();
        let repair = run.repair().unwrap();
        assert!(!repair.output.contains(&secret[20..]), "{}", repair.output);
        assert!(repair.output.ends_with(&tail));
    }

    /// A journal that does not read whole (a torn last line) leaves the
    /// scope unknown: nothing is patchable, the reason says why, and no
    /// scope is assumed.
    #[test]
    fn repair_of_a_run_whose_journal_does_not_read_whole_names_no_scope() {
        let run = Run::new(stopped_at_check("p", "gate refused"));
        let journal = run.dir.join("events.jsonl");
        let mut raw = std::fs::read_to_string(&journal).unwrap();
        raw.push_str("{\"seq\": 99, \"type\": \"node_sta");
        std::fs::write(&journal, raw).unwrap();
        let repair = run.repair().unwrap();
        assert_eq!(repair.scope, SCOPE_UNKNOWN);
        assert!(!repair.patchable);
        assert_eq!(repair.why_not.as_deref(), Some(WHY_NOT_UNREADABLE));
    }

    #[test]
    fn repair_fed_by_names_the_latest_inputs() {
        // `check` ran twice; only the deliveries before its latest start
        // fed its latest execution.
        let run = Run::new(vec![
            started("p", "1.0.0"),
            hop("a", "check"),
            node_started("check"),
            finished("check", "succeeded", ""),
            hop("b", "check"),
            hop("c", "check"),
            hop("b", "check"),
            node_started("check"),
            finished("check", "failed", "bad"),
            run_error(Some("check"), "bad"),
            run_finished("failed"),
        ]);
        assert_eq!(run.repair().unwrap().fed_by, ["b", "c"]);
    }

    #[test]
    fn repair_of_a_patched_run_names_the_migrated_version() {
        let mut events = stopped_at_check("p", "gate refused");
        events.insert(
            1,
            EventPayload::RunMigrated {
                from_version: "1.2.0".into(),
                to_version: "1.2.1".into(),
                continue_from: "check".into(),
            },
        );
        let repair = Run::new(events).repair().unwrap();
        assert_eq!(repair.playbook_version, "1.2.1");
    }

    #[test]
    fn repair_params_redact_a_secret_param() {
        let run = Run::new(stopped_at_check("p", "gate refused"));
        crate::run_config::write_run_config(
            &run.dir,
            &crate::run_config::RunConfig {
                params: [
                    ("token".to_string(), "plain-looking-value".to_string()),
                    ("topic".to_string(), "weekly".to_string()),
                ]
                .into(),
                ..Default::default()
            },
        )
        .unwrap();
        std::fs::write(
            run.dir.join("playbook.yaml"),
            "schema: 2\nid: p\nname: p\nversion: 1.2.0\nparams:\n  - { name: token, type: text, secret: true }\n  - { name: topic, type: text }\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n",
        )
        .unwrap();
        let params = run.repair().unwrap().params.unwrap();
        assert_eq!(params["token"], apb_core::run_params::REDACTED);
        assert_eq!(params["topic"], "weekly");
    }

    #[test]
    fn no_repair_for_a_succeeded_or_aborted_run() {
        let ok = Run::new(vec![
            started("p", "1.0.0"),
            node_started("start"),
            finished("start", "succeeded", ""),
            run_finished("succeeded"),
        ]);
        assert!(ok.repair().is_none());
        assert!(ok.view().failed_node().is_none());
        let aborted = Run::new(vec![
            started("p", "1.0.0"),
            node_started("check"),
            finished("check", "failed", "x"),
            json(serde_json::json!({"type": "run_aborted", "reason": "stop"})),
        ]);
        assert!(aborted.repair().is_none());
    }
}
