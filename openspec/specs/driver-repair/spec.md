# driver-repair Specification

## Purpose

When a run ends failed, the agent that drives it is told so and is expected to repair it: the run surfaces return a repair object naming the failed node, its output tail, the playbook and whether it can be patched; the next actions lead with patching the playbook, rerunning it linked to the failed run and re-running the failed node; one duty text is carried where the driver reads; and a host task names the failures the playbook routed to it.

## Requirements

### Requirement: A failed run returns a repair object
When a run ended `failed`, `run_wait`, `run_status` and `run_report` SHALL return a `repair` object, passed through the run redaction the surface applies to its answer. A run that ended `succeeded` or `aborted` SHALL NOT return one.

#### Scenario: A run stopped at a failed gate
- **WHEN** the driving agent calls `run_wait` on a run whose `check` node failed and ended the run
- **THEN** the answer holds `repair` with `node: check`, `status: failed`, the tail of its output and the run's playbook id and version

#### Scenario: A run that failed its goal check
- **WHEN** a run ends failed on its goal check with every node succeeded
- **THEN** `repair` is present with `node` null

#### Scenario: A succeeded run
- **WHEN** the run ended `succeeded`
- **THEN** the answer has no `repair` member and `next` reads "done: the run is over; call run_report only if you need the details"

#### Scenario: A secret in the output
- **WHEN** the failed node's output contains a value the run redacts
- **THEN** `repair.output` carries the redacted text

### Requirement: What the repair object holds
`repair` SHALL hold `node` and `status` (the node named by the latest `run_error` whose latest execution ended `failed` or `timed_out`, both null when none is named), `output` (its latest output, redacted, then clipped to its last 4096 bytes) with `output_clipped`, `fed_by` (the sources of the latest traversals into it), `playbook_id`, `playbook_version`, `scope` (of the run's recorded definition), `params` (the run's params, sensitive values redacted), `patchable` and, when false, `why_not`.

#### Scenario: The fields of a stopped gate
- **WHEN** `repair` is returned for a run whose `check` node failed and ended the run
- **THEN** it names `check`, `failed`, the tail of its output, the run's playbook id and version and the run's scope

### Requirement: Which runs a driver may patch
`repair.patchable` SHALL be true only for a run of a project or a global playbook whose id does not carry the reserved prefix `apb-`, in a run that did not read external data. For a reserved id `why_not` SHALL say the playbook ships with apb and a defect in it is reported as an apb defect; for a run whose journal does not read whole the scope is `unknown`, `patchable` is false and `why_not` SHALL say that the scope cannot be told.

#### Scenario: A global run
- **WHEN** the run's definition is global and the project holds a playbook with the same id
- **THEN** `repair.scope` is `global`, `repair.patchable` is true, and the `patch_playbook` action carries `scope: global`, so no action writes the project's playbook

#### Scenario: A shipped playbook
- **WHEN** the run's playbook id starts with `apb-`, in either scope
- **THEN** `repair.patchable` is false and `why_not` names the apb defect report

#### Scenario: A journal that does not read whole
- **WHEN** the failed run's journal ends in a torn line
- **THEN** `repair.scope` is `unknown`, `repair.patchable` is false and `why_not` says the scope cannot be told

### Requirement: A run that read external data is not patched
`repair.patchable` SHALL be false for a run that read external data (`external_data`), whatever its scope, and its `why_not` SHALL give that reason before any other: a run that read external data does not steer a playbook change; it SHALL name the rerun and the resume.

#### Scenario: A run that read external data
- **WHEN** a run started with `external_data: true` ends failed at `check`
- **THEN** `repair.patchable` is false, `why_not` says a run that read external data does not steer a playbook change, and `next_actions` holds `rerun_from_run` and `resume_run` with `from_node: check` and no `patch_playbook`

### Requirement: Repair actions
For a run with a `repair` object, `next_actions` SHALL list the repair actions after any send resolution and before the report action: `patch_playbook` when `patchable`, then `rerun_from_run` when the scope is known, then `resume_run` with `from_node` when `repair.node` is set. The host that follows the run and a person SHALL be principals of the three; an operator SHALL also be one of `resume_run`.

#### Scenario: The actions of a failed project run
- **WHEN** `run_wait` returns `reason: finished` and `run_status: failed` for a project run stopped at `check`
- **THEN** `next_actions` holds `patch_playbook`, `rerun_from_run` and `resume_run` with `from_node: check`, in that order, before `read_report`

#### Scenario: A failed run with an open send
- **WHEN** the failed run also holds a send nobody knows went out
- **THEN** the send's resolution comes first and the repair actions follow it

#### Scenario: The actions of a failed global run
- **WHEN** the same happens in a run of a global playbook whose id does not start with `apb-`
- **THEN** `next_actions` holds `patch_playbook` with `scope: global`, `rerun_from_run` with `scope: global` and `resume_run`, in that order

#### Scenario: Every surface renders them
- **WHEN** a person runs `apb runs <id>` on the failed run
- **THEN** the printed commands include `apb update` with `--scope <scope>`, the playbook and a `<file>` placeholder, `apb run <playbook> --scope <scope> --continued-from <id>` and `apb resume <id> --from-node check`

### Requirement: The arguments of the repair actions
`patch_playbook` SHALL name `playbook_update` with the playbook id and the run's scope given, the definition to be supplied and `scripts` optional, and its CLI command SHALL be `apb update` with `--scope <scope>`, the id and a `<file>` placeholder. `rerun_from_run` SHALL name `playbook_run` with the id, the run's scope and `continued_from` set to the run id, and the params to be supplied. Neither SHALL carry `run_id`. `resume_run` SHALL carry `from_node` set to the failed node.

#### Scenario: Rerun from the run
- **WHEN** the `rerun_from_run` action of a global run is read
- **THEN** its arguments carry the playbook id, `scope: global` and `continued_from` with the run id, and no `run_id`

#### Scenario: The patch of a global run
- **WHEN** the `patch_playbook` action of a global run is read through MCP
- **THEN** its tool is `playbook_update`, its arguments carry the playbook id and `scope: global` and no `run_id`, and `yaml` is listed to fill in

### Requirement: The next line of a failed run is the repair
`run_wait` of a run that ended `failed` SHALL answer `instruction` with the duty text and, when no send is open, `next` with the reason of its first repair action; "done: the run is over" SHALL be kept for any other end.

#### Scenario: The next line of a failed run
- **WHEN** `run_wait` returns for a failed project run
- **THEN** `next` is the reason of the `patch_playbook` action and `instruction` is the duty text

### Requirement: One duty text where the driver reads
One text SHALL state the driver's duty (find the cause from `repair`, patch the playbook and run it again with `continued_from`, or re-run the node or the step before it with `run_resume` `from_node`; report a cause in apb itself as an apb defect; ask the person only for decisions that are theirs) and SHALL be carried verbatim by the descriptions of `run_wait`, `run_status`, `run_report`, `run_resume`, `playbook_run` and `playbook_update`.

#### Scenario: The tool description
- **WHEN** a host lists the tools of the MCP server
- **THEN** the description of each of the six tools contains the duty text

### Requirement: The CLI and the standing block state the duty, TIER0 stays
`apb wait` SHALL print the duty text for a run that ended failed. The standing instruction block `apb init` writes SHALL state the same duty. The server's static instructions (TIER0) SHALL stay byte-identical to 1.0.0.

#### Scenario: The CLI wait
- **WHEN** `apb wait <id>` returns for a failed run
- **THEN** it prints the duty text and exits as a failed run does today

#### Scenario: TIER0 is untouched
- **WHEN** the server's instructions are compared with the 1.0.0 bytes
- **THEN** they are identical

### Requirement: A host task names the failures before it
A pending host task SHALL carry `failed_before`, one entry (`node`, `status`) per node other than its own whose latest execution before the task was requested ended `failed` or `timed_out`, and a `failure_note` saying the failures were routed to the task on purpose, whenever that list is not empty; both SHALL be absent otherwise, and neither SHALL carry output text. `run_wait`, `run_status` and `apb tasks` SHALL show them.

#### Scenario: A handler's host task
- **WHEN** `build` failed, `defaults.on_failure` routed the failure to `report_failure`, and `report_failure` is pending as a host task
- **THEN** its pending task holds `failed_before` with `build` and `failed`, and the `failure_note`

#### Scenario: No earlier failure
- **WHEN** every earlier node succeeded
- **THEN** the pending task has no `failed_before` and no `failure_note`

### Requirement: A supervisor refusal names the other way
`playbook_run` with `supervise: "self"` on a global playbook SHALL keep answering `supervise_self_global_unsupported` and SHALL add a `detail` saying to start it without supervision and that a failed run returns `repair` from `run_wait`. The supervisor tools SHALL keep requiring a supervisor token of the run.

#### Scenario: An agent asks to supervise a global run
- **WHEN** `playbook_run` is called with `scope: global` and `supervise: "self"`
- **THEN** the answer is `supervise_self_global_unsupported` with the `detail`, and no run exists

#### Scenario: No token
- **WHEN** a session that started a run with `background: true` calls `supervisor_node_retry` with no token
- **THEN** the call is refused as before and the run is unchanged

### Requirement: The dashboard offers the editor for a project patch only
The dashboard's next actions SHALL show, for a `patch_playbook` action whose scope is `project`, a link to the playbook editor and the action's command line, and for one whose scope is `global`, the command line and no link to the editor, since the editor reads and writes the project's copy.

#### Scenario: A project patch
- **WHEN** a failed project run's page shows its `patch_playbook` action
- **THEN** it links to the editor of that playbook and shows `apb update --scope=project <id> <file>`

#### Scenario: A global patch
- **WHEN** a failed global run's page shows its `patch_playbook` action
- **THEN** it shows `apb update --scope=global <id> <file>` and no link to the editor
