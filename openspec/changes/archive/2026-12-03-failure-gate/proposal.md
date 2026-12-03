# Proposal: failure-gate

## Why

By apb's own terms the agent that drives a playbook run watches for
problems, fixes the playbook and starts it again, or continues the
current run when that is possible; a failure apb causes gets an apb patch
that covers every problem found.

An incident shows every link of that chain missing. A playbook had a
`script` node acting as a gate: it validated the previous node's output.
Out of it ran one unconditional edge to an agent step that writes to an
external system. The gate failed. The engine took the unconditional edge
anyway (the documented rule: an unconditional edge is taken whatever the
node's status), the writing step and a report ran, and only at the end
did the run end `failed`, with `run_error` "node `<gate>` failed and no
route handled the failure: it went on along an unconditional edge". The
run was driven in host mode by an external agent. Nothing it read said
that an earlier node had failed, so it took the next host task as a sign
that the gate had passed; when the run ended, `run_wait` answered "done:
the run is over" and offered only the report. Nobody repaired anything,
and `apb validate` answers `OK` for the shape.

On main (apb 1.0.0) the causes are:

1. **The engine** carries a failure along an unconditional edge
   (`crates/apb-engine/src/parallel.rs` `evaluate_route`: the available
   unconditional edges are returned before any condition is read) and
   fails the run only when it reaches a success finish
   (`parallel::unhandled_failure`), after every later node ran. Under the
   default policy a failed node no edge takes ends only its own branch
   while other branches are queued, and such a run can end `succeeded`.
2. **The validator** has no code for a gate whose failure nothing reads.
3. **The driving agent** is not told. `run_wait` on a failed run answers
   "done: the run is over"; the only next action of an ended run is
   `read_report`; a host task carries no word on an earlier failure; no
   tool description, no standing instruction and no howto section says a
   failed run is the driver's to repair; the repair paths every driver
   has (`playbook_update`, `playbook_run` with `continued_from`,
   `run_resume` with `from_node`) are named nowhere a driver reads.

## What changes

1. **A failure stops at the node** (capability `unhandled-failure`,
   new). The routing rule no longer selects an unconditional edge out of
   a node whose latest execution ended `failed` or `timed_out`, unless
   its target weighs the failure (an explicit join, or a target whose own
   edges route on the failed node). Conditional and `fallback` edges are
   consulted as always. With nothing selected, a named handler in
   `defaults.on_failure` receives the failure as before; otherwise the
   run ends failed at the node with its output as the reason, also when
   other branches are queued (`route`, the default, now stops like
   `stop`). The held edge is reported as `failure_held` in the routing
   record, the run graph and "why it did not run", and the run carries
   the run guard `failure_held`, so an older apb refuses to continue it
   instead of taking the held edge.
2. **The explicit forms and a migration warning.** A playbook that wants
   a node to go on whatever its status writes a pair of `node_status`
   edges (`success`, `failure`) to the same target; one that wants "go
   on, or on a failure go elsewhere" adds a `fallback` edge beside the
   unconditional one. Both validate today. New warning V350 on a
   `script` node whose failure, since this change, stops the run where
   it used to go on; its message names the ways out. The registry's
   meanings of V39 and V40 are corrected to what the validator emits.
3. **The driver repairs** (capability `driver-repair`, new). A failed
   run answers with a `repair` object (the failed node, its status and
   output, the playbook id, version and scope, whether the driver can
   patch it and why not) on `run_wait`, `run_status` and `run_report`.
   `next_actions` gains `patch_playbook` (project runs) and
   `rerun_from_run`, and `resume_run` gains a `from_node` choice; the
   `next` line of a failed run is the repair, its `instruction` the duty.
   One duty text, beside the host task contract, is carried by six tool
   descriptions, printed by `apb wait`, stated in the standing block
   `apb init` writes and in the authoring howto. A pending host task
   names the earlier nodes that failed. TIER0 stays byte-identical.
4. **Supervisors unchanged.** The supervisor tools stay bound to a
   supervisor token; the refusals of supervising or patching a global
   run say what to do instead.

## Impact

- **Existing playbooks.** A run that carried a failure along an
  unconditional edge ended `failed` before as well, unless a later edge
  read the failed node, which still works one hop deep. What changes:
  no later node runs on the failed input, a named handler now receives
  such a failure, a parallel branch no longer outlives a failure, and
  the reason is the failed node's own output. V350 points at the shape
  where a script gate is involved. The schema is untouched.
- **Journals and resumes.** No event type or field changes. A journal an
  earlier binary wrote resumes as journaled. A run where this build held
  an edge carries the guard name `failure_held`, so apb 1.0.0 refuses to
  continue it and can still read and stop it.
- **Agents and hosts.** `run_wait`, `run_status` and `run_report` of a
  failed run gain `repair`; the `next` line of a failed run changes from
  "done" to the repair; two next-action codes and an action argument are
  added; a host task gains `failed_before` and `failure_note`. Tool
  descriptions and the standing block change; TIER0 and the host task
  contract do not.
- **Release.** A minor release, 1.1.0. No frozen fixture is rewritten;
  the freezes gain entries (V350, the guard name, two action codes,
  three result variants).
- **Size.** About 65 changed files.

## Out of scope (moved, nothing dropped)

The scope and update findings of the same incident are the change
`playbook-scope` (`openspec/changes/playbook-scope/`): an explicit
`scope` on `playbook_get`, `playbook_update`, `playbook_list` and
`playbook_validate`, a new version of a global playbook written by an
update, `apb update` and `--scope` on `apb list`, `apb validate` and
`apb export`, scripts in an update, and the `patch_playbook` action of a
global run. Until it lands, the repair of a global run offers the rerun
and the resume but not the patch, and says why.

Not in either change: supervision and supervisor patches of a global run
(the refusals stay and name the other path), an edit control for a
global playbook in the dashboard, a TIER0 rewrite (its byte cap is
pinned), and the content of any user's playbook.
