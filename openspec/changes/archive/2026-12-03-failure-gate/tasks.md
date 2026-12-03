# Tasks: failure-gate

Work in order, one task at a time. Before a section, read its decision in
`design.md` and the spec delta it names. Tick each box (`- [x]`) as soon
as the task is done, so an interrupted run resumes from the first open
box.

For every behaviour: write the failing test first, run it and see it
fail, then write the code. A compile error is an acceptable first failure
only for a test that names a type or function that does not exist yet.

Line numbers are those of main e70904fe9. Find every site by the name the
task or the design gives; a line is a hint.

Search the code with zg before opening files: `zg --rg -F <symbol>
<path>` (exact text) or `zg "<question>"` (orientation only). Verify an
edit with plain `rg`, never through the index.

## Environment

Set this in every shell before any cargo command:

```sh
export CARGO_BUILD_JOBS=6 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export CARGO_TARGET_DIR=$HOME/.cache/apb-failure-gate-target TMPDIR=$HOME/.cache/apb-failure-gate-tmp
mkdir -p "$TMPDIR"
```

Run cargo and bun under `nice -n 15 ionice -c 3`, and nextest with
`-j 6`. Never build under `/tmp` or `/dev/shm`, and never put a target
dir, cache or temp data inside the worktree. Before the first web command
run `(cd web && bun install --frozen-lockfile)` if
`web/node_modules/.bin/vite` is missing. Never touch the real
`~/.config/apb`: tests get a config dir under `$TMPDIR` through the
existing helpers. Never stop a process you did not start. Do not commit,
push or open a pull request unless the person who assigned the work says
so.

Commands (each crate has one integration binary, `main`):

1. A unit test: `cargo test -p agentic-playbooks-core --lib <module path>::tests::<name>`
   (the same for `agentic-playbooks-engine` and `agentic-playbooks-mcp`).
2. A suite test: `cargo test -p agentic-playbooks-engine --test main <file module>::<name>`
   (`-p apb` for the CLI's suite).
3. A freeze writer: run the command the failing freeze test prints
   (`APB_WRITE_FREEZE=1 ...`); the writer only adds; review its diff, then
   run the test again without the switch. A failing freeze test is never
   fixed by editing a fixture by hand.
4. Before the last task: `cargo fmt --all -- --check`,
   `cargo clippy --workspace --all-targets -- -D warnings`,
   `cargo metadata --format-version 1 >/dev/null && code-ranker check .`,
   `cargo nextest run --workspace -j 6` (or `cargo test --workspace`),
   `(cd web && bun run test && bun run check)`.

## 1. D1: the routing rule

Spec: `specs/unhandled-failure/spec.md`, requirements "An unconditional
edge does not carry a failure" and "A run says why the node after a held
failure did not run".

- [x] 1.1 Red unit tests in `crates/apb-core/src/graphutil.rs` `tests`:
  `weighs_failure_is_true_for_an_explicit_join`,
  `weighs_failure_is_false_for_an_implicit_fan_in`,
  `weighs_failure_is_true_when_the_target_routes_on_the_failed_node`
  (one case each for `node_status`, `output_match`, `output_field`,
  `no_new_items`), `weighs_failure_is_false_for_a_plain_target`. Red unit
  test in `crates/apb-core/src/schema.rs` tests:
  `edge_condition_reads_names_its_node` (`review_status` and `judge`
  read no node).
- [x] 1.2 Add `EdgeCondition::reads(&self, node: &str) -> bool` in
  `apb-core/src/schema.rs` with the body of the engine's private
  `condition_reads` (`crates/apb-engine/src/parallel.rs` line 144), and
  make `condition_reads` call it (or replace its uses). Add
  `pub fn weighs_failure(playbook: &Playbook, target: &str, failed: &str) -> bool`
  in `apb-core/src/graphutil.rs`: true when `target` has two or more
  incoming edges and one declares `join`, or an edge out of `target` has
  a condition with `reads(failed)`.
- [x] 1.3 Red suite tests in `crates/apb-engine/tests/suite/unhandled_failure_test.rs`
  (helpers `write_pb`, `run_it` exist; extend `run_it` to return the
  events when a test needs them):
  `a_failed_script_is_not_carried_on_by_an_unconditional_edge` (a
  `script` gate with one unconditional edge to a `script` writer that
  creates a file: no `edge_traversed` out of the gate, the writer has no
  `node_started`, the file does not exist, `run_error.node` is the gate,
  `reason` is the gate's first output line, `run_finished failed`);
  `a_fallback_edge_catches_the_failure`;
  `an_explicit_join_still_receives_the_failure`;
  `a_target_that_routes_on_the_failure_still_receives_it` (a non-condition
  target, an `agent_task` replaced by a `script` whose edges read the
  failed node); `a_timed_out_node_is_held_the_same_way` (a script with
  `timeout_seconds: 1` that sleeps); `only_the_weighing_edges_of_a_fan_out_are_taken`;
  `the_pair_of_status_edges_carries_the_run_on_purpose`. Keep the three
  existing tests (`a_failed_script_carried_on_by_an_unconditional_edge_fails_the_run`,
  `a_failed_child_playbook_carried_on_by_an_unconditional_edge_fails_the_parent`,
  `a_failure_a_later_condition_routes_on_is_handled`); rename the first
  two to `..._stops_the_run` and assert the target never started. The
  `CHECKED` test must keep passing unchanged.
- [x] 1.4 Red suite test in `crates/apb-engine/tests/suite/fork_failure_test.rs`:
  `a_fail_fast_fork_still_routes_before_the_rule`.
- [x] 1.4b Red suite test in `crates/apb-engine/tests/suite/resume_test.rs`:
  `an_older_carried_failure_with_a_fallback_resumes_as_journaled` (a
  hand-written 1.0.0 journal: a failed node with an unconditional edge to
  `a` and a `fallback` edge to `b`, the hop to `a` journaled, `a` not yet
  started; the resume runs `a` and never `b`). Red unit test in
  `parallel.rs` tests `a_journaled_carried_hop_is_not_re_routed`.
- [x] 1.5 Implement in `parallel.rs` `evaluate_route`: read
  `status_of(state, from)`; when it is `Failed` or `TimedOut`, an
  unconditional edge whose target does not satisfy
  `apb_core::graphutil::weighs_failure(playbook, &e.to, from)` is not
  pushed into `unconditional` and its check is `CheckResult::FailureHeld`
  (a new variant), unless the journal holds a hop of `from`'s latest
  execution along any unconditional edge the rule would hold
  (`state.hop_of_latest_run(from, &e.to) && state.routes(from, &e.to)`):
  then an older apb routed that execution and the hold is not applied
  (design D1, "A decision an older apb made"). Add the variant to `CheckResult`; update the doc
  comments of `evaluate_route`, `selected_edges`, `successors` and
  `unhandled_failure` (which journals it still serves: older journals
  and a target that weighs the failure but did not route on it), and of
  `FailurePolicy` and `FailurePolicy::Route` in `apb-core/src/schema.rs`.
- [x] 1.6 Read surfaces: `crates/apb-engine/src/diagnostics/route.rs`
  `result_name` maps the variant to `failure_held`;
  `crates/apb-engine/src/run_outcome/route_explain.rs` adds
  `NotRunCode::FailureHeld` (`failure_held`, append it to `ALL` and
  `as_str`) and maps it, with the detail "its source failed, and an
  unconditional edge does not carry a failure", in both places a check
  result is read: the observed record (`execution_fact`, the match on
  `c.result` at line 468 gains `"failure_held"`, and that recorded check
  is read before the `policy_to` summary at line 442 when it is
  `failure_held`; red test `a_held_edge_with_a_handler_hop_reads_failure_held`)
  and the inference
  (`infer`, line 557, gains `CheckResult::FailureHeld`). Red unit tests first: in `diagnostics/route.rs`
  `tests` `a_held_edge_is_recorded_failure_held`, in
  `run_outcome/route_explain.rs` (its tests module, or
  `crates/apb-engine/tests/suite/` where the route explain tests live:
  find them with `zg --rg -F "ConditionNotMatched" crates/apb-engine`)
  `a_held_edge_reports_failure_held`.
- [x] 1.7 Run `cargo test -p agentic-playbooks-core --lib graphutil`,
  `cargo test -p agentic-playbooks-engine --test main unhandled_failure_test`,
  `--test main fork_failure_test`, and the unit tests of 1.6.

## 2. D2: one failure tail

Spec: requirement "A failure no edge takes stops the run at the node".

- [x] 2.1 Red suite tests in `crates/apb-engine/tests/suite/failure_stop_test.rs`:
  replace `without_the_policy_an_unhandled_failure_is_still_an_engine_error`
  (line 234) by `without_the_policy_a_failure_stops_with_its_output`
  (`run_error.node` is the failed node, `reason` is its first output
  line); change the assertion of `a_node_policy_does_not_route_the_handler_to_itself`
  (line 381) from "no outgoing edge" to the handler's own output, keeping
  `handler_runs == 1`; add `a_named_handler_receives_a_held_failure` (a
  node with an unconditional edge fails, `defaults.on_failure: rescue`:
  a policy hop to `rescue`, the unconditional target never starts),
  `a_default_policy_failure_in_a_batch_stops_the_queued_branches` (two
  branches, one fails with no edge selected while the other's next node
  is queued: run failed naming the failed member, the queued head
  journaled cancelled), and `a_succeeded_node_without_an_edge_keeps_its_dead_end_reason`.
- [x] 2.2 Implement in `crates/apb-engine/src/scheduler.rs`: in the
  sequential arm (line 4127 to 4150) replace
  `playbook.defaults.on_failure == FailurePolicy::Stop` by
  `playbook.defaults.on_failure.target_for(&current).is_none()`; leave
  the empty-frontier error at line 4163 as it is (a failed node still
  reaches it when a `fail_fast` fork's settle or a join that is not ready
  leaves nothing to run). In the batch tail (line 2355) stop at the first member
  of `unhandled` in batch order whose `target_for` is `None`, before any
  policy hop is journaled; keep the hops for the others when none
  stops. Before a stop of either arm, write the routing record of the
  stopped node with `crate::diagnostics::route::record_decision(log,
  &playbook, node, &state_now, &evaluation)` (`advance_frontier` writes it
  otherwise, `scheduler/node.rs` line 5861, and the stop returns before
  it), so "why it did not run" reads an observed `failure_held` instead
  of inferring it. In `diagnostics/route.rs` `mode_name` (line 158) a
  `FanOut` evaluation with a `FailureHeld` check is recorded as
  `fan_out` (other fan-outs keep writing nothing); red test
  `a_partial_fan_out_with_a_held_edge_is_recorded`. Update the comments that say `route` is an engine
  error.
- [x] 2.3 Update the comments that describe the old rule, never an
  assertion that a failed run is failed:
  `crates/apb-cli/tests/suite/journal_corpus_test.rs` (the row D11
  comment, line 2849: the run now stops at `look`; the asserted
  `run_error.node` is unchanged) and
  `crates/apb-cli/tests/suite/connector_cli.rs` (the comment at line
  712).
- [x] 2.4 Run `cargo test -p agentic-playbooks-engine --test main failure_stop_test`,
  `--test main unhandled_failure_test`, then the whole engine suite
  `cargo nextest run -p agentic-playbooks-engine -j 6`; fix every test
  that pinned the carried failure by changing what it expects only when
  the expectation was the carried path, and list each such test in the
  commit body.
- [x] 2.5 A failure a batch member's finish journaled and nothing took is
  owed by every drive over the journal that no person's `from_node`
  started (`scheduler/owed_failure.rs` `settle`): before anything runs it
  stops the run at the node or hands it to its handler, and the failed
  node does not run again, also when the resume plan made it `current`
  (two or more siblings left interrupted, the failed member the last to
  finish) or a sibling's edge queued it. Red first: the table
  `resume_test::a_batch_members_failure_nothing_took_is_settled_in_every_resume_shape`
  (crash, pause and `--now` pause; the failed member current, beside
  the restarted work, or ended last; zero, one or two interrupted
  siblings; a stop or a handler; `from_node` naming the failed member or
  a sibling) and
  `resume_test::a_failed_member_a_sibling_queues_again_still_stops_the_run`.

## 3. D3: the run guard

Spec: requirement "An older apb does not carry a held failure".

- [x] 3.1 Red unit tests in `crates/apb-core/src/validate/guarded.rs`
  `tests`: `failure_held_parses_and_prints`,
  `guarded_features_never_names_failure_held`. Red suite tests in
  `crates/apb-engine/tests/suite/run_guard_test.rs`:
  `a_held_failure_writes_the_guard_with_its_finish` (the guard follows
  the gate's `node_finished` in the same write),
  `a_failed_batch_member_writes_the_guard_after_its_finish`,
  `a_failure_routed_by_a_fallback_is_still_guarded`,
  `the_guard_keeps_the_names_the_run_already_carries` (a playbook with
  `deadline:`), `a_node_without_an_unconditional_edge_writes_no_guard`,
  `a_session_supervised_run_writes_the_guard_too`,
  `an_unattended_stop_of_a_held_node_writes_the_guard` (the
  `close_open` path), and
  `a_patch_keeps_failure_held` (append a guard naming it to a journal by
  hand, then run the patch the existing patch tests use, in
  `crates/apb-engine/src/scheduler/patch.rs` tests if the suite cannot
  reach it).
- [x] 3.2 Add `GuardedFeature::FailureHeld` at the end of the enum and of
  `ALL` (16 entries), `as_str` `failure_held`, and a doc line saying it
  is a run feature that `guarded_features` never names.
- [x] 3.3 Add `pub(crate) fn may_hold_nodes(playbook: &Playbook) -> BTreeSet<String>`
  in `parallel.rs` beside `evaluate_route` (the nodes with an
  unconditional outgoing edge, not `fallback`, whose target fails
  `graphutil::weighs_failure(playbook, &e.to, node)`), with a unit test
  `may_hold_nodes_match_the_held_edges_of_evaluate_route`. In
  `crates/apb-engine/src/event.rs`: `EventLog` gains a field
  `failure_hold: BTreeSet<String>` and `pub(crate) fn set_failure_hold(&mut self, nodes: BTreeSet<String>)`;
  in `append_lines`, when `lines[0]` is a `NodeFinished` of a node in the
  set with status `failed` or `timed_out`, the run guard appended after
  the checkpoint (line 3207, after any deferral guard of line 3194)
  carries the latest guard's names plus `failure_held`, sorted, also when
  the run was not guarded before; nothing is put before the finish, and
  `self.run_guard` folds the names once the write succeeded. Red unit
  tests in `event.rs` tests:
  `a_failed_finish_of_a_held_node_is_followed_by_the_guard_in_one_write`,
  `a_failed_finish_with_an_open_deferral_writes_both_guards_in_order`,
  `a_second_failed_finish_writes_no_second_guard`,
  `a_succeeded_finish_writes_no_guard`. Call `log.set_failure_hold(parallel::may_hold_nodes(&playbook))`
  at the top of `drive_inner` (`scheduler.rs`) and in
  `scheduler/patch.rs` `apply_patch` once the patched definition replaces
  the executed one.
- [x] 3.4 In `crates/apb-engine/src/scheduler/prepare.rs` give
  `run_guard_of` a `failure_held: bool` and set it in `run_guard`
  (line 2066) when any `RunGuard` of `events` names `failure_held`.
- [x] 3.5 Red test in `crates/apb-engine/tests/suite/resume_test.rs`:
  `an_older_carried_failure_resumes_as_journaled` (a hand-written journal
  in 1.0.0's shape: a failed `check`, `edge_traversed check -> wait_here`
  where `wait_here` is a `human_review` that started and has no
  decision; resume, decide, and the run ends failed by the end-of-run
  check naming `check`). It may pass before any code of this section;
  say so in the commit body.
- [x] 3.6 Red test in `crates/apb-cli/tests/suite/journal_corpus_test.rs`,
  shaped like row D11: `a_held_run_is_refused_by_the_released_binaries`
  (this binary writes a run that stops at a held gate; each released
  binary of `APB_OLD_BINARIES` refuses `apb resume <run> --from-node
  <gate>` and stops it with `apb stop`), with an explicit assertion for
  `v1.0.0`. Add `v1.0.0` to `OLD_APB_TAGS` in `.github/workflows/ci.yml`
  (line 307) so CI runs the stable binary too. It skips locally without
  the binaries.
- [x] 3.6b Red tests in `run_guard_test.rs` (D3: the guard follows the
  finish in the same write):
  `a_cut_right_after_the_failed_finish_still_holds_the_failure` (cut a
  held run's journal immediately after the gate's `node_finished`, with
  no guard line: this build resumes it, still holds the failure and runs
  nothing after the failed node) and
  `a_cut_after_the_guard_line_names_failure_held` (cut after the guard
  line: the latest `run_guard` names `failure_held`, and `event::read_all`
  of a journal whose guard names an unknown feature refuses to continue,
  the reader an older apb uses).
- [x] 3.7 The machine-code freeze: the `guard` lines are generated from
  `GuardedFeature::ALL` (`freeze_tests.rs` line 3124), so run the writer
  the failing test names; `machine-codes-1.0.txt` gains
  `guard failure_held`.
- [x] 3.8 Run `cargo test -p agentic-playbooks-core --lib validate::guarded`,
  `cargo test -p agentic-playbooks-engine --test main run_guard_test`,
  `--test main resume_test`, `cargo test -p agentic-playbooks-mcp --lib server::freeze_tests`.

## 4. D5: V350 and the registry meanings

Spec: requirements "The validator warns where a script's failure now
stops the run" and "A pair of status edges says go on whatever the
status".

- [x] 4.1 Red unit tests in `crates/apb-core/src/validate/mod.rs` (a new
  `#[cfg(test)] mod failure_gate_tests` beside the others, using the
  module's `codes(&pb)` helper): `v350_fires_on_a_script_gate_before_a_writer`,
  `v350_names_the_gate_and_the_target`, `v350_is_silent_with_on_failure_stop`,
  `v350_is_silent_with_a_named_handler`, `v350_is_silent_with_a_fallback_edge`,
  `v350_is_silent_when_the_target_routes_on_the_script`,
  `v350_is_silent_before_a_finish`, `v350_is_silent_on_an_agent_task`,
  `v350_is_silent_on_a_definition_with_an_error`,
  `the_pair_of_status_edges_to_one_target_validates_without_v34_v39_or_v350`.
- [x] 4.2 Register `("V350", &[Severity::Warning], "a script node's failure stops the run because its unconditional edges do not carry it")`
  at the end of `CODES` in `crates/apb-core/src/validate/codes.rs`.
  Correct the meanings of V39 ("conditional edges off a non-condition
  node cover only one of success and failure and declare no fallback")
  and V40 ("a condition on a non-condition node references a node that
  cannot execute before it"); code and severity stay.
- [x] 4.3 Implement `pub(crate) fn check_failure_gates(playbook, r)` in
  `crates/apb-core/src/validate/graph.rs` (design D5, the message text
  given there) and call it from `validate()` in `validate/mod.rs` right
  after `check_conditions` (line 477), inside `if r.is_valid()`.
- [x] 4.4 The freeze: add a witness document `witness/V350` to
  `crates/apb-core/tests/fixtures/schema-1.0/witnesses.yaml` (written by
  hand like the others, `# apb-witness-kind: playbook`,
  `# apb-witness-expects: V350 warning`, a `script` node with one
  unconditional edge into an `agent_task` before the finish), then run
  `APB_WRITE_FREEZE=1 cargo test -p agentic-playbooks-core --test main schema_freeze_test::write_freeze`
  so `validator-codes.txt` gains `V350 warning active`; then the freeze
  tests without the switch.
- [x] 4.5 Run `cargo test -p agentic-playbooks-core` and
  `cargo test -p apb --test main validate` (the CLI's `apb validate`
  tests).

## 5. D6: the repair object and actions

Spec: `specs/driver-repair/spec.md`.

- [x] 5.1 Red unit tests in `crates/apb-engine/src/run_view.rs` `tests`:
  `failed_node_is_the_run_errors_failed_node`,
  `failed_node_is_none_for_a_goal_failure`,
  `repair_of_a_project_run_is_patchable`,
  `repair_of_a_global_run_is_not_patchable`,
  `repair_of_an_apb_prefixed_id_is_not_patchable`,
  `repair_output_keeps_the_tail`, `repair_fed_by_names_the_latest_inputs`,
  `repair_of_a_patched_run_names_the_migrated_version`,
  `repair_params_redact_a_secret_param`,
  `no_repair_for_a_succeeded_or_aborted_run`.
- [x] 5.2 Implement `RunView::failed_node() -> Option<(String, NodeStatus)>`
  and `RunView::repair() -> Option<RepairView>` in `run_view.rs` (design
  D6 items 1 and 2): the id and version from the fold
  `scheduler::run_ref::run_playbook_ref` does (`run_started`, then the
  latest `run_migrated`; factor the fold out over `&[Event]` so the view
  needs no root), the scope
  from `run_origin::origin_of_events(&self.events)`, the reserved prefix
  through `apb_core::bundled::is_reserved_id`, the output from the
  latest `node_finished` of the node clipped with
  `crate::run_wait::clip_tail(text, REPAIR_OUTPUT_MAX_BYTES)` (a new
  `pub const REPAIR_OUTPUT_MAX_BYTES: usize = 4096`), `fed_by` from the
  latest `edge_traversed` events whose `to` is the node, `params` from
  `run_config::read_run_config(run_dir)` through
  `apb_core::run_params::redacted` with the declared secret params of
  the run's `playbook.yaml` (an unreadable `run.yaml` gives no
  `params`). `repair` takes the run dir for these two reads.
- [x] 5.3 Red unit tests in `crates/apb-engine/src/next_action/tests.rs`:
  `a_failed_project_run_offers_the_three_repair_actions` (codes, order
  before `read_report`, arguments, principals),
  `a_failed_global_run_offers_no_patch`,
  `a_goal_failure_offers_no_resume`,
  `the_resume_action_names_the_failed_node`,
  `an_open_send_comes_before_the_repair_actions`,
  `a_succeeded_run_offers_no_repair_action`,
  `the_repair_commands_render` (in `command.rs` terms: `apb run <id>
  --scope <scope> --continued-from <run>` and `apb resume <run>
  --from-node <node>`; `patch_playbook` has no command).
- [x] 5.4 Add `ActionCode::PatchPlaybook` (`patch_playbook`) and
  `ActionCode::RerunFromRun` (`rerun_from_run`) before `ReadReport` in
  the enum and in `ALL` (15 entries) in `next_action/types.rs`. Add
  `Kind::Repair` to `verdict.rs` (line 34) between `Intent` and `Report`
  and build the actions in `finished` (line 232) from
  `obs.view.repair(&obs.run_dir)` under that kind; `resume_run` carries
  `from_node` as a given argument. Render them in
  `next_action/command.rs` (line 309 area; a `ResumeRun` with a
  `from_node` value adds `--from-node`; `PatchPlaybook` returns `None`).
  In `crates/apb-mcp/src/tools/actions.rs`: `tool_of` maps them to
  `playbook_update` and `playbook_run`; `known_arguments` (line 170)
  does not insert `run_id` for the two codes. Red test in
  `actions.rs` tests: `the_repair_calls_match_their_tool_schemas` (the
  rendered arguments of each repair action deserialize into
  `PlaybookWriteArgs`, `PlaybookRunArgs` and `RunResumeArgs`). In the
  CLI's action lines (`crates/apb-cli/src/actions.rs` `lines`, line 34)
  a `patch_playbook` without a command prints "(MCP playbook_update, or
  the dashboard's editor)" instead of the supervisor label; red test in
  its tests module `a_patch_action_is_not_labelled_a_supervisors`.
- [x] 5.5 The machine-code freeze: add `"patch_playbook"` and
  `"rerun_from_run"` to the action-code list of the source scanner in
  `crates/apb-mcp/src/server/freeze_tests.rs` (the
  `"crates/apb-mcp/src/tools/actions.rs", "render"` entry, line 3745),
  then run the writer.
- [x] 5.6 Red tests in `crates/apb-mcp/src/server/tests.rs`:
  `run_wait_of_a_failed_run_carries_repair_and_the_repair_line`
  (`next` is the first repair action's reason, `instruction` the duty
  text), `run_wait_of_a_failed_run_with_an_open_send_leads_with_the_send`,
  `run_wait_of_a_succeeded_run_keeps_done`,
  `run_status_of_a_failed_run_carries_repair`,
  `run_report_of_a_failed_run_carries_repair`,
  `a_repair_output_is_redacted` (a secret param value printed by the
  failing script), `the_repair_duty_is_in_six_tool_descriptions`,
  `tier0_is_byte_identical` (exists; keep it passing).
- [x] 5.7 Implement: `repair` in `run_wait_result_as` (`tools/run.rs`
  line 899, added to the `fields` list so the redaction covers it),
  `run_status_as` (line 385) and `run_report_as` (line 1049); for
  `WaitReason::Finished` with `res.status == RunStatus::Failed` the
  `instruction` is `DRIVER_REPAIR_CONTRACT`. Add `driver_repair_contract!()`
  and `pub const DRIVER_REPAIR_CONTRACT` beside `host_task_contract!` in
  `crates/apb-engine/src/host_task.rs` with the text of design D6 item 5,
  and `concat!` it into the descriptions of `run_wait`, `run_status`,
  `run_report`, `run_resume`, `playbook_run`
  (`crates/apb-mcp/src/server/run.rs`) and `playbook_update`
  (`server/playbook.rs`).
- [x] 5.8 The result freeze: add two variants to `RESULT_VARIANTS` in
  `freeze_tests.rs` (line 4237), `run_wait/finished_failed` and
  `run_status/failed`, each with a producer that runs a playbook whose
  script gate fails at a held edge (model the producers on the existing
  `run_wait/finished` one), and name them in `DOCUMENTED_VARIANTS` (line
  4432) under `run_wait` and `run_status`; `docs/HOST-INTEGRATION.md`
  documents both (task 8.2). Run the writer; the fixture
  `mcp-results-1.0.json` gains the two variants with the `repair` keys.
- [x] 5.9 The standing block: red test in `crates/apb-cli/src/onboarding.rs`
  tests `the_standing_block_names_the_repair_duty` (it contains
  `run_wait`, `repair` and `continued_from`, no em dash, no
  exclamation mark); then edit `crates/apb-cli/assets/playbook-instructions.md`:
  "Two duties" becomes "Three duties", and a paragraph after the save
  paragraph: "When a playbook run you drive ends failed, repairing it is
  your job: run_wait returns repair and the next actions; patch the
  playbook and run it again, or re-run the failed node, and ask the
  person only for decisions that are theirs." Run the setup and init
  tests that read the block (`cargo test -p apb --test main setup_cli_test`,
  `cargo test -p apb --test init_interactive_test`) and fix only what
  compares the old bytes.
- [x] 5.10 The CLI: red tests in `crates/apb-cli/tests/suite/run_wait_cli_test.rs`
  `apb_wait_prints_the_duty_on_a_failed_run` (the exit code a failed run
  has today) and `apb_runs_prints_the_repair_commands`; implement the
  print in `crates/apb-cli/src/run.rs` `wait_cmd` (after
  `print_next_actions`, only for a failed run) and in
  `follow_auto_cmd` for `WaitExit::Failed`.
- [x] 5.11 The dashboard: `web/src/lib/api/core.ts` `resumeRun` opts gain
  `fromNode?: string` sent as `from_node`; `NextActionsPanel.svelte`
  passes the given `from_node` of a `resume_run` action, and for a
  `patch_playbook` action of a project run (the only run that gets one,
  D6: a global run gets no `patch_playbook` action in this change) shows
  a link to `#/edit/<workspace>/<id>` instead of "No command line came
  with this action" (line 253).
  `crates/apb-server/src/routes/runs.rs` `RunDetail` (line 27) gains
  `repair: Option<RepairView>` (red test in that module's tests
  `run_detail_of_a_failed_run_carries_repair`), and
  `web/src/pages/RunView.svelte` shows it (the node, its status, the
  output tail, `why_not`). Red vitests first:
  `web/src/lib/NextActionsPanel.test.ts` `resume of a failed run sends
  from_node` and `a patch action links to the editor`, and a test beside
  `RunView.svelte` (`RunView.repair.test.ts`) `a failed run shows what
  failed`. Regenerate the contract:
  `APB_WRITE_TS=1 cargo test -p agentic-playbooks-server --lib ts_contract`
  (`api.gen.ts` and `consts.gen.ts` gain the two action codes and
  `failure_held`).
- [x] 5.11b A run that read external data (`external_data::is_flagged`)
  is not patchable whatever its scope: `why_not` is
  `WHY_NOT_EXTERNAL_DATA`, checked first, and `next_actions` offer the
  rerun and the resume only. Tests
  `run_view::repair::tests::repair_of_an_external_data_run_is_not_patchable`
  and `next_action::tests::a_failed_external_data_run_offers_no_patch`.
- [x] 5.12 Run `cargo test -p agentic-playbooks-engine --lib next_action`,
  `cargo test -p agentic-playbooks-engine --lib run_view`,
  `cargo test -p agentic-playbooks-mcp`,
  `cargo test -p apb --test main run_wait_cli_test`,
  `(cd web && bun run test && bun run check)`.

## 6. D7: the host task names earlier failures

Spec: requirement "A host task names the failures before it".

- [x] 6.1 Red unit tests in `crates/apb-engine/src/host_task.rs` `tests`:
  `a_pending_task_names_the_failures_before_it`,
  `a_pending_task_without_earlier_failures_has_no_failed_before`,
  `a_failure_after_the_request_is_not_named`,
  `failed_before_carries_no_output_text`.
- [x] 6.2 Implement `FailedBefore { node, status }` (`Serialize`,
  `Deserialize`, `ts` derive like `PendingHostTask`), the fields
  `failed_before` (`skip_serializing_if = "Vec::is_empty"`) and
  `failure_note` (`skip_serializing_if = "Option::is_none"`) on
  `PendingHostTask`, filled in `pending_task` (line 510) from `events`:
  the latest `node_finished` of each other node before the task's
  `host_task_requested`, status `failed` or `timed_out`; no output text
  (design D7). The note is a `pub const
  FAILURE_NOTE` with the design's sentence.
- [x] 6.3 `apb tasks`: red test in `crates/apb-cli/tests/suite/host_mode_cli_test.rs`
  `apb_tasks_names_an_earlier_failure`; print one line per entry in
  `crates/apb-cli/src/tasks.rs` `tasks_cmd`, with and without `--full`.
- [x] 6.4 The result freeze: a variant `run_wait/needs_host_task_after_failure`
  in `RESULT_VARIANTS` whose producer routes a failed script to a handler
  `agent_task` in host mode, named in `DOCUMENTED_VARIANTS` under
  `run_wait` and documented in `docs/HOST-INTEGRATION.md`; run the
  writer.
- [x] 6.5 Regenerate the TypeScript contract (5.11 command) and run
  `cargo test -p agentic-playbooks-engine --lib host_task`,
  `cargo test -p agentic-playbooks-mcp --lib server::freeze_tests`,
  `cargo test -p apb --test main host_mode_cli_test`.

## 7. D8: the refusals name the other way

Spec: `specs/global-playbooks/spec.md`, and "A supervisor refusal names
the other way" in `specs/driver-repair/spec.md`.

- [x] 7.1 Red tests: in `crates/apb-mcp/src/server/tests.rs`
  `supervise_self_global_unsupported_names_the_other_way`; in
  `crates/apb-cli/tests/suite/global_run_cli_test.rs`
  `supervise_global_unsupported_names_the_other_way` (exit 2, the
  sentence); keep the existing supervisor-token refusal tests passing.
- [x] 7.2 Implement: `detail` on the `supervise_self_global_unsupported`
  answer (`crates/apb-mcp/src/server/run.rs` line 653); the sentence of
  `SUPERVISE_GLOBAL` (`crates/apb-cli/src/run.rs` line 965) and of
  `patch_global_unsupported` (`crates/apb-engine/src/run_origin.rs`
  `patch_refusal` line 102) say "start it without supervision; when a
  run fails, run_wait returns repair with the next actions". The answer
  of `supervise_self_global_unsupported` is no frozen result variant, so
  no freeze changes.

## 8. Docs, mirrors and the record

- [x] 8.1 `docs/HOWTO-authoring.md`, "Unhandled failures
  (defaults.on_failure)" (line 3624): the new rule of an unconditional
  edge and the two weighing shapes; `route` and `stop` now ending the run
  the same way, also with branches queued; the two explicit forms (the
  pair of `node_status` edges, an unconditional edge plus a `fallback`);
  V350; the run guard. Add a section "Repairing a failed run" (the
  `repair` object, the three actions, the duty), which `playbook_howto`
  serves.
- [x] 8.2 `docs/HOST-INTEGRATION.md`: the `repair` object of `run_wait`,
  `run_status` and `run_report`, the two action codes and `from_node`,
  `failed_before` and `failure_note` of a host task, the duty text
  (section "Host execution mode" and the run_wait results).
- [x] 8.3 `docs/COMPATIBILITY.md`: under "Not covered", "how the engine
  routes a failed node (each change is named in the release notes)"; in
  "How it is guarded", the released binary corpus names `v1.0.0` too.
- [x] 8.4 `CLAUDE.md` and `AGENTS.md` in the same change (mirror rule):
  `graphutil` `weighs_failure`, `validate/graph` V350, `guarded`
  `failure_held`, `parallel` the held edge, `next_action` the two codes
  and `from_node`, `run_view` `repair`, `host_task.rs`
  `driver_repair_contract!` and `failed_before`, a short concept entry
  "A failure stops at the node".
- [x] 8.5 `docs/release-notes/v1.1.0.md`: the behaviour change first (a
  failure stops at the node; `route` stops like `stop`; a sibling branch
  no longer outlives a failure), the migration (V350, the two explicit
  forms), the run guard and what 1.0.0 does with such a run, the repair
  object and actions, the host task's earlier failures. The version bump
  to 1.1.0 (`[workspace.package] version` in `Cargo.toml`, `Cargo.lock`)
  belongs to the pull request that is released; the person who assigns
  this work says whether that is this one.
- [x] 8.6 The public design record
  `docs/superpowers/specs/2026-12-03-failure-gate-design.md`, from this
  `design.md` without the review record.
- [x] 8.7 The gates of Environment item 4, all green;
  `openspec validate failure-gate --strict`.
