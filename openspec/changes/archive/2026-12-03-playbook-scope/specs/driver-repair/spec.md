# driver-repair Specification Delta

## MODIFIED Requirements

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

## ADDED Requirements

### Requirement: The dashboard offers the editor for a project patch only
The dashboard's next actions SHALL show, for a `patch_playbook` action whose scope is `project`, a link to the playbook editor and the action's command line, and for one whose scope is `global`, the command line and no link to the editor, since the editor reads and writes the project's copy.

#### Scenario: A project patch
- **WHEN** a failed project run's page shows its `patch_playbook` action
- **THEN** it links to the editor of that playbook and shows `apb update --scope=project <id> <file>`

#### Scenario: A global patch
- **WHEN** a failed global run's page shows its `patch_playbook` action
- **THEN** it shows `apb update --scope=global <id> <file>` and no link to the editor
