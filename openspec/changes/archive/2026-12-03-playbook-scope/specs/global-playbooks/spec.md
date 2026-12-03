# global-playbooks Specification Delta

## ADDED Requirements

### Requirement: A global playbook is repaired where it lives
A failed run of a global playbook whose id does not carry the reserved prefix `apb-` SHALL be repaired in the global store: following its `patch_playbook` action SHALL read and write the global playbook and never the project playbook of the same id. The dashboard's global playbook page SHALL stay read-only, and a supervisor's patch of a global run SHALL stay refused `patch_global_unsupported`.

#### Scenario: The project holds an older copy
- **WHEN** a project holds `dup` 1.0.0, a run of the global `dup` 1.1.0 fails and the driver follows the `patch_playbook` action
- **THEN** `playbook_get` with the action's scope returns the global 1.1.0, `playbook_update` with that scope writes the global 1.2.0 as `current`, and the project's `dup` keeps 1.0.0 as `current` and no new version

#### Scenario: The next run takes the repair
- **WHEN** `playbook_run` is then called with `scope: global` and no version
- **THEN** the run's provenance names version 1.2.0 and origin `global`

#### Scenario: The global playbooks are listed
- **WHEN** an agent calls `playbook_list` with `scope: global` in a project without playbooks
- **THEN** the answer lists the global playbooks, each with `scope: global`

### Requirement: A global playbook's versions in the dashboard
`GET /api/playbooks/<id>/versions` SHALL take `scope` with `project` as the default: with `scope=global` it SHALL list the global store's versions of the id with their provenance, need no workspace, answer 404 for an id the global store does not hold and 400 to any other value. The dashboard's global playbook page SHALL list those versions newest first, each with its origin (an update's channel included) and, for a version that waits for a digest approval, the `apb trust approve <id> --scope global` hint, and SHALL offer no control that acts on them.

#### Scenario: A global script update in the history
- **WHEN** an update through MCP wrote the global `dup` 1.1.0 with a changed script
- **THEN** the global page lists 1.1.0 above 1.0.0, labelled as scripts from an update through MCP, awaiting approval with `apb trust approve dup --scope global --version 1.1.0` in its hint
