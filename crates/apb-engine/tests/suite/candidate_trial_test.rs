//! Forward patches and candidate trials (issue #192), end to end through the
//! engine: a forward patch made from a finished run becomes the candidate,
//! the next start runs it (the gate picks and pins it), and the trial's
//! outcome promotes or rejects it, journaled right before `run_finished`.

use apb_engine::gate::launch::{LaunchContext, LaunchKind};
use std::fs;
use std::path::Path;

use apb_core::registry::init_project;
use apb_core::scope::{Origin, PlaybookRef};
use apb_core::versioning::read_provenance;
use apb_engine::event::{EventPayload, read_all};
use apb_engine::forward_patch::{ForwardPatchRequest, create};
use apb_engine::scheduler::{RunOptions, run};
use apb_engine::state::RunStatus;

pub(crate) const ID: &str = "trial";

/// The newest move of `current` was this candidate promotion, recorded on
/// a complete history, and settling left no pointer lock behind (it moved
/// `current` under the lock it already held).
pub(crate) fn assert_promoted_by(root: &Path, basis: &str, run_id: Option<&str>) {
    use apb_core::versioning::current::{MovedBy, history};
    let dir = root.join(".apb/playbooks").join(ID);
    let h = history(&dir, 1).unwrap();
    assert!(!h.incomplete && !h.pending, "{h:?}");
    assert_eq!(
        h.entries[0].by,
        Some(MovedBy::CandidatePromotion {
            run_id: run_id.map(str::to_string),
            basis: basis.to_string(),
        }),
        "{h:?}"
    );
    assert!(!dir.join(".candidate.lock").exists());
}

/// `{policy}` goes under `supervisor.policy`; `{p1}` is the first node's
/// script.
fn playbook(policy: &str, p1: &str) -> String {
    format!(
        r#"
schema: 2
id: trial
name: Trial
version: 1.0.0
supervisor:
  policy:
{policy}
nodes:
  - {{ id: start, type: start }}
  - {{ id: p1, type: script, script: "scripts/{p1}", runner: sh }}
  - {{ id: done, type: finish, outcome: success }}
edges:
  - {{ from: start, to: p1 }}
  - {{ from: p1, to: done }}
"#
    )
}

fn seed(root: &Path, policy: &str) {
    init_project(root).unwrap();
    let dir = root.join(".apb/playbooks").join(ID).join("1.0.0");
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::write(dir.join("playbook.yaml"), playbook(policy, "ok.sh")).unwrap();
    fs::write(dir.join("scripts/ok.sh"), "echo ok\n").unwrap();
    fs::write(dir.join("scripts/also-ok.sh"), "echo also ok\n").unwrap();
    fs::write(dir.join("scripts/fail.sh"), "echo broken 1>&2\nexit 1\n").unwrap();
    fs::write(
        root.join(".apb/playbooks").join(ID).join("current"),
        "1.0.0",
    )
    .unwrap();
}

/// Approves the digest of the person-made version 1.0.0, as a save
/// through apb or `playbook_approve` would: the line a candidate inherits
/// its trust from.
pub(crate) fn approve_base(root: &Path) {
    let loaded = apb_core::registry::Registry::open(root)
        .unwrap()
        .load(ID, Some("1.0.0"))
        .unwrap();
    apb_core::trust::TrustStore::load()
        .approve(
            &loaded.trust_digest().unwrap(),
            ID,
            apb_core::trust::OriginKind::LocallyApproved,
        )
        .unwrap();
}

/// Starts a run the way every surface does: the gate (which may pick the
/// candidate), its permit applied, the version it chose. The base version
/// is trusted.
pub(crate) fn start(root: &Path) -> (String, RunStatus, Option<String>) {
    approve_base(root);
    start_as_is(root, true).0
}

/// [`start`] without approving anything; `ack` is the surface's
/// acknowledgement (the CLI and the dashboard pass `true`). Also returns
/// the permit's `candidate_skipped`.
fn start_as_is(root: &Path, ack: bool) -> ((String, RunStatus, Option<String>), Option<String>) {
    let wref = PlaybookRef {
        origin: Origin::Project { workspace_id: None },
        id: ID.into(),
        version: None,
    };
    let permit = apb_engine::gate::check_run(
        root,
        &wref,
        ack,
        false,
        &LaunchContext::dashboard(LaunchKind::Start),
    )
    .unwrap();
    let skipped = permit.candidate_skipped.clone();
    let chosen = permit.candidate.clone();
    let version = permit.run_version(None);
    let mut opts = RunOptions::default();
    permit.apply(&mut opts);
    let res = run(root, ID, version.as_deref(), opts).unwrap();
    ((res.run_id, res.outcome, chosen), skipped)
}

pub(crate) fn pointer(root: &Path, name: &str) -> Option<String> {
    fs::read_to_string(root.join(".apb/playbooks").join(ID).join(name))
        .ok()
        .map(|s| s.trim().to_string())
}

pub(crate) fn forward(root: &Path, run_id: &str, yaml: &str) -> String {
    create(
        root,
        run_id,
        &ForwardPatchRequest {
            yaml: yaml.to_string(),
            classification: "improvement".into(),
            rationale: Some("p1 is slow in every run".into()),
            evidence: vec!["seq 3: p1 took 38 min".into(), "node p1".into()],
        },
    )
    .unwrap()
    .version
}

pub(crate) fn events_of(root: &Path, run_id: &str) -> Vec<EventPayload> {
    read_all(&root.join(".apb/runs").join(run_id))
        .unwrap()
        .into_iter()
        .map(|e| e.payload)
        .collect()
}

#[test]
fn a_forward_patch_changes_an_executed_node_and_the_next_run_promotes_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root, "    promote_supervisor_patches: on_success");

    let (first, outcome, chosen) = start(root);
    assert_eq!(outcome, RunStatus::Succeeded);
    assert_eq!(chosen, None);

    // p1 already ran in `first`: a forward patch may change it anyway.
    let version = forward(
        root,
        &first,
        &playbook("    promote_supervisor_patches: on_success", "also-ok.sh"),
    );
    assert_eq!(version, "1.0.1");
    assert_eq!(pointer(root, "candidate").as_deref(), Some("1.0.1"));
    assert_eq!(pointer(root, "current").as_deref(), Some("1.0.0"));
    let prov = read_provenance(root, ID, &version).unwrap().unwrap();
    assert_eq!(prov.created_by, "supervisor");
    assert_eq!(prov.run_id.as_deref(), Some(first.as_str()));
    assert_eq!(prov.classification.as_deref(), Some("improvement"));
    assert_eq!(prov.scope.as_deref(), Some("next_runs"));
    assert_eq!(prov.base_version.as_deref(), Some("1.0.0"));
    assert_eq!(prov.evidence.len(), 2);
    assert!(prov.rationale.is_some());

    // The run the patch came from is untouched: no migration, same version.
    let first_events = events_of(root, &first);
    assert!(!first_events.iter().any(|e| matches!(
        e,
        EventPayload::PatchApplied { .. } | EventPayload::RunMigrated { .. }
    )));

    // The next start runs the candidate and its success promotes it.
    let (second, outcome, chosen) = start(root);
    assert_eq!(outcome, RunStatus::Succeeded);
    assert_eq!(chosen.as_deref(), Some("1.0.1"));
    let events = events_of(root, &second);
    assert!(matches!(
        &events[0],
        EventPayload::RunStarted { version, .. } if version == "1.0.1"
    ));
    let n = events.len();
    assert!(
        matches!(&events[n - 2], EventPayload::CandidatePromoted { version, run_id, successes: 1, basis } if version == "1.0.1" && *run_id == second && basis.as_deref() == Some("successes")),
        "{:?}",
        &events[n - 2..]
    );
    assert!(matches!(events[n - 1], EventPayload::RunFinished { .. }));
    assert_eq!(pointer(root, "current").as_deref(), Some("1.0.1"));
    assert_eq!(pointer(root, "candidate"), None);
    let trial = read_provenance(root, ID, "1.0.1")
        .unwrap()
        .unwrap()
        .trial
        .unwrap();
    assert_eq!(trial.outcome.as_deref(), Some("promoted"));
    assert_eq!(trial.run_id.as_deref(), Some(second.as_str()));
    assert_promoted_by(root, "successes:1", Some(&second));

    let summary = apb_engine::candidate::trial_of(
        &root.join(".apb/runs").join(&second),
        &read_all(&root.join(".apb/runs").join(&second)).unwrap(),
    )
    .unwrap();
    assert_eq!(summary.verdict, "promoted");
    assert!(
        apb_engine::candidate::trial_of(
            &root.join(".apb/runs").join(&first),
            &read_all(&root.join(".apb/runs").join(&first)).unwrap()
        )
        .is_none()
    );
    // `apb runs` and the dashboard list read the same verdict.
    let listed = apb_engine::list_runs(root).unwrap();
    let trial_of = |id: &str| {
        listed
            .iter()
            .find(|r| r.run_id == id)
            .unwrap()
            .candidate_trial
            .clone()
    };
    assert_eq!(trial_of(&second).unwrap().verdict, "promoted");
    assert!(trial_of(&first).is_none());
}

#[test]
fn a_failed_trial_rejects_the_candidate_and_the_next_run_uses_current() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root, "    promote_supervisor_patches: on_success");
    let (first, _, _) = start(root);
    forward(
        root,
        &first,
        &playbook("    promote_supervisor_patches: on_success", "fail.sh"),
    );

    let (second, outcome, chosen) = start(root);
    assert_eq!(chosen.as_deref(), Some("1.0.1"));
    assert_eq!(outcome, RunStatus::Failed);
    let events = events_of(root, &second);
    // The run guard the held failure named follows the run's end.
    let n = events
        .iter()
        .rposition(|e| matches!(e, EventPayload::RunFinished { .. }))
        .unwrap()
        + 1;
    assert!(
        matches!(&events[n - 2], EventPayload::CandidateRejected { version, run_id, .. } if version == "1.0.1" && *run_id == second),
        "{:?}",
        &events[n - 2..]
    );
    assert_eq!(pointer(root, "candidate"), None);
    assert_eq!(pointer(root, "current").as_deref(), Some("1.0.0"));
    let trial = read_provenance(root, ID, "1.0.1")
        .unwrap()
        .unwrap()
        .trial
        .unwrap();
    assert_eq!(trial.outcome.as_deref(), Some("rejected"));

    let (_, outcome, chosen) = start(root);
    assert_eq!(chosen, None);
    assert_eq!(outcome, RunStatus::Succeeded);
}

#[test]
fn after_n_successes_promotes_on_the_nth_trial() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let policy = "    promote_supervisor_patches: { after_n_successes: 2 }";
    seed(root, policy);
    let (first, _, _) = start(root);
    forward(root, &first, &playbook(policy, "also-ok.sh"));

    let (second, _, chosen) = start(root);
    assert_eq!(chosen.as_deref(), Some("1.0.1"));
    assert!(
        !events_of(root, &second)
            .iter()
            .any(|e| matches!(e, EventPayload::CandidatePromoted { .. }))
    );
    let summary = apb_engine::candidate::trial_of(
        &root.join(".apb/runs").join(&second),
        &read_all(&root.join(".apb/runs").join(&second)).unwrap(),
    )
    .unwrap();
    assert_eq!(summary.verdict, "passed");
    assert_eq!(pointer(root, "current").as_deref(), Some("1.0.0"));

    let (third, _, chosen) = start(root);
    assert_eq!(chosen.as_deref(), Some("1.0.1"));
    assert!(
        events_of(root, &third)
            .iter()
            .any(|e| matches!(e, EventPayload::CandidatePromoted { successes: 2, basis, .. } if basis.as_deref() == Some("successes")))
    );
    assert_eq!(pointer(root, "current").as_deref(), Some("1.0.1"));
    assert_promoted_by(root, "successes:2", Some(&third));
}

#[test]
fn trial_candidates_off_keeps_starts_on_current() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let policy = "    trial_candidates: \"off\"";
    seed(root, policy);
    let (first, _, _) = start(root);
    forward(root, &first, &playbook(policy, "also-ok.sh"));
    assert_eq!(pointer(root, "candidate").as_deref(), Some("1.0.1"));

    let (second, _, chosen) = start(root);
    assert_eq!(chosen, None);
    assert!(
        apb_engine::candidate::trial_of(
            &root.join(".apb/runs").join(&second),
            &read_all(&root.join(".apb/runs").join(&second)).unwrap(),
        )
        .is_none()
    );
    assert_eq!(pointer(root, "candidate").as_deref(), Some("1.0.1"));
}

#[test]
fn a_newer_forward_patch_replaces_the_candidate_and_keeps_the_lineage() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let policy = "    promote_supervisor_patches: manual";
    seed(root, policy);
    let (first, _, _) = start(root);
    forward(root, &first, &playbook(policy, "also-ok.sh"));
    // A manual policy: the trial passes, the candidate stays.
    let (second, _, chosen) = start(root);
    assert_eq!(chosen.as_deref(), Some("1.0.1"));
    assert_eq!(pointer(root, "candidate").as_deref(), Some("1.0.1"));
    // A forward patch from the trial run builds on the candidate.
    let newer = forward(root, &second, &playbook(policy, "ok.sh"));
    assert_eq!(newer, "1.0.2");
    assert_eq!(pointer(root, "candidate").as_deref(), Some("1.0.2"));
    let prov = read_provenance(root, ID, "1.0.2").unwrap().unwrap();
    assert_eq!(prov.base_version.as_deref(), Some("1.0.1"));
    let old = read_provenance(root, ID, "1.0.1")
        .unwrap()
        .unwrap()
        .trial
        .unwrap();
    assert_eq!(old.outcome.as_deref(), Some("superseded"));
    assert_eq!(old.successes, 1);
}

#[test]
fn a_goal_criterion_that_does_not_hold_rejects_the_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let policy = "    promote_supervisor_patches: on_success";
    let with_goal = |script: &str| {
        playbook(policy, script).replace(
            "version: 1.0.0\n",
            "version: 1.0.0\ngoal:\n  statement: \"say hello\"\n  criteria:\n    - description: \"hello is said\"\n      check: { type: marker, marker: \"hello\" }\n",
        )
    };
    seed(root, policy);
    let v1 = root.join(".apb/playbooks").join(ID).join("1.0.0");
    fs::write(v1.join("scripts/hello.sh"), "echo hello\n").unwrap();
    fs::write(v1.join("playbook.yaml"), with_goal("hello.sh")).unwrap();
    let (first, outcome, _) = start(root);
    assert_eq!(outcome, RunStatus::Succeeded);
    forward(root, &first, &with_goal("ok.sh"));

    // The criterion is not enforced, so the run succeeds, but the
    // candidate does not hold the goal.
    let (second, outcome, chosen) = start(root);
    assert_eq!(chosen.as_deref(), Some("1.0.1"));
    assert_eq!(outcome, RunStatus::Succeeded);
    assert!(events_of(root, &second).iter().any(|e| matches!(
        e,
        EventPayload::CandidateRejected { reason, .. } if reason.contains("hello is said")
    )));
    assert_eq!(pointer(root, "candidate"), None);
    assert_eq!(pointer(root, "current").as_deref(), Some("1.0.0"));
}

pub(crate) fn forward_err(root: &Path, run_id: &str, yaml: &str) -> String {
    create(
        root,
        run_id,
        &ForwardPatchRequest {
            yaml: yaml.to_string(),
            classification: "improvement".into(),
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string()
}

#[test]
fn a_candidate_of_an_untrusted_base_is_skipped_on_every_surface() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // A policy no other test uses, so its digest is approved nowhere.
    let policy = "    promote_supervisor_patches: on_success\n    trial_candidates: next_run";
    seed(root, policy);
    let ((first, _, _), skipped) = start_as_is(root, true);
    assert_eq!(skipped, None, "no candidate yet");
    forward(root, &first, &playbook(policy, "also-ok.sh"));

    // The CLI's and the dashboard's implicit acknowledgement does not stand
    // in for a candidate nobody approved: the start runs `current`.
    let ((second, outcome, chosen), skipped) = start_as_is(root, true);
    assert_eq!(chosen, None);
    assert_eq!(skipped.as_deref(), Some("untrusted"));
    assert_eq!(outcome, RunStatus::Succeeded);
    let run_dir = root.join(".apb/runs").join(&second);
    assert!(matches!(
        &events_of(root, &second)[0],
        EventPayload::RunStarted { version, .. } if version == "1.0.0"
    ));
    assert_eq!(
        apb_engine::candidate::skipped_of(&run_dir).as_deref(),
        Some("untrusted")
    );
    assert!(apb_engine::candidate::trial_of(&run_dir, &read_all(&run_dir).unwrap()).is_none());
    // An MCP start without acknowledgement is refused on `current` (itself
    // untrusted), and the refusal says the candidate was skipped too.
    let wref = PlaybookRef {
        origin: Origin::Project { workspace_id: None },
        id: ID.into(),
        version: None,
    };
    let refusal = apb_engine::gate::check_run(
        root,
        &wref,
        false,
        false,
        &LaunchContext::dashboard(LaunchKind::Start),
    )
    .unwrap_err();
    assert_eq!(refusal["policy"], "untrusted_requires_acknowledge");
    assert_eq!(refusal["candidate_skipped"], "untrusted");
    assert!(refusal.get("candidate_trial").is_none());
    // The candidate stays on trial for when the base is approved.
    assert_eq!(pointer(root, "candidate").as_deref(), Some("1.0.1"));

    // Once the base is approved, the candidate inherits its trust: even an
    // MCP start without acknowledgement runs it.
    approve_base(root);
    let permit = apb_engine::gate::check_run(
        root,
        &wref,
        false,
        false,
        &LaunchContext::dashboard(LaunchKind::Start),
    )
    .unwrap();
    assert_eq!(permit.candidate.as_deref(), Some("1.0.1"));
    assert_eq!(permit.candidate_skipped, None);
}

#[test]
fn a_forward_patch_from_a_run_of_an_older_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let policy = "    promote_supervisor_patches: manual";
    seed(root, policy);
    let (first, _, _) = start(root);
    // A person saves a new version, now `current`; `first` ran 1.0.0.
    apb_core::versioning::save_definition(root, ID, &playbook(policy, "also-ok.sh"), None, true)
        .unwrap();
    assert_eq!(pointer(root, "current").as_deref(), Some("1.1.0"));
    let err = forward_err(root, &first, &playbook(policy, "fail.sh"));
    assert!(err.contains("stale_base"), "{err}");
    assert_eq!(pointer(root, "candidate"), None);
}

#[test]
fn the_gate_finishes_a_promotion_a_crash_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let policy = "    promote_supervisor_patches: on_success";
    seed(root, policy);
    let (first, _, _) = start(root);
    forward(root, &first, &playbook(policy, "also-ok.sh"));
    // A promotion stopped right after `current` moved: the pointer still
    // names the candidate, its trial is not recorded, the history lacks
    // the line, the intent waits.
    let pb = root.join(".apb/playbooks").join(ID);
    fs::write(pb.join("current"), "1.0.1").unwrap();
    let by = r#"{"kind":"candidate_promotion","run_id":"r0","basis":"successes:1"}"#;
    fs::write(
        pb.join("current.intent.json"),
        format!(
            r#"{{"change_id":"c1","from":"1.0.0","to":"1.0.1","by":{by},"supersede":null,"finish_candidate":{{"version":"1.0.1","trial":{{"run_id":"r0"}}}},"history_line":{{"change_id":"c1","at_ms":1,"from":"1.0.0","to":"1.0.1","by":{by}}}}}"#
        ),
    )
    .unwrap();

    let (_, outcome, chosen) = start(root);
    assert_eq!(outcome, RunStatus::Succeeded);
    assert_eq!(chosen, None);
    assert!(!pb.join("current.intent.json").exists());
    assert_eq!(pointer(root, "candidate"), None);
    let trial = read_provenance(root, ID, "1.0.1")
        .unwrap()
        .unwrap()
        .trial
        .unwrap();
    assert_eq!(trial.outcome.as_deref(), Some("promoted"));
    assert_promoted_by(root, "successes:1", Some("r0"));
}

#[test]
fn a_person_moving_current_ends_the_candidate_trial() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let policy = "    promote_supervisor_patches: manual";
    seed(root, policy);
    let (first, _, _) = start(root);
    forward(root, &first, &playbook(policy, "fail.sh"));
    assert_eq!(pointer(root, "candidate").as_deref(), Some("1.0.1"));

    // A person's new version supersedes the candidate made from 1.0.0.
    apb_core::versioning::save_definition(root, ID, &playbook(policy, "also-ok.sh"), None, true)
        .unwrap();
    assert_eq!(pointer(root, "candidate"), None);
    let trial = read_provenance(root, ID, "1.0.1")
        .unwrap()
        .unwrap()
        .trial
        .unwrap();
    assert_eq!(trial.outcome.as_deref(), Some("superseded"));

    // A stale pointer left behind (an older apb, a hand edit) is dropped at
    // the next start instead of running over the person's version.
    fs::write(
        root.join(".apb/playbooks").join(ID).join("candidate"),
        "1.0.1",
    )
    .unwrap();
    let ((_, outcome, chosen), _) = start_as_is(root, true);
    assert_eq!(chosen, None);
    assert_eq!(outcome, RunStatus::Succeeded);
    assert_eq!(pointer(root, "candidate"), None);
}

#[test]
fn a_forward_patch_may_not_change_decision_opt_ins_or_the_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let policy = "    promote_supervisor_patches: manual";
    seed(root, policy);
    let (first, _, _) = start(root);
    let base = playbook(policy, "ok.sh");
    let with_defaults = base.replace(
        "supervisor:\n",
        "defaults:\n  host_decisions: \"off\"\nsupervisor:\n",
    );
    let err = forward_err(root, &first, &with_defaults);
    assert!(
        err.contains("trust_fields_changed") && err.contains("host_decisions"),
        "{err}"
    );
    let with_worktree = base.replace("supervisor:\n", "worktree: \"feat/x\"\nsupervisor:\n");
    let err = forward_err(root, &first, &with_worktree);
    assert!(
        err.contains("trust_fields_changed") && err.contains("worktree"),
        "{err}"
    );
    assert_eq!(pointer(root, "candidate"), None);
}

/// The launch policy's fixed choice: a retry with the refusal's version and
/// choice makes no draw, so the candidate it named runs on every retry, with
/// the trust it inherits from `current`; another version with the old nonce
/// is refused, and so is a retry after the pointer moved, with a fresh
/// nonce.
#[test]
fn a_launch_retry_with_a_fixed_choice_reaches_the_same_candidate_every_time() {
    use apb_engine::gate::launch::{Initiator, LaunchConfirmation, LaunchContext, LaunchKind};
    let _lock = crate::common::env_lock();
    let cfg = tempfile::tempdir().unwrap();
    let _var = crate::common::EnvVar::set("APB_CONFIG_DIR", cfg.path());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let policy = "    trial_candidates: { share: 0.5 }";
    seed(root, policy);
    let (first, _, _) = start(root);
    let version = forward(root, &first, &playbook(policy, "also-ok.sh"));
    // From now on an agent's launch asks the person.
    fs::write(cfg.path().join("policy.yaml"), "launch:\n  agent: ask\n").unwrap();
    let wref = PlaybookRef {
        origin: Origin::Project { workspace_id: None },
        id: ID.into(),
        version: None,
    };
    let agent = || LaunchContext::new(Initiator::AgentMcp { client: None }, LaunchKind::Start);
    let check = |ctx: &LaunchContext| apb_engine::gate::check_run(root, &wref, false, false, ctx);
    let refusal = (0..200)
        .map(|_| check(&agent()).unwrap_err())
        .find(|r| r["launch_choice"] == "candidate")
        .expect("a draw names the candidate within 200 tries");
    assert_eq!(refusal["launch_version"], version.as_str());
    let retry = |v: &str| {
        agent()
            .fixed(Some(v.into()), Some("candidate"))
            .confirmed(Some(LaunchConfirmation::HostRelayed {
                nonce: refusal["launch_nonce"].as_str().unwrap().into(),
            }))
    };
    for _ in 0..100 {
        let permit = check(&retry(&version)).unwrap();
        assert_eq!(permit.candidate.as_deref(), Some(version.as_str()));
    }
    let forged = check(&retry("1.0.0")).unwrap_err();
    assert_eq!(forged["policy"], "launch_requires_confirmation", "{forged}");
    // The pointer moves: the retry gets a fresh refusal.
    fs::remove_file(root.join(".apb/playbooks").join(ID).join("candidate")).unwrap();
    let moved = check(&retry(&version)).unwrap_err();
    assert_eq!(moved["launch_choice_changed"], true, "{moved}");
    assert_ne!(moved["launch_nonce"], refusal["launch_nonce"]);
}

/// A forward patch is an agent channel: from a run of a `deny` playbook it
/// may not drop or loosen `agent_launch` (`launch_policy_changed`, before
/// the floor's own `launch_policy_loosened` would), and no candidate is
/// written.
#[test]
fn a_forward_patch_may_not_loosen_the_launch_policy() {
    let _lock = crate::common::env_lock();
    let cfg = tempfile::tempdir().unwrap();
    let _var = crate::common::EnvVar::set("APB_CONFIG_DIR", cfg.path());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let policy = "    promote_supervisor_patches: manual";
    seed(root, policy);
    let deny = |p1: &str| {
        playbook(policy, p1).replace("version: 1.0.0\n", "version: 1.0.0\nagent_launch: deny\n")
    };
    fs::write(
        root.join(".apb/playbooks")
            .join(ID)
            .join("1.0.0/playbook.yaml"),
        deny("ok.sh"),
    )
    .unwrap();
    let (first, outcome, _) = start(root);
    assert_eq!(outcome, RunStatus::Succeeded);
    for loose in [
        playbook(policy, "also-ok.sh"),
        deny("also-ok.sh").replace("agent_launch: deny", "agent_launch: ask"),
    ] {
        let err = forward_err(root, &first, &loose);
        assert!(err.contains("launch_policy_changed"), "{err}");
    }
    assert_eq!(pointer(root, "candidate"), None);
    // The same patch keeping `deny` is made.
    assert_eq!(forward(root, &first, &deny("also-ok.sh")), "1.0.1");
}
