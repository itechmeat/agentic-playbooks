//! The features of a definition an older executor would silently drop.
//!
//! An apb that does not know `approves`, `requires_approval` or
//! `person_only` drops them on load and would decide and run the gate as a
//! plain one; one that does not know `evidence` would run the node without
//! its reading session and leave its claims unchecked; one that does not
//! know `run.previous_success` drops the block and would render the
//! namespace empty and re-read the whole window; one that does not know
//! the untrusted markers drops them and would run the node without the
//! prompt section; one that does not know `deadline` would continue the
//! run without its limit; one that does not know a gate's `fields`,
//! `show` or `max_scope` would decide the gate as a plain one; one that
//! does not know `list.pilot` or `stop_when` would run every item of a
//! list without its pilot gate or its early stop; one that drops
//! `list.skip` would work again every item that passed before, repeating
//! its outside actions; one that does not know
//! the wait park would count a parked timer wait as paused time and wait
//! the whole timer again. A run whose definition uses any of them carries
//! a `run_guard` naming them after every checkpoint, so such an apb refuses to continue
//! it. One name is a run feature, not a definition feature: an apb that
//! does not know connector doubles would drive a doubled eval run as an
//! ordinary one, so a doubled run carries `eval_doubles` (never named by
//! [`guarded_features`]). A later release adds names here instead of a new
//! guard.

use serde::{Deserialize, Serialize};

use crate::schema::Playbook;

/// One feature a `run_guard` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardedFeature {
    /// A gate's request is bound to result snapshots (`approves`).
    ApprovalBinding,
    /// A gate only a person's channel decides (`person_only`).
    PersonOnly,
    /// A node needs a gate's approval before it starts
    /// (`requires_approval`).
    RequiredApproval,
    /// A node reads through an evidence session and its claims are checked
    /// (`evidence`).
    Evidence,
    /// An attempt's writes are scoped (`writes`, `max_changed_files`); an
    /// older apb drops the keys and runs the node unchecked.
    WriteScope,
    /// The definition reads `run.previous_success.*`; an older apb drops
    /// the block and would render the namespace empty and re-read the
    /// whole window.
    PreviousSuccess,
    /// A node renders untrusted text (`untrusted` markers); an older apb
    /// drops the markers and would run the node without the prompt
    /// section.
    UntrustedInput,
    /// The run has a wall-clock limit (`deadline`, a run argument or a
    /// resume's grant); an older apb would continue the run without it.
    Deadline,
    /// At most one active and one waiting run per rendered key
    /// (`concurrency:`); an older apb drops the block and would start
    /// overlapping runs.
    Concurrency,
    /// A gate takes typed field values and shows rendered outputs
    /// (`human_review.fields`, `show`); an older apb drops them and would
    /// output the bare decision.
    ReviewFields,
    /// A gate withholds options above a scope limit (`max_scope`); an older
    /// apb drops it and would offer every option.
    ReviewMaxScope,
    /// A list node runs a pilot slice and stops at a gate, or ends early
    /// (`list.pilot`, `list.stop_when`).
    ListPilot,
    /// A timer wait the run waits out paused (the wait park); an older apb
    /// counts it as paused time and would wait the whole timer again.
    WaitPark,
    /// An eval run whose connector calls are answered by the case's
    /// doubles; an older apb drops the doubles and would drive it as an
    /// ordinary run. A run feature: [`guarded_features`] never names it.
    EvalDoubles,
    /// A list node skips items that passed in earlier runs (`list.skip`);
    /// apb 0.25.0, which predates list mode, drops the whole list block and
    /// runs the step once, skipping nothing and repeating its outside
    /// actions.
    ListSkip,
    /// A node failed and its routing held an unconditional edge (the failure
    /// gate rule); an apb before 1.1 would carry the failure along that edge
    /// on a resume. A run feature: [`guarded_features`] never names it; the
    /// event log writes it after such a node's failed finish.
    FailureHeld,
}

impl GuardedFeature {
    /// Every feature this binary knows, in declaration order.
    pub const ALL: [GuardedFeature; 16] = [
        GuardedFeature::ApprovalBinding,
        GuardedFeature::PersonOnly,
        GuardedFeature::RequiredApproval,
        GuardedFeature::Evidence,
        GuardedFeature::WriteScope,
        GuardedFeature::PreviousSuccess,
        GuardedFeature::UntrustedInput,
        GuardedFeature::Deadline,
        GuardedFeature::Concurrency,
        GuardedFeature::ReviewFields,
        GuardedFeature::ReviewMaxScope,
        GuardedFeature::ListPilot,
        GuardedFeature::WaitPark,
        GuardedFeature::EvalDoubles,
        GuardedFeature::ListSkip,
        GuardedFeature::FailureHeld,
    ];

    /// The name a `run_guard` carries.
    pub fn as_str(self) -> &'static str {
        match self {
            GuardedFeature::ApprovalBinding => "approval_binding",
            GuardedFeature::PersonOnly => "person_only",
            GuardedFeature::RequiredApproval => "required_approval",
            GuardedFeature::Evidence => "evidence",
            GuardedFeature::WriteScope => "write_scope",
            GuardedFeature::PreviousSuccess => "previous_success",
            GuardedFeature::UntrustedInput => "untrusted_input",
            GuardedFeature::Deadline => "deadline",
            GuardedFeature::Concurrency => "concurrency",
            GuardedFeature::ReviewFields => "review_fields",
            GuardedFeature::ReviewMaxScope => "review_max_scope",
            GuardedFeature::ListPilot => "list_pilot",
            GuardedFeature::WaitPark => "wait_park",
            GuardedFeature::EvalDoubles => "eval_doubles",
            GuardedFeature::ListSkip => "list_skip",
            GuardedFeature::FailureHeld => "failure_held",
        }
    }

    /// The feature a `run_guard` name stands for; `None` for a name a newer
    /// apb wrote, which refuses this binary.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == name)
    }
}

/// The guarded features `playbook` uses, sorted and without repeats; empty
/// when a run of it needs no guard.
pub fn guarded_features(playbook: &Playbook) -> Vec<GuardedFeature> {
    let mut used = std::collections::BTreeSet::new();
    for node in &playbook.nodes {
        if node.approves.is_some() {
            used.insert(GuardedFeature::ApprovalBinding);
        }
        if node.person_only {
            used.insert(GuardedFeature::PersonOnly);
        }
        if node.requires_approval.is_some() {
            used.insert(GuardedFeature::RequiredApproval);
        }
        if node.evidence.is_some() {
            used.insert(GuardedFeature::Evidence);
        }
        if node.writes.is_some() || node.max_changed_files.is_some() {
            used.insert(GuardedFeature::WriteScope);
        }
        if let crate::schema::NodeKind::HumanReview {
            fields,
            show,
            max_scope,
            ..
        } = &node.kind
        {
            if !fields.is_empty() || !show.is_empty() {
                used.insert(GuardedFeature::ReviewFields);
            }
            if max_scope.is_some() {
                used.insert(GuardedFeature::ReviewMaxScope);
            }
        }
        if node
            .list()
            .is_some_and(|l| l.pilot.is_some() || l.stop_when.is_some())
        {
            used.insert(GuardedFeature::ListPilot);
        }
        if node.list().is_some_and(|l| l.skip.is_some()) {
            used.insert(GuardedFeature::ListSkip);
        }
        if let crate::schema::NodeKind::Wait {
            wait_for: crate::schema::WaitFor::Timer { .. } | crate::schema::WaitFor::Inbox(_),
            ..
        } = &node.kind
        {
            used.insert(GuardedFeature::WaitPark);
        }
    }
    // The namespace and the untrusted markers are per-playbook checks: a
    // feature is in force when the definition reads or marks anything,
    // whatever node carries it.
    if crate::previous_success::reads(playbook) {
        used.insert(GuardedFeature::PreviousSuccess);
    }
    if !crate::untrusted::analyze(playbook).followers.is_empty() {
        used.insert(GuardedFeature::UntrustedInput);
    }
    if playbook.deadline.is_some() {
        used.insert(GuardedFeature::Deadline);
    }
    if playbook.concurrency.is_some() {
        used.insert(GuardedFeature::Concurrency);
    }
    used.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playbook(nodes: &str) -> Playbook {
        Playbook::from_yaml(&format!(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - {{ id: start, type: start }}\n{nodes}  - {{ id: done, type: finish, outcome: success }}\nedges:\n  - {{ from: start, to: done }}\n"
        ))
        .unwrap()
    }

    /// Each declaration names its own feature, a definition using several
    /// names each once in declaration order, and a definition using none
    /// needs no guard.
    /// `deadline:` names `deadline`, and this binary knows sixteen features.
    #[test]
    fn a_deadline_is_a_guarded_feature() {
        let pb = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndeadline: 45m\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n",
        )
        .unwrap();
        assert_eq!(guarded_features(&pb), vec![GuardedFeature::Deadline]);
        assert_eq!(GuardedFeature::ALL.len(), 16);
        assert_eq!(
            GuardedFeature::parse("deadline"),
            Some(GuardedFeature::Deadline)
        );
    }

    /// A list node with `pilot` or with `stop_when` alone names
    /// `list_pilot`, and the name round-trips.
    #[test]
    fn a_list_pilot_is_guarded() {
        let pilot = playbook(
            "  - { id: l, type: script, script: s.sh, runner: sh, list: { items: { inline: [a, b] }, pilot: { items: 1 } } }\n",
        );
        assert_eq!(guarded_features(&pilot), vec![GuardedFeature::ListPilot]);
        let stop = playbook(
            "  - { id: l, type: script, script: s.sh, runner: sh, list: { items: { inline: [a, b] }, stop_when: { needs_look_at_least: 2 } } }\n",
        );
        assert_eq!(guarded_features(&stop), vec![GuardedFeature::ListPilot]);
        assert_eq!(
            GuardedFeature::parse("list_pilot"),
            Some(GuardedFeature::ListPilot)
        );
    }

    /// Every gate whose request journals a `review_detail`
    /// (`NodeKind::needs_review_detail`) makes the run carry the guard, so an
    /// older apb never resumes a run waiting at it; a gate without a form
    /// feature needs neither.
    #[test]
    fn a_gate_that_journals_a_detail_is_guarded() {
        let gates = [
            ("{ id: g, type: human_review }", false),
            (
                "{ id: g, type: human_review, options: [approve, reject] }",
                false,
            ),
            (
                "{ id: g, type: human_review, max_scope: { files: 3 } }",
                true,
            ),
            (
                "{ id: g, type: human_review, fields: [{ name: n, type: text }] }",
                true,
            ),
            (
                "{ id: g, type: human_review, show: [{ label: L, text: t }] }",
                true,
            ),
        ];
        for (gate, needs) in gates {
            let pb = playbook(&format!("  - {gate}\n"));
            let node = pb.node("g").unwrap();
            assert_eq!(node.kind.needs_review_detail(), needs, "{gate}");
            let guarded = guarded_features(&pb);
            let names_form = guarded.contains(&GuardedFeature::ReviewFields)
                || guarded.contains(&GuardedFeature::ReviewMaxScope);
            assert_eq!(names_form, needs, "{gate}: {guarded:?}");
        }
    }

    #[test]
    fn each_declaration_names_its_feature_once_in_order() {
        use GuardedFeature::*;
        let work = "  - { id: w, type: script, script: s, runner: sh }\n";
        let cases: [(String, Vec<GuardedFeature>); 9] = [
            (
                format!("{work}  - {{ id: g, type: human_review }}\n"),
                vec![],
            ),
            (
                format!(
                    "{work}  - {{ id: g, type: human_review, approves: {{ results: [w] }} }}\n"
                ),
                vec![ApprovalBinding],
            ),
            (
                "  - { id: g, type: human_review, person_only: true }\n".into(),
                vec![PersonOnly],
            ),
            (
                format!(
                    "{work}  - {{ id: g, type: human_review }}\n  - {{ id: x, type: script, script: s, runner: sh, requires_approval: {{ gate: g }} }}\n"
                ),
                vec![RequiredApproval],
            ),
            (
                format!(
                    "{work}  - {{ id: x, type: script, script: s, runner: sh, requires_approval: {{ gate: g2 }} }}\n  - {{ id: g, type: human_review, person_only: true, approves: {{ results: [w] }} }}\n  - {{ id: g2, type: human_review, person_only: true, approves: {{ results: [w] }} }}\n"
                ),
                vec![ApprovalBinding, PersonOnly, RequiredApproval],
            ),
            (
                format!(
                    "{work}  - {{ id: e, type: agent_task, prompt: p, evidence: {{ from: [w] }} }}\n"
                ),
                vec![Evidence],
            ),
            (
                format!(
                    "{work}  - {{ id: w2, type: script, script: s, runner: sh, writes: [\"src/**\"] }}\n"
                ),
                vec![WriteScope],
            ),
            (
                format!(
                    "{work}  - {{ id: p, type: agent_task, prompt: \"{{{{run.previous_success.id}}}}\" }}\n"
                ),
                vec![PreviousSuccess],
            ),
            (
                format!(
                    "{work}  - {{ id: u, type: agent_task, prompt: q, connectors: [{{ name: gh, untrusted: true }}] }}\n"
                ),
                vec![UntrustedInput],
            ),
        ];
        for (nodes, want) in cases {
            assert_eq!(guarded_features(&playbook(&nodes)), want, "{nodes}");
        }
    }

    /// A playbook with a follower that renders untrusted text lists
    /// `untrusted_input`; markers that reach no follower list none; a
    /// name round-trips.
    #[test]
    fn a_read_of_the_namespace_is_a_guarded_feature_in_order() {
        use GuardedFeature::*;
        let reader = "  - { id: p, type: agent_task, prompt: \"{{run.previous_success.id}}\" }\n";
        assert_eq!(guarded_features(&playbook(reader)), vec![PreviousSuccess]);
        let plain = "  - { id: q, type: agent_task, prompt: p }\n";
        assert_eq!(
            guarded_features(&playbook(plain)),
            Vec::<GuardedFeature>::new()
        );
        let both = "  - { id: w, type: script, script: s, runner: sh, writes: [\"src/**\"] }\n  - { id: p, type: agent_task, prompt: \"{{run.previous_success.id}}\" }\n";
        assert_eq!(
            guarded_features(&playbook(both)),
            vec![WriteScope, PreviousSuccess]
        );
    }

    #[test]
    fn a_name_parses_back_to_its_feature_and_a_newer_name_to_none() {
        for f in GuardedFeature::ALL {
            assert_eq!(GuardedFeature::parse(f.as_str()), Some(f));
        }
        assert_eq!(GuardedFeature::parse("evidence_v2"), None);
    }

    /// A `concurrency:` block is a guarded feature; a playbook without
    /// one is not.
    #[test]
    fn a_concurrency_block_is_guarded() {
        let keyed = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nconcurrency: { on_busy: refuse }\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n",
        )
        .unwrap();
        assert_eq!(guarded_features(&keyed), vec![GuardedFeature::Concurrency]);
        let plain = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n",
        )
        .unwrap();
        assert!(guarded_features(&plain).is_empty());
    }

    /// `ALL` knows sixteen features, `list_pilot` twelfth, `wait_park`
    /// thirteenth, `eval_doubles` fourteenth, `list_skip` fifteenth and
    /// `failure_held` the last one; a guard lists its names in this
    /// declaration order.
    #[test]
    fn all_has_sixteen_entries_in_order() {
        assert_eq!(GuardedFeature::ALL.len(), 16);
        assert_eq!(GuardedFeature::ALL[11], GuardedFeature::ListPilot);
        assert_eq!(GuardedFeature::ALL[12], GuardedFeature::WaitPark);
        assert_eq!(GuardedFeature::ALL[13], GuardedFeature::EvalDoubles);
        assert_eq!(GuardedFeature::ALL[14], GuardedFeature::ListSkip);
        assert_eq!(GuardedFeature::ALL[15], GuardedFeature::FailureHeld);
        assert_eq!(GuardedFeature::EvalDoubles.as_str(), "eval_doubles");
        assert_eq!(
            GuardedFeature::parse("eval_doubles"),
            Some(GuardedFeature::EvalDoubles)
        );
        let mut sorted = GuardedFeature::ALL;
        sorted.sort();
        assert_eq!(sorted, GuardedFeature::ALL, "ALL is the declaration order");
    }

    /// A list node with `skip` names `list_skip`, a list without it does
    /// not, and `list_skip` is the last definition feature.
    #[test]
    fn list_skip_is_a_guarded_feature() {
        let skip = playbook(
            "  - { id: l, type: script, script: s.sh, runner: sh, list: { items: { inline: [a, b] }, skip: { passed_in: previous_success } } }\n",
        );
        assert_eq!(guarded_features(&skip), vec![GuardedFeature::ListSkip]);
        let plain = playbook(
            "  - { id: l, type: script, script: s.sh, runner: sh, list: { items: { inline: [a, b] } } }\n",
        );
        assert!(guarded_features(&plain).is_empty());
        assert_eq!(GuardedFeature::ListSkip.as_str(), "list_skip");
        assert_eq!(
            GuardedFeature::parse("list_skip"),
            Some(GuardedFeature::ListSkip)
        );
        assert_eq!(GuardedFeature::ALL[14], GuardedFeature::ListSkip);
    }

    #[test]
    fn failure_held_parses_and_prints() {
        assert_eq!(GuardedFeature::FailureHeld.as_str(), "failure_held");
        assert_eq!(
            GuardedFeature::parse("failure_held"),
            Some(GuardedFeature::FailureHeld)
        );
        assert_eq!(
            GuardedFeature::ALL.last(),
            Some(&GuardedFeature::FailureHeld)
        );
    }

    /// A run feature: a definition whose failed gate would hold its
    /// unconditional edge still names no guard of its own.
    #[test]
    fn guarded_features_never_names_failure_held() {
        let pb = Playbook::from_yaml(
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndeadline: 45m\nnodes:\n  - { id: start, type: start }\n  - { id: check, type: script, script: s.sh, runner: sh }\n  - { id: write, type: agent_task, prompt: w }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: check }\n  - { from: check, to: write }\n  - { from: write, to: done }\n",
        )
        .unwrap();
        assert_eq!(guarded_features(&pb), vec![GuardedFeature::Deadline]);
        assert!(!guarded_features(&pb).contains(&GuardedFeature::FailureHeld));
    }

    /// A definition with a pilot list and a timer wait names both, the
    /// pilot first: the order a `run_guard` carries them in.
    #[test]
    fn a_pilot_list_and_a_timer_wait_are_named_in_order() {
        let both = playbook(
            "  - id: work\n    type: script\n    script: scripts/item.sh\n    runner: sh\n    list:\n      items: { inline: [ { id: i1 }, { id: i2 } ] }\n      pilot: { items: 1 }\n  - { id: w, type: wait, wait_for: { type: timer, seconds: 3600 }, timeout_seconds: 7200 }\n",
        );
        assert_eq!(
            guarded_features(&both),
            vec![GuardedFeature::ListPilot, GuardedFeature::WaitPark]
        );
    }

    /// A definition with a `wait` whose `wait_for` is a timer carries the
    /// guard, so an older apb (which would count a park as paused time and
    /// wait the timer again) refuses to resume or pause the run; a webhook
    /// wait needs no guard.
    #[test]
    fn a_timer_wait_is_a_guarded_feature() {
        let timer = playbook(
            "  - { id: w, type: wait, wait_for: { type: timer, seconds: 3600 }, timeout_seconds: 7200 }\n",
        );
        assert_eq!(guarded_features(&timer), vec![GuardedFeature::WaitPark]);
        let webhook = playbook(
            "  - { id: w, type: wait, wait_for: { type: webhook, key: ci }, timeout_seconds: 60 }\n",
        );
        assert!(guarded_features(&webhook).is_empty());
        assert_eq!(GuardedFeature::WaitPark.as_str(), "wait_park");
        assert_eq!(
            GuardedFeature::parse("wait_park"),
            Some(GuardedFeature::WaitPark)
        );
    }

    /// An inbox wait parks through the same wait park, so it names the
    /// same guard; a webhook wait still needs none.
    #[test]
    fn an_inbox_wait_names_wait_park() {
        let inbox = playbook(
            "  - { id: w, type: wait, wait_for: { type: inbox, connector: echo, account: main }, timeout_seconds: 3600 }\n",
        );
        assert_eq!(guarded_features(&inbox), vec![GuardedFeature::WaitPark]);
    }

    /// A gate with `fields` or `show` names `review_fields`; one with
    /// `max_scope` names `review_max_scope`; the names round-trip.
    #[test]
    fn review_fields_and_max_scope_are_guarded() {
        let fields = playbook(
            "  - { id: g, type: human_review, fields: [{ name: amount, type: number }] }\n",
        );
        assert_eq!(
            guarded_features(&fields),
            vec![GuardedFeature::ReviewFields]
        );
        let show = playbook(
            "  - { id: g, type: human_review, show: [{ label: L, text: \"{{nodes.w.output}}\" }] }\n",
        );
        assert_eq!(guarded_features(&show), vec![GuardedFeature::ReviewFields]);
        let max_scope = playbook("  - { id: g, type: human_review, max_scope: { files: 5 } }\n");
        assert_eq!(
            guarded_features(&max_scope),
            vec![GuardedFeature::ReviewMaxScope]
        );
        assert_eq!(
            GuardedFeature::parse("review_fields"),
            Some(GuardedFeature::ReviewFields)
        );
        assert_eq!(
            GuardedFeature::parse("review_max_scope"),
            Some(GuardedFeature::ReviewMaxScope)
        );
    }

    /// The name round-trips.
    #[test]
    fn concurrency_parses_and_prints() {
        assert_eq!(GuardedFeature::Concurrency.as_str(), "concurrency");
        assert_eq!(
            GuardedFeature::parse("concurrency"),
            Some(GuardedFeature::Concurrency)
        );
    }
}

#[test]
fn untrusted_markers_that_reach_a_follower_are_a_guarded_feature() {
    use GuardedFeature::*;
    let yaml = "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndefaults: { profile: dev }\nparams:\n  - { name: body, type: text, untrusted: true }\nnodes:\n  - { id: start, type: start }\n  - { id: u, type: agent_task, prompt: \"x {{params.body}}\" }\n  - { id: m, type: agent_task, prompt: q, connectors: [{ name: gh, untrusted: true }] }\n  - { id: quiet, type: agent_task, prompt: quiet }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: u }\n  - { from: u, to: m }\n  - { from: m, to: quiet }\n  - { from: quiet, to: done }\n";
    let pb = Playbook::from_yaml(yaml).unwrap();
    // `u` follows the untrusted param; `quiet` reads nothing untrusted.
    assert_eq!(guarded_features(&pb), vec![UntrustedInput]);
    assert_eq!(
        GuardedFeature::parse("untrusted_input"),
        Some(UntrustedInput)
    );
}
