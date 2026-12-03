# Design: failure-gate

Line numbers are those of main e70904fe9 (apb 1.0.0). Find every site by
the name given here; a line is a hint.

## Context

The contract this change is measured against: the agent that drives a
playbook run watches for problems, fixes the playbook and runs it again,
or continues the current run when that is possible; a failure that is
apb's fault gets a patch that covers every problem found.

The incident, in generic form: a playbook had a `script` node acting as
a gate (it validated the previous node's output) and, out of it, one
unconditional edge to an agent step that writes to an external system.
The gate failed. The engine took the unconditional edge anyway, the
writing step and a report ran, and only then did the run end `failed`
with `run_error` "node `<gate>` failed and no route handled the failure:
it went on along an unconditional edge, so the run cannot finish as
succeeded". The run was driven in host mode by an external agent that
read nothing saying an earlier node had failed, took its next host task
as a sign the gate had passed, and was told "done: the run is over" at
the end. `apb validate` answers `OK` for that shape.

This change is the first of two. The second, `playbook-scope`
(`openspec/changes/playbook-scope/`), lets a driver read, update and
validate a global playbook and change scripts in an update; until it
lands, the repair of a global run offers the rerun and the resume but not
the patch, and says why.

## Findings

| Problem | Verdict | Evidence (main e70904fe9) |
|---|---|---|
| P1 the engine carries a failure along an unconditional edge, and marks the run failed only at a success finish | apb defect: a documented behaviour that contradicts the contract, since the writes happen before the run is failed | `crates/apb-engine/src/parallel.rs` `evaluate_route` (line 380): the available unconditional edges are returned (line 425) before any condition is read; the policy applies only when nothing routes: sequential arm `crates/apb-engine/src/scheduler.rs` lines 4105 to 4176, batch tail lines 2335 to 2399; the late verdict: the finish arm line 1369 over `parallel::unhandled_failure` (line 176); documented in `crates/apb-core/src/schema.rs` `FailurePolicy` (line 1125) and `docs/HOWTO-authoring.md` "Unhandled failures (defaults.on_failure)" (line 3624). No `openspec/specs/*` capability states the routing of a failure. |
| P1b under the default `route`, a failed node no edge takes ends only its own branch while other branches are queued, and the run can then end `succeeded` | apb defect | sequential arm: only an empty frontier turns it into the drive error "has no outgoing edge and is not finish" (`scheduler.rs` line 4163); batch tail: `route` journals nothing for an unhandled member (lines 2355 to 2371); `unhandled_failure` ignores a failed node the run never left (its doc, `parallel.rs` line 173). |
| P2 no validator warning for a gate whose failure nothing reads | apb defect | `crates/apb-core/src/validate/graph.rs` `check_conditions` (line 159) skips a node whose edges are all unconditional (line 179); no code in `validate/codes.rs` covers it. |
| P6 the driving agent is not told, and not expected, to repair | documented behaviour against the contract | `run_wait` of a failed run answers `next: "done: the run is over; call run_report only if you need the details"` (`crates/apb-mcp/src/tools/run.rs` `run_wait_result_as` line 916); the only next action of an ended run besides a send to resolve is `read_report` (`crates/apb-engine/src/next_action/verdict.rs` `finished` line 232); the host task contract (`crates/apb-engine/src/host_task.rs` `host_task_contract!` line 39) and a pending host task (`pending_task` line 510) say nothing of an earlier failure; TIER0 (`crates/apb-mcp/src/instructions.rs`) and the standing block (`crates/apb-cli/assets/playbook-instructions.md`, written by `apb init`) name no repair; an autonomous run never parks for a supervisor (`crates/apb-engine/src/run_config.rs` `parks_on_failure` line 128). The repair paths that exist for every driver, `run_resume` with `from_node` (`scheduler/resume.rs` `plan_resume` line 96) and `playbook_run` with `continued_from` (`crates/apb-mcp/src/server/args.rs` line 116), are named nowhere a driver reads. |
| P3, P4, P5 a run and get/update resolve one id differently; a global playbook cannot be read, updated, listed or validated through MCP or the CLI; an update cannot change scripts | documented behaviour against the contract | moved with their evidence to `playbook-scope` |

Further defects on the same paths, fixed here:

- **F3** A drive error ends the run with `run_error.node: None`, the node
  only inside the sentence (`scheduler.rs` line 509 to 522). Under D2 a
  failure no edge takes stops through `stop_on_unhandled_failure`, which
  journals the node; the drive error stays only for a succeeded dead end
  of a batch.
- **F4** `supervise_self_global_unsupported` (`crates/apb-mcp/src/server/run.rs`
  line 653 to 658), the CLI's `supervise_global_unsupported`
  (`crates/apb-cli/src/run.rs` line 965) and `patch_global_unsupported`
  (`crates/apb-engine/src/run_origin.rs` `patch_refusal` line 102) name no
  other way. D8.
- **F6** `run_wait` returns only on an end, a gate or a stop: with D1 and
  D2 a held failure ends the run at once, so the wait returns; no change
  to its stop conditions.
- **F7** The registry's one-line meanings of V39 and V40
  (`validate/codes.rs` lines 182 to 190) describe `review_status` rules,
  while the validator emits them for the coverage and reachability of
  conditional edges off a non-condition node (`validate/graph.rs` lines
  226 and 265; `docs/HOWTO-authoring.md` line 2776 agrees with the
  validator). The meaning text is corrected; no fixture holds it
  (`schema-1.0/validator-codes.txt` holds `V39 warning active`).

Not a defect, recorded so it is not "fixed" by mistake: an unconditional
edge beside a conditional one is the error V34 (`validate/graph.rs` line
595 to 616); it stays.

## Decisions

### D1: an unconditional edge does not carry a failure

**Decision.** When the latest execution of a node ended `failed` or
`timed_out`, an unconditional edge out of it (no `condition`, not
`fallback`) is not selected unless its target weighs the failure:

- the target is an explicit join (two or more incoming edges, one of
  which declares `join`), whose verdict weighs a delivered failure; or
- an outgoing edge of the target has a condition that reads the failed
  node (`node_status`, `output_match`, `output_field` or `no_new_items`
  naming it), whatever the target's kind (the `build -> check` shape of
  `unhandled_failure_test.rs` `CHECKED`, and a step whose own routing
  decides on the failure).

The selection then falls through as the rule always does: the
conditional edges in declaration order, then the first available
`fallback`. An unconditional edge plus a `fallback` edge, which V34
allows and whose fallback was dead until now, becomes "go on, or on a
failure go there".

The predicate is one function in `crates/apb-core/src/graphutil.rs`,
`weighs_failure(playbook, target, failed) -> bool`, over one method
`EdgeCondition::reads(&self, node) -> bool` in `apb-core/src/schema.rs`
that replaces the engine's private `condition_reads`
(`parallel.rs` line 144, used by `unhandled_failure`). The engine's
`evaluate_route` calls it, so the live decision (`selected_edges`,
`successors`, `advance_frontier`, the batch tail) and the re-derivation
of the read surfaces (`evaluate_route_as_run`, `evaluate_live_route`)
share it; V350 (D5) calls the same function.

A skipped edge is marked with a new `CheckResult::FailureHeld`. The mode
is `DeadEnd` when nothing else is taken, `OneOf` when a conditional or
fallback edge is, `FanOut` when only some unconditional edges are held.

A supervised run is not touched: it parks on a failure before any
routing (`scheduler.rs` line 3982, batch line 2267), and the directive
it resumes on re-runs or skips the node.

A decision an older apb made stays its decision. When the journal holds
a hop of the node's latest execution (`RunState::hop_of_latest_run` and
`RunState::routes`) along an unconditional edge the rule would hold, an
older binary routed that execution, and `evaluate_route` does not apply
the hold to it: the re-derivation reproduces the old decision, so
`routed_targets`, which unions the journaled hops with the
re-derivation, does not add a fallback or conditional target the old
binary never chose (a failed node with an unconditional and a `fallback`
edge, review round 3). A decision of this build never journals a hop
along a held edge, so the exception never applies to it.

The end-of-run verdict `unhandled_failure` stays: it still serves a
journal an older binary wrote, and a carried failure a weighing target
did not route on.

**Alternatives.**
- *Only the explicit join and a `condition` target carry a failure.*
  Cost: a step whose own edges read the failed node (`test -> fix` with
  `fix -> test` on `test`'s failure) stops at the first failure, and
  such a run succeeds on 1.0.0 because `unhandled_failure` counts the
  reading edge as handling.
- *Fail earlier only at the next node that may write.* Cost: a "may
  write" notion at routing time, a read-only node still runs on a failed
  input, and the author's graph says one thing while the run does
  another.
- *An opt-in edge field (`on_failure: continue`).* Cost: a schema field,
  a second way to say what the pair of `node_status` edges says, and the
  default would still have to change to fix the incident.
- *Warn only.* Cost: the incident repeats for every author who does not
  read the warning.

**Why this one.** The unconditional edge means "always" to the engine
and "then" to every author who draws a chain; the incident is what
"then" costs. Routing is the one place the live decision and every read
surface share, so one predicate fixes the run, the batch, the run graph
and "why it did not run" together, and the carve-out is exactly the
handling `unhandled_failure` already recognised, one hop deep.

### D2: one failure tail, and `route` stops like `stop`

**Decision.** When a node ends `failed` or `timed_out`, nothing is
selected and no `fail_fast` fork took the failure:

- a named handler (`defaults.on_failure: <node>`, the node not the
  failed one) receives it as a journaled policy hop, as today; a handler
  already queued gets no second hop and runs from the queue, as today;
- otherwise (`route`, the default, `stop`, or the handler itself
  failing) the run ends failed at once through
  `stop_on_unhandled_failure`: every queued head journaled cancelled,
  `run_error` with `node` set and the first line of the node's output as
  the reason, then `run_finished failed`.

In the sequential arm (`scheduler.rs` line 4135) the test
`on_failure == FailurePolicy::Stop` becomes
`on_failure.target_for(&current).is_none()`; the empty-frontier drive
error (line 4163) then fires only for a succeeded node, which keeps
`dead_end_reason`. In the batch tail (line 2355) the first unhandled
member in batch order whose `target_for` is `None` stops the run; the
members before it with a handler are not hopped, since the run stops.
The batch's own "produced no runnable successor" error stays for a batch
whose members all succeeded into nothing.

A resume is not changed. A driver that died after a failed node's
`node_finished` and before its stop leaves the run as a `stop` policy
leaves it today: a plain resume is refused as having no successor
(`resume.rs` line 1199), nothing runs past the failure, `apb resume
--from-node` re-runs and `apb stop` ends it.

**Alternatives.** *Apply the tail in the resume too.* Cost: a third
copy of the failure tail in the `After` seed (`scheduler.rs` line 823)
and in `resume_inner`'s refusal, for a window a person closes with one
command and in which nothing wrong runs. *Keep `route` as the drive
error.* Cost: `run_error.node` stays `None` (F3) and a parallel branch
keeps outliving its failure (P1b).

**Why this one.** `route` and `stop` now mean the same thing for a
failure with nowhere to go, which is what every author of a `route`
playbook already got at the end of a linear run; the reason becomes the
node's own output, and a sibling branch no longer hides the failure.

### D3: a run guard keeps an older apb from carrying a held failure

**Decision.** A new `GuardedFeature::FailureHeld` (`failure_held`), a
run feature like `eval_doubles` that `guarded_features` never names. The
event log writes it, the way it already writes a run guard after every
checkpoint (`event.rs` `append_lines`, line 3207): it keeps a hold set,
the nodes of the executed definition that may hold an edge
(`parallel::may_hold_nodes(playbook)`: nodes with an unconditional
outgoing edge, not `fallback`, whose target does not weigh their failure,
the static half of D1's predicate). When a write holds a `node_finished`
of a node in that set with status `failed` or `timed_out`, the names the
write's after-checkpoint run guard carries are the latest guard's names
plus `failure_held`, sorted: `node_finished` is a checkpoint, so the
write is `[node_finished, (deferral guard), run_guard naming
failure_held]`, exactly the shape of every guarded checkpoint today
(`append_lines`, `event.rs` line 3194 for the deferral guard and line
3207 for the run guard, both keyed on `lines[0]`), and the tracker folds
the new names once the write is in the file. A guard before the finish
would not do: the finish is a checkpoint, so it would settle the unknown
guard for an older apb (`check_unknown_settled`, `event.rs` line 4133)
and would also hide `lines[0]` from both guard rules. Every writer of a node's own finish
goes through `EventLog`, whatever its site (the sequential tail, a batch
member, a batch member refused for a missing approval, an unattended
stop's `close_open`, the batch's `Journal` handle over the same log), and
the supervised and session-supervised modes are no exception (a
session-supervised run resumes autonomously, `run_config.rs` line 138).
The drive sets the hold set once at the top of `drive_inner` from the
definition it executes, and again where a patch replaces that definition
(`scheduler/patch.rs` `apply_patch`). `prepare::run_guard` (used by a
patch, `scheduler/patch.rs` line 300) keeps `failure_held` once any
`run_guard` of the journal named it.

Why it is needed: on 1.0.0 a plain resume of an ended failed run
advances past its last node (`plan_resume`, `AdvancePastFinished`) and
re-derives its edges, and `routed_targets` unions the journaled hops
with that re-derivation. A 1.0.0 binary resuming a run this build held
would take the held edge and run the writing step; resuming a run where
this build routed the failure to a fallback or a handler would run the
held target as well. With the guard it refuses to continue the run and
can still read and stop it.

Crash windows: the guard and the failed finish are one write, so no
journal holds the finish without the guard, except a write torn exactly
at the line boundary after the finish: that is the window every guarded
checkpoint of 1.0.0 already has (its guard follows it in the same
write), and it is accepted here as it is there (review round 4 asked to
close it and the request was rejected; see the review record). The cost
of the window is only that an older apb resuming that one journal routes
that one failure as 1.0.0 always did; this build holds the failure by
its own rule (D1, which reads the journal and not the guard) whether or
not the guard line is present. An older apb that reads any
journal with such a finish refuses to continue it, whether the run then
ended, routed the failure to a handler, or paused later; this build
resumes it as before. The guard is conservative: a node that may hold an
edge but whose failure a `fail_fast` fork or a matching conditional edge
then routes still closes the run to an older apb.

**Alternatives.** *Guard at the routing decision, after the finish.*
Cost: a driver that dies between the finish and the guard leaves a run a
1.0.0 resume carries past the failure (review round 1). *Guard at each
call site of a failed finish.* Cost: the sites are many and spread (review
round 2 found two more), and a new site would be one more place to
forget; the event log already owns "a guard in the same write". *No
guard.* Cost: a downgraded binary repeats the incident on a
resume. *Name `failure_held` from the definition at the start of every
run.* Cost: nearly every playbook has an unconditional edge out of a
node that can fail, so every run of this build would be closed to 1.0.0,
also those that never failed.

### D4: the read surfaces say why the held target did not run

**Decision.** `diagnostics/route.rs` `result_name` writes `failure_held`
for the new check result; `run_outcome/route_explain.rs` gains
`NotRunCode::FailureHeld` (`failure_held`, detail "its source failed,
and an unconditional edge does not carry a failure"), read from the observed routing record
(`execution_fact`, line 468) and from the inference (`infer`, line 557);
the run graph shows the edge as not taken. In `execution_fact` the
recorded check of the edge is read before the policy summary (`policy_to`,
line 442), when that check is `failure_held`, so a held edge whose failure
went to a handler still reads `failure_held`. The routing record is written
by `advance_frontier` (`scheduler/node.rs` line 5861), which a stop
returns before, so the failure tail writes the stopped node's record
(`diagnostics::route::record_decision`) before it stops. A fan-out writes
no record today (`mode_name`, `diagnostics/route.rs` line 158); a
fan-out with a held check is recorded with the new mode `fan_out`, so a
partial fan-out's held target reads an observed `failure_held` too
(`diagnostics.jsonl` is not frozen). `NotRunCode` and `ActionCode` are mirrored to TypeScript
(`ts_contract`), so `web/src/lib/api.gen.ts` and `consts.gen.ts` are
regenerated.

For a journal an older binary wrote, the re-derivation may now say
"held" for an edge the journal shows traversed; every reader takes the
journaled hop first (`routed_targets`, `route_evidence`), so the old run
reads, resumes and reports as journaled.

### D5: the explicit forms, V350, and the registry meanings

**Decision.** Two shapes say "go on after a failure" on purpose, both
valid today:

```yaml
# go on whatever the status
- { from: check, to: write, condition: { type: node_status, node: check, equals: success } }
- { from: check, to: write, condition: { type: node_status, node: check, equals: failure } }
# or: go on, and on a failure go elsewhere
- { from: check, to: write }
- { from: check, to: report_failure, fallback: true }
```

The pair has different route keys, so V34 does not fire
(`validate/graph.rs` `route_key` line 538, the duplicate check line 618)
and V39 is satisfied (both outcomes covered, line 202); `failure` covers
`timed_out` (`StatusEq::Failure`).

New warning **V350**. V341 to V349 are reserved for the secret-params
family (`docs/superpowers/specs/2026-11-20-secret-params-in-run-files-design.md`
D0), so V350 is the next free number and opens a block for this family.
It fires on a `script` node when all hold:

1. the node has at least one outgoing edge, and every one is
   unconditional and not `fallback`;
2. at least one of them leads to a target that is not a `finish` node
   and does not weigh the failure (`graphutil::weighs_failure`);
3. `defaults.on_failure` is `route` (declared or by default).

Message: "a failure of `<node>` stops the run here since apb 1.1: its
unconditional edge to `<target>` does not carry a failure. Declare
`defaults.on_failure: stop` to keep the stop, route the failure with a
`fallback` edge, a `node_status: failure` edge or a handler in
`defaults.on_failure`, or declare a pair of `node_status` edges
(`success` and `failure`) to `<target>` to go on whatever the script
prints." The function is `check_failure_gates` in `validate/graph.rs`,
called from `validate()` right after `check_conditions`
(`validate/mod.rs` line 477), inside `if r.is_valid()`.

A `finish` target is not counted: the run ended failed there before as
well, now with the script's output as the reason. Only `script` nodes:
an agent step that fails has already spent its retries and its failure
is rarely the point of the graph, while a script drawn before a writer
is the gate the incident lost; a warning on every agent chain would be
read nowhere.

F7: the meanings of V39 and V40 in `CODES` become "conditional edges off
a non-condition node cover only one of success and failure and declare
no fallback" and "a condition on a non-condition node references a node
that cannot execute before it".

**Alternatives.** *An error.* Cost: a definition that validates on 1.0
must keep its errors on every 1.x (`docs/COMPATIBILITY.md` item 1).
*A warning on every node kind.* Cost: noise on nearly every playbook.

### D6: the driving agent is told, and expected, to repair

**Decision.**

1. **The failed node of a run** (`RunView::failed_node`, beside
   `failure_reason`, `crates/apb-engine/src/run_view.rs` line 902): for
   a run that ended `failed`, the `node` of the latest `run_error` that
   names one whose latest `node_finished` is `failed` or `timed_out`;
   `None` otherwise (a goal check, a drive error).
2. **The `repair` object** (`RunView::repair(run_dir)`, a new
   `RepairView` struct with `Serialize` in `run_view.rs`): for every run
   that ended `failed`, `{ node, status, output, output_clipped,
   fed_by, playbook_id, playbook_version, scope, params, patchable,
   why_not }`. `node` and `status` are null when no failed node is
   named; `fed_by` lists the sources of the latest `edge_traversed`
   events into the failed node (the steps whose output it received);
   `params` is the run's `run.yaml` params (`run_config::read_run_config`)
   through `apb_core::run_params::redacted` with the definition's
   declared secret params, so a sensitive value reads `[redacted]`; `output` is the
   node's latest output clipped to its last `REPAIR_OUTPUT_MAX_BYTES`
   (4096) by `run_wait::clip_tail`; the id and version come from the fold
   `scheduler::run_playbook_ref` makes (`scheduler/run_ref.rs` line 29:
   `run_started`, then the latest `run_migrated`, so a patched run names
   the version it executed); `scope` is `project` or `global` from
   `run_origin::origin_of_events` (`Unreadable` gives `project` with
   `patchable: false`); `patchable` is true only for a project run;
   `why_not` for a global run reads "a global playbook cannot be updated
   by this apb version; rerun or resume it, or ask the person to change
   it", and for an id with the reserved prefix `apb-` "the playbook
   ships with apb: a defect in it is an apb defect, report it (see
   docs/FEEDBACK-LOOP.md) instead of patching it". A run that read
   external data (`external_data::is_flagged`) is not patchable whatever
   its scope, and that reason comes first: "the run read external data,
   and a run that read external data does not steer a playbook change;
   rerun or resume it, or ask the person to change the playbook". A run
   that ended `succeeded` or `aborted` has none. Every surface passes it
   through the run redaction it already applies to its answer.
3. **Repair actions.** `verdict::finished` adds, for a run with a
   `repair` object, before the send resolutions and `read_report`:
   They form a new `Kind::Repair` of `verdict.rs`, ordered after
   `Kind::Intent` and before `Kind::Report`: a send nobody knows went out
   is settled first, since a rerun before it may send again; with no open
   send the first repair action is the primary one.
   - `patch_playbook` (new `ActionCode::PatchPlaybook`), only when
     `patchable`: tool `playbook_update`, args `id` given and `yaml`
     supplied (hint "the corrected definition: read the current one with
     playbook_get detail full, change what failed at `<node>`"),
     principals host and person, reason "patch the playbook `<id>`:
     read it with playbook_get, change what failed at `<node>`, write a
     new version with playbook_update";
   - `rerun_from_run` (new `ActionCode::RerunFromRun`): tool
     `playbook_run`, args `id`, `scope` and `continued_from` given,
     `params` supplied and optional (hint "the params of this run are in
     repair.params; give the redacted ones again; a param left out takes
     its remembered value or default, and a required one without either
     is refused param_needs_value"), principals host and person, reason
     "start the playbook again as a new run linked to this one";
   - `resume_run` with a new given argument `from_node`, the failed node,
     only when one is named, principals host, operator and person,
     reason "re-run `<node>` in the run's own definition (or a step of
     repair.fed_by, whose output it checked, with run_resume from_node)".
   `tools/actions.rs`: `tool_of` maps the two new codes; `known_arguments`
   adds `run_id` to every action that is not a supervisor's (line 180)
   and must leave it out for `patch_playbook` and `rerun_from_run`, whose
   tools take no `run_id` (`continued_from` carries the run id). The
   two codes never insert `run_id` and their rendered calls are tested
   against the tools' argument schemas. `command.rs` renders
   `rerun_from_run` as `apb run <id> --scope <scope> --continued-from
   <run>` and `resume_run` with `from_node` as `apb resume <run>
   --from-node <node>`; `patch_playbook` has no command (the CLI has no
   update until `playbook-scope`), and the CLI's action lines
   (`crates/apb-cli/src/actions.rs` `lines`, line 34, which labels every
   commandless action as the supervisor's) print for it "(MCP
   playbook_update, or the dashboard's editor)" instead. The dashboard:
   the run detail (`crates/apb-server/src/routes/runs.rs` `RunDetail`,
   line 27) gains `repair`, redacted as its other fields are, the run
   page shows it, and the next-actions panel gives `patch_playbook` a
   link to the editor (`#/edit/<workspace>/<id>`) where it would say "No
   command line came with this action".
4. **`next` and `instruction`.** `next` is already the primary action's
   reason, so a failed run's `next` becomes the first repair action's
   reason when no send is open. For `WaitReason::Finished` with status `failed`, the
   `instruction` is the duty text; "done: the run is over; call
   run_report only if you need the details" stays for any other end.
5. **The duty text**, `driver_repair_contract!()` and
   `DRIVER_REPAIR_CONTRACT` beside `host_task_contract!` in
   `host_task.rs`:
   > When a run you drive ends failed, repairing it is your job: read
   > repair and failure_reason, find the cause from the node's output,
   > then patch the playbook with playbook_update and run it again with
   > continued_from, or re-run the node (or a step of repair.fed_by) with
   > run_resume from_node when the definition need not change. When the
   > cause is in apb itself, report it as docs/FEEDBACK-LOOP.md says.
   > Ask the person only for decisions that are theirs: trust of a
   > changed script, consent, a budget.
   It is concatenated into the descriptions of `run_wait`, `run_status`,
   `run_report`, `run_resume`, `playbook_run` and `playbook_update`
   (`crates/apb-mcp/src/server/run.rs`, `server/playbook.rs`); tool
   descriptions are not frozen (`freeze_tests.rs` `NEVER_RESTRICTS`).
   `apb wait` prints it after the next actions when the run ended
   failed. The standing block
   (`crates/apb-cli/assets/playbook-instructions.md`) gains a third duty
   paragraph with the same instruction in its own words ("Two duties"
   becomes "Three duties"); a project that has the block keeps its old
   text until the block is removed and written again. `docs/HOWTO-authoring.md`,
   served by `playbook_howto`, gains a section "Repairing a failed run".
6. **TIER0 is unchanged.** It is 1948 bytes under a 1950 byte cap and
   pinned (`instructions.rs` lines 8 and 76).

**Alternatives.**
- *Rewrite TIER0.* Cost: about 150 bytes taken from the discovery and
  save rules, the pin moves, and a host may cut the tail.
- *Open the supervisor tools to the session that started the run.*
  Cost: an ended autonomous run cannot be parked; the supervisor
  controls are consumed by a parked drive; a token widens who may abort
  a run.
- *A new `run_repair` tool.* Cost: a new surface for what `next_actions`
  already renders on MCP, the CLI and the dashboard.
- *A repair object only for a failed node.* Cost: a run that failed its
  goal check is a failing playbook too; the driver would again read
  "done".

**Why this one.** It reuses the two mechanisms every surface already
renders, puts the duty where a host reads it next to the result it is
about, and the standing block reaches agents whose host defers the tool
descriptions.

### D7: a host task names the failures before it

**Decision.** `PendingHostTask` gains `failed_before: Vec<FailedBefore>`
(`{ node, status }`, `skip_serializing_if` empty) and
`failure_note: Option<String>`. `pending_task` (`host_task.rs` line 510)
fills them from the events it already has: every node, other than the
task's own, whose latest `node_finished` before the task's
`host_task_requested` is `failed` or `timed_out`. No output text: a
host task is handed to the executor unredacted (`tools/mod.rs`
`redacted_with` keeps the host tasks it delivers) and `apb tasks` prints
it as it is, so a failed node's output there could carry a secret; the
driver reads the output through `run_status`, which redacts.
`failure_note`, set when the list is not
empty, is a fixed sentence: "Earlier nodes of this run failed
(failed_before), and the run went on because the playbook routes those
failures. Do the task as asked and do not report a failed node as
passed." Under
D1 and D2 a failure no edge handles ends the run at once, so a host task
never runs in a run already bound to fail by a held failure; `run_wait`
then returns the run's end and its `repair`.

The list reaches the driver through `run_wait` and `run_status`
(`pending_tasks`), `apb tasks <run>` and `--full` (one line per entry),
and the dashboard through the regenerated `api.gen.ts`.

**Alternatives.** *A `run_ends_failed` flag from `unhandled_failure`.*
Cost: while a target that weighs the failure is still running,
`unhandled_failure` reports the failure as unhandled, so the flag would
tell the driver a run is lost when it is not.

### D8: supervisors stay what they are

**Decision.** The supervisor tools stay bound to a supervisor token;
`supervise: "self"` with `scope: global`, `apb run --supervise --scope
global` and a patch of a global run stay refused. `supervise_self_global_unsupported`
gains `detail`: "start it without supervision; when a run fails,
run_wait returns repair with the next actions". The CLI's refusal line
and the sentence of `patch_global_unsupported` say the same. A failed
autonomous run is repaired by a new run or a resume, neither of which
needs a park.

**Alternatives.** *Supervision of global runs.* Cost: the patch paths
read and write the project registry and the project's candidate line;
not needed for the contract.

### D9: release and compatibility

**Decision.** A minor release, 1.1.0: a documented routing behaviour
changes and a new guard name makes 1.0.0 refuse to continue a run this
build held. Against `docs/COMPATIBILITY.md`:

1. Schema: no field changes. A definition that validates on 1.0 keeps
   its errors; V350 is a warning ("Warnings may come and go").
2. Journal: no event type or field is added or changed. The guard name
   `failure_held` is carried by the existing `run_guard` event; a binary
   that does not know it reads that guard as an unknown event after the
   last checkpoint and refuses to continue the run, while it can read
   and stop it (`event/run_guard.rs` `newer_feature`). That is the
   guard mechanism's purpose, not a break of the journal promise.
3. MCP: no tool, argument or refusal code changes; `repair`,
   `failed_before`, `failure_note` and the `from_node` argument of an
   action are additive keys; `patch_playbook`, `rerun_from_run` and
   `guard failure_held` join `machine-codes-1.0.txt` through the writer.
4. Validator: V350 joins `validator-codes.txt` with a witness; V39 and
   V40 keep their code and severity, only the registry's description
   changes.
5. Not covered and changed: how the engine routes a failed node. The
   change adds that to "Not covered" in `docs/COMPATIBILITY.md` and the
   release notes lead with it.

No frozen fixture is rewritten; the freezes gain entries through their
writers.

What an older apb does with a journal this build wrote: one with a held
failure carries the guard and is refused for continuing; one without
(no failed node, or a failure routed by a conditional edge only) reads
and resumes as before. What this build does with a journal an older apb
wrote: the frontier is rebuilt from the journaled hops
(`routed_targets`), the hold is not applied to an execution an older
binary routed (D1), so a carried failure is resumed as journaled and the
end-of-run check still fails the run at a success finish.

Existing playbooks: a run that carried a failure along an unconditional
edge ended `failed` before as well, unless a later edge read the failed
node, which D1 keeps carrying. What changes is that no later node runs
on the failed input, a named handler now receives such a failure, a
parallel branch no longer outlives a failure, and the reason is the
node's own output. V350 points at the shape where a script gate is
involved; the HOWTO and the release notes describe the rest, naming the
node kinds whose failure an author declares: a list node with
`on_needs_look: fail` or a `stop_when` early stop, a wait that times
out, a child playbook that ends failed.

## Risks and their tests

- A failed node with unconditional edges into an explicit join and into
  an ordinary node: only the join edge is taken, the guard is written
  (`unhandled_failure_test.rs`).
- A `fail_fast` fork: `fork::detect` runs before the routing and takes
  the failure as before (`fork_failure_test.rs`).
- A refused join under `require: all_succeeded` keeps its own stop
  (`scheduler.rs` line 4112); existing tests.
- A resume of a run 1.0.0 carried past a failed node resumes as
  journaled (`resume_test.rs`, a hand-written 1.0.0 journal).
- The released binaries refuse to continue a held run and can stop it
  (`journal_corpus_test.rs`, skipped locally without the binaries).
- A patch of a run whose guard names `failure_held` keeps the name
  (`run_guard_test.rs`).

## What is left after this change

- `playbook-scope`: scope on the playbook tools, an update of a global
  playbook, scripts in an update, the CLI's `apb update`, and the
  patch action of a global run.
- Supervision and supervisor patches of a global run.
- An edit control for a global playbook in the dashboard.
- A TIER0 sentence, should the host cap be measured higher.

## Review record

Independent design review (Codex), round 1, 6 blocking and 6 major
findings:

1. Blocking, D3 crash window: a driver that dies between the failed
   finish and the routing-time guard leaves a run 1.0.0 carries past the
   failure. Fixed: the guard is written before the failed node's own
   finish at every finish site, from the static `may_hold`.
2. Blocking, D6: `known_arguments` adds `run_id` to every action that is
   not a supervisor's, and `playbook_update` and `playbook_run` take
   none. Fixed: left out for the two codes, with a schema test.
3. Blocking, D6: the primary order is the `Kind` order, so "before the
   send resolutions" was not enforceable. Fixed with a reason the
   reviewer did not propose: `Kind::Repair` goes after `Kind::Intent`,
   since a rerun before an unknown send is settled may send again; with
   no open send the repair is primary. The spec says so.
4. Blocking, tasks: the action-code list of the source scanner and
   `DOCUMENTED_VARIANTS` are separate tables. Fixed in tasks 5.5, 5.8
   and 6.4; the guard line is generated from `GuardedFeature::ALL`.
5. Blocking, `playbook-scope` D3: the written files come from
   `imported_scripts`, not from the provenance. Fixed there.
6. Blocking, `playbook-scope` D3: the tree checks of an import include
   case-folded collisions and a file where a directory is needed. Fixed
   there; `import_scripts` runs over the same check.
7. Major, D7: a host task is delivered unredacted, so an earlier node's
   output in `failed_before` could carry a secret. Fixed: `failed_before`
   carries node and status only.
8. Major, D6: the CLI labels every commandless action as the
   supervisor's. Fixed: `patch_playbook` prints the MCP tool and the
   dashboard editor.
9. Major, D6: a fresh start reuses remembered input only when it was
   remembered. Fixed: `repair.params` holds the run's params with the
   sensitive ones redacted, and the hint says to give those again.
10. Major, D6: a `from_node` choice among incoming sources could name one
    that never delivered. Fixed: `from_node` is the failed node, given;
    `repair.fed_by` names the latest inputs for a driver that wants to
    re-run one of them.
11. Major, D2: a handler already queued gets no policy hop. Rejected as
    a change: that is today's behaviour, the queued handler runs, and an
    extra hop would change the journal of runs this change does not
    otherwise touch; the spec now says "when the handler is not already
    queued, as before".
12. Major, D6: the CLI command renderer prints a placeholder for a
    choice without a chosen value. Fixed by item 10: `from_node` is a
    given argument, so the command runs as printed.

Round 2, 6 blocking and 3 major findings (the D3 guard drew findings a
second time, so it was narrowed onto the event log's own guard writing,
the brief's rule for a mechanism that draws major findings twice):

1. Blocking, D3: an unattended stop's `close_open` is a fourth site of a
   failed finish. Fixed by moving the guard into `EventLog` itself: every
   failed finish of a node in the hold set gets the guard in the same
   write, whatever its call site.
2. Blocking, D3: a session-supervised run resumes autonomously, so
   suppressing the guard in supervised mode left a hole. Fixed: the log's
   rule has no mode condition.
3. Blocking, D4: `record_decision` writes nothing for a fan-out, so a
   partial fan-out's held target would read `routed_elsewhere`. Fixed: a
   fan-out with a held check is recorded as `fan_out`.
4. Blocking, `playbook-scope` D3: an import entry path is relative to
   `scripts/`. Fixed there (the entry `check.sh`).
5. Blocking, `playbook-scope` D3: an empty list has nothing a digest
   approval covers. Fixed there: it follows the save's trust rule.
6. Blocking, `playbook-scope`: `apb list --scope all` had no design.
   Fixed there by dropping `all`.
7. Major, D6: the dashboard's run detail had no `repair` and a
   commandless patch action read "No command line came with this
   action". Fixed: `RunDetail.repair`, the run page shows it, the panel
   links the editor.
8. Major, D7: the note claimed every earlier failure was routed to this
   task. Fixed: it says the run went on because the playbook routes those
   failures.
9. Major, task 3.6: CI's released-binary corpus has no `v1.0.0`. Fixed:
   the tag joins `OLD_APB_TAGS` and the test asserts the stable binary.

Round 3, the last round the brief allows, 5 blocking and 1 major
finding. Each is addressed in the text below and in the tasks; none of
these fixes was reviewed again:

1. Blocking, D3: `node_finished` is a checkpoint, so a guard written
   before it is settled for an older apb, and putting it first hides
   `lines[0]` from both guard rules. Fixed: the guard goes after the
   finish in the same write, as every guarded checkpoint's does; a write
   torn exactly at that line boundary is the window every guarded
   checkpoint of 1.0.0 already has, accepted as there.
2. Blocking, D1 and D9: a 1.0.0 journal with a carried hop and a
   `fallback` edge would resume both targets, since `routed_targets`
   unions the journaled hop with the new derivation. Fixed: an execution
   whose latest run has a journaled hop along an edge the rule would
   hold is an older binary's decision, and the hold is not applied to
   it; a test over that journal shape.
3. Blocking, task 5.2: the version must come from the active-version
   fold (`run_migrated`), not `run_started`. Fixed, with a test after a
   patch.
4. Blocking, `playbook-scope` D3: `created_by: import` and a
   `bundle_digest` over an update would change what the sidecar's import
   fields mean. Open in `playbook-scope`: its D3 must define provenance
   of its own for a script update (for example an optional field that
   `approval::pending_import` also reads, with `created_by: user`)
   before that change is implemented.
5. Blocking, `playbook-scope` D4: the dashboard's editor link opens the
   project copy. Fixed: the link stays for a project action; a global
   action shows its CLI line.
6. Major, D4: `execution_fact` returns the `policy_to` summary before
   the recorded check. Fixed: a recorded `failure_held` check is read
   first, with a test.

Round 4, the Codex answer, 1 blocking and 2 major findings that this
record covers (others are in the tasks and the other change):

1. Blocking, D3, the write torn between the failed `node_finished` and
   the `failure_held` guard line: rejected, the design stays. Reasons:
   the window is one write cut exactly at a line boundary, with an older
   apb then asked to resume that run; every guarded checkpoint since
   1.0.0 has the same window (its guard also follows it) and accepts it
   on the same terms; and the consequence is only the 1.0.0 routing of
   that one failure, the behaviour every run had before this change. It
   is not data loss and not a wrong action of this build: the hold is
   decided by D1's routing rule over the journal, which does not read
   the guard, so this build holds the failure with or without the guard
   line. Closing the window would need the guard before the finish, which
   D3 shows settles the unknown guard for an older apb.
2. Major, task 3.6b could not pass as written (it cut before the guard
   and asserted the guard). Fixed in the tasks: one cut right after
   `node_finished` and one after the guard line, with a test name that no
   longer says the guard precedes the finish.
3. Major, task 5.11 gave the editor link to every `patch_playbook`
   action. Fixed: the link is for a project run's action only, as D6
   says (`patchable` is true only for a project run), and
   `playbook-scope` task 5.2 carries the panel change.
