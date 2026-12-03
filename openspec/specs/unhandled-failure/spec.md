# unhandled-failure Specification

## Purpose

A failure stops at the node that failed: an unconditional edge does not carry a failure unless its target weighs it, the rest of the routing falls through as before, a failure nothing takes ends the run at the node with its own output as the reason, a run guard keeps an older apb from carrying a held failure, an older journal resumes as journaled, and the validator warns where a script gate's failure now stops the run.

## Requirements

### Requirement: An unconditional edge does not carry a failure
When the latest execution of a node ended `failed` or `timed_out`, apb SHALL NOT select an unconditional outgoing edge of that node (no `condition`, not `fallback`) unless its target weighs the failure: the target has at least two incoming edges one of which declares `join`, or an outgoing edge of the target has a condition that reads the failed node (`node_status`, `output_match`, `output_field` or `no_new_items` naming it).

#### Scenario: A failed script gate before a writing step
- **WHEN** a run has `check` (type `script`) with one unconditional edge to `write` (an `agent_task` that writes to an external system) and `check` exits non-zero
- **THEN** no `edge_traversed` from `check` to `write` is journaled, `write` has no `node_started`, and the run ends `failed`

#### Scenario: An explicit join still receives the failure
- **WHEN** a failed node has an unconditional edge into a node whose incoming edges declare `join: all`
- **THEN** the edge is traversed and the join weighs the delivered failure as before

#### Scenario: A target that routes on the failure still receives it
- **WHEN** `build` (type `script`) has an unconditional edge to `check` whose outgoing edges route on `node_status: build` `success` and `failure`, and `build` fails
- **THEN** the edge `build -> check` is traversed and `check` routes the failure

#### Scenario: A timed-out node
- **WHEN** a node ends `timed_out` with only an unconditional edge to a node that does not weigh it
- **THEN** that edge is not traversed

#### Scenario: Only the weighing edges of a fan-out are taken
- **WHEN** a failed node has unconditional edges to an explicit `join: all` node and to an ordinary node
- **THEN** only the edge into the join is traversed

### Requirement: The rest of the routing rule is unchanged
After the held edges, the selection SHALL fall through to the conditional edges in declaration order and then to the first available `fallback` edge. Conditional edges, `fallback` edges and a fork's branch-failure policy SHALL keep their behaviour. The rule SHALL be the one routing rule the drive, the batch tail, a resume and every read surface share. A run that parks on a failure for its supervisor SHALL park before any routing, as before.

#### Scenario: A fallback edge catches the failure
- **WHEN** a node that ends failed has one unconditional edge to `write` and one `fallback: true` edge to `report_failure`
- **THEN** the edge to `report_failure` is traversed and `write` does not run

#### Scenario: A supervised run parks
- **WHEN** a node ends failed in a run started with `supervise: "self"`
- **THEN** the run raises a wake and waits for the supervisor, and no edge out of the node is taken

### Requirement: A failure no edge takes stops the run at the node
When a node ends `failed` or `timed_out`, no outgoing edge is selected, no `fail_fast` fork took the failure and no handler applies (`defaults.on_failure` is `route`, the default, or `stop`, or the failed node is the handler), apb SHALL end the run failed at once, in the sequential drive and in a batch, also with other branches queued: queued heads journaled cancelled, then `run_error` naming the node with the first line of its output as `reason`, then `run_finished` `failed`.

#### Scenario: The default policy stops at the node
- **WHEN** `defaults.on_failure` is not declared and a node ends failed with no edge selected
- **THEN** the journal holds `run_error` with `node` set to the failed node and the first line of its output as `reason`, followed by `run_finished` with outcome `failed`

#### Scenario: A sibling branch does not outlive the failure
- **WHEN** one member of a concurrent batch ends failed with no edge selected while another branch head is queued
- **THEN** the run ends failed naming the failed member, the queued head is journaled cancelled and the run never reaches a finish

#### Scenario: The handler itself fails
- **WHEN** `defaults.on_failure` names `rescue` and `rescue` ends failed with no edge selected
- **THEN** the run ends failed at `rescue` with its output as the reason, and `rescue` ran once

#### Scenario: A succeeded dead end keeps its reason
- **WHEN** a node ends succeeded and no edge is selected and no branch is queued
- **THEN** the run ends failed with the dead-end reason naming its status, as before

#### Scenario: A crash before the stop
- **WHEN** a driver died after the failed node's `node_finished` and before its stop, and the run is resumed without `from_node`
- **THEN** the resume is refused with nothing journaled, as a resume with no successor is today, and a resume with `from_node` re-runs that node

#### Scenario: A sibling resumed past a failure nothing took
- **WHEN** a batch member's failed finish is journaled with nothing after it that took the failure (the driver died, or a pause landed, before the batch tail) and the run is resumed without `from_node`, whichever node the resume plan starts from (an interrupted sibling, the last finished node, which is the failed member itself when it ended last beside two or more interrupted siblings, or a successor a sibling's edge queues, the failed member again included)
- **THEN** before anything runs, the run ends failed at the failed member as the batch tail would have ended it, or a named handler receives the failure as a journaled policy hop and runs before the queued heads; the failed member does not run again and is not journaled cancelled; a resume with `from_node` is a person's move and owes nothing, so `from_node` naming the failed member re-runs it

### Requirement: A named handler still receives the failure
When a node other than the handler ends `failed` or `timed_out`, no outgoing edge is selected and no `fail_fast` fork took the failure, while `defaults.on_failure` names a handler, apb SHALL route the failure to the handler as a journaled policy hop when the handler is not already queued, as before.

#### Scenario: A named handler receives the failure
- **WHEN** `defaults.on_failure` names `rescue` and a node other than `rescue` ends failed with no edge selected
- **THEN** a policy hop to `rescue` is journaled and `rescue` runs

### Requirement: An older apb does not carry a held failure
When a `node_finished` with status `failed` or `timed_out` is journaled for a node that has an unconditional outgoing edge whose target does not weigh the failure, in any run mode, apb SHALL write after it, in the same write, a `run_guard` naming `failure_held` together with every feature the latest guard names. A later guard written for the run (a patch) SHALL keep `failure_held`. `guarded_features` of a definition SHALL never name it.

#### Scenario: An older apb is asked to resume the run
- **WHEN** a run this build stopped at a held gate is resumed by an apb that does not know `failure_held`
- **THEN** that binary refuses to continue the run as written by a newer apb, can still stop it, and no node after the gate runs

#### Scenario: The guard follows the failed finish
- **WHEN** a node with an unconditional edge to a node that does not weigh the failure ends failed
- **THEN** the guard naming `failure_held` follows that node's `node_finished` in the same write

#### Scenario: A crash right after the failed finish
- **WHEN** the driver died after that `node_finished` and an apb that does not know `failure_held` resumes the run
- **THEN** it refuses to continue the run

#### Scenario: A session-supervised run
- **WHEN** such a node fails in a run started with `supervise: "self"`
- **THEN** the guard follows its `node_finished` as in an autonomous run

#### Scenario: A node that cannot hold an edge
- **WHEN** a run fails at a node whose outgoing edges are all conditional and none matched
- **THEN** no `run_guard` naming `failure_held` is journaled

#### Scenario: Existing guard names are kept
- **WHEN** a run whose latest guard names `deadline` holds a failure
- **THEN** the new guard names `deadline` and `failure_held`

### Requirement: A run says why the node after a held failure did not run
For an edge the routing of a failed node held, the routing record SHALL mark the edge `failure_held`, the run's "why it did not run" SHALL report the code `failure_held` for its target, and the run graph SHALL show the edge as not taken.

#### Scenario: The run graph of a held gate
- **WHEN** a person opens the run graph of a run whose failed `check` held its edge to `write`
- **THEN** the edge `check -> write` is shown as not taken and `write` as not run with `failure_held`

### Requirement: An older journal still reads and resumes as journaled
A run whose journal, written by an earlier 1.x, records a traversal out of a failed node SHALL resume, stop and report as before: the frontier SHALL be rebuilt from the journaled hops, a past decision SHALL NOT be re-routed, and the end-of-run check that fails a run reaching a success finish over a carried failure SHALL stay.

#### Scenario: Resuming a carried failure
- **WHEN** a run an earlier binary carried from a failed node into a node that waits for a review is resumed by this build
- **THEN** the waiting node runs as the journal says and the run ends as the end-of-run check decides

#### Scenario: A carried failure beside a fallback edge
- **WHEN** an earlier binary carried a failed node along its unconditional edge to `a`, the node also has a `fallback` edge to `b`, and this build resumes the run before `a` started
- **THEN** `a` runs and `b` does not

#### Scenario: A carried failure still fails the run
- **WHEN** such a run reaches a `finish` with `outcome: success`
- **THEN** it ends failed with a `run_error` naming the failed node

### Requirement: The validator warns where a script's failure now stops the run
`apb validate` and `playbook_validate` SHALL report V350 as a warning on a `script` node whose outgoing edges are at least one, all unconditional and none `fallback`, at least one of which leads to a target that is not a `finish` node and does not weigh the failure, while `defaults.on_failure` is `route`. The rule SHALL NOT run on a definition that already has an error.

#### Scenario: A script gate with one unconditional edge
- **WHEN** a playbook has `check` (type `script`) with one unconditional edge to `write` and no `defaults.on_failure`
- **THEN** validation reports V350 as a warning on `check`, naming `write`

#### Scenario: An explicit stop
- **WHEN** the same playbook declares `defaults.on_failure: stop`
- **THEN** V350 is not reported

#### Scenario: A named handler
- **WHEN** `defaults.on_failure` names a node
- **THEN** V350 is not reported

#### Scenario: A fallback edge
- **WHEN** `check` also has a `fallback: true` edge
- **THEN** V350 is not reported

#### Scenario: A script that feeds a target routing on it
- **WHEN** the script's only edge leads into a node whose outgoing edges route on the script's status
- **THEN** V350 is not reported

#### Scenario: A script before the finish
- **WHEN** the script's only edge leads into a `finish` node
- **THEN** V350 is not reported

#### Scenario: An invalid definition
- **WHEN** the definition has an error
- **THEN** V350 is not among the issues of that validation

### Requirement: The V350 message names the ways out
The V350 message SHALL name the node and the target and SHALL name the ways out: `defaults.on_failure: stop` to keep the stop; a `fallback` edge, a `node_status: failure` edge or a handler to route the failure; a pair of `node_status` edges to the same target to go on whatever the script prints.

#### Scenario: The message of a gate
- **WHEN** V350 is reported on `check` with the target `write`
- **THEN** its message names `check`, `write`, `defaults.on_failure: stop`, a `fallback` edge and the pair of `node_status` edges

### Requirement: A pair of status edges says go on whatever the status
Two edges from one node to the same target, one with `condition: { type: node_status, node: <node>, equals: success }` and one with `equals: failure`, SHALL validate without V34, V39 and V350, and the run SHALL take the `failure` edge for `failed` and `timed_out` and the `success` edge for `succeeded`.

#### Scenario: The run goes on after a failure on purpose
- **WHEN** `check` ends failed and has the pair of edges to `write`
- **THEN** the `failure` edge is traversed and `write` runs
