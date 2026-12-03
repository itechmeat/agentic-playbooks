# playbook-scope Specification

## Purpose

A playbook id names one copy in one store: without a scope the project's, with `scope: global` the global store's, on every tool and command that reads or writes a playbook. A global playbook is read, listed, validated, exported and updated where it lives, an update writes on the version it read, and an update can change the playbook's scripts, which then run only after an approval that names their exact digest: a person's, unless the machine lets agents approve scripts.

## Requirements

### Requirement: An id without a scope is the project copy
A playbook id without a `scope` SHALL mean the project copy on every tool. `playbook_get`, `playbook_list`, `playbook_validate` and `playbook_update` SHALL take an optional `scope` of `project` (the default) or `global` and SHALL resolve the id in that store only.

#### Scenario: The same id in both scopes
- **WHEN** a project holds `dup` 1.0.0 and the global store `dup` 1.1.0, and `playbook_get` is called with `id: dup` and no `scope`
- **THEN** the answer is the project 1.0.0

#### Scenario: The global copy is read
- **WHEN** `playbook_get` is called with `id: dup` and `scope: global`
- **THEN** the answer is the global 1.1.0

#### Scenario: No project copy
- **WHEN** a project holds no playbook and `playbook_get` is called with `scope: global` for a playbook the global store holds
- **THEN** the answer is that playbook

### Requirement: An unknown scope is refused the same way
`playbook_get`, `playbook_list`, `playbook_validate`, `playbook_update`, `playbook_run` and `playbook_approve` SHALL answer a `scope` other than `project` and `global` with `unknown_scope` and the detail `scope must be "project" or "global", got <value>`, and SHALL write nothing.

#### Scenario: An unknown scope
- **WHEN** `playbook_update` is called with `scope: team`
- **THEN** the answer is `unknown_scope` with the detail naming `team`, and nothing is written

### Requirement: The answers carry the scope
The answers of `playbook_get`, `playbook_validate` and `playbook_update` and each entry of `playbook_list` SHALL carry `scope`. `playbook_get` of a global id SHALL carry no `candidate` block, and its `estimate` SHALL be the one a global start of that version computes. `playbook_validate` of a global id SHALL validate with the global origin.

#### Scenario: A global read
- **WHEN** `playbook_get` is called with `scope: global` and `estimate: true`
- **THEN** the answer carries `scope: global`, no `candidate` block, and the estimate of a global start of that version

#### Scenario: A global playbook is validated as global
- **WHEN** a global playbook binds a profile with `scope: project` and `playbook_validate` is called with `scope: global`
- **THEN** the issues hold V14 and the answer carries `scope: global`

#### Scenario: The list entries
- **WHEN** `playbook_list` is called without a scope
- **THEN** each entry carries `scope: project`

### Requirement: A global playbook is updated where it lives
`playbook_update` with `scope: global` SHALL write the new version into the global store through the save path a project version takes: the next minor version of `current`, validation with the global origin, the global launch floor, the approval of the written digest when its scripts are vouched, the diagram, the provenance and the move of `current` with its history line. It SHALL NOT read or write a project playbook of the same id.

#### Scenario: A new version of a global playbook
- **WHEN** `playbook_update` is called with `id: dup` and `scope: global` while the global `dup` is at 1.1.0
- **THEN** the global store holds 1.2.0 as `current`, the project's `dup` is unchanged and the answer carries `scope: global`

#### Scenario: The launch floor of an agent's save
- **WHEN** an agent's update with `scope: global` declares a looser `agent_launch` than the global floor
- **THEN** the save is refused `launch_policy_loosened` as a project save would be, and nothing is written

### Requirement: An update writes on the version it read
An update SHALL read the playbook's `current` once and write its new version on that version: numbered from it, carrying its scripts and layout. It SHALL move `current` only while `current` still names that version, and SHALL answer a conflict otherwise, keeping the version it wrote: the answer SHALL be `error: conflict` with the `version` it kept and, when that version waits for a digest approval, the approval members, and the kept version SHALL NOT be approved by the update. A playbook or a version missing when the update starts SHALL be not found, and nothing SHALL be written. When the version is written but its approval state cannot be read, the answer SHALL keep the version and carry `approval: unknown` with the reason.

#### Scenario: Another update moved current meanwhile
- **WHEN** an update read `current` 1.1.0 and another update made 1.2.0 current before this one moved `current`
- **THEN** this update answers `error: conflict` naming the move and its own version, which exists, is not current and is not approved, and `current` stays 1.2.0

### Requirement: What an update refuses
An update SHALL refuse an id with the reserved prefix `apb-` in either scope with the reserved id message, and SHALL answer not found for an id the scope does not hold. `apb update` and `apb trust approve` SHALL be refused inside a run step. `apb make-global` SHALL keep refusing `global_id_taken` while the global store holds the id: it is not the way a global playbook gets a new version.

#### Scenario: A shipped playbook
- **WHEN** `playbook_update` is called with `scope: global` for `apb-research`
- **THEN** it is refused with the reserved id message and the global store is unchanged

#### Scenario: make-global still refuses
- **WHEN** `apb make-global dup` is run while the global store holds `dup`
- **THEN** the plan reports `global_id_taken` and nothing is written

### Requirement: The CLI updates a playbook
`apb update <id> <file> [--scope] [--scripts-dir <dir>]` SHALL save a new version through the same entry as `playbook_update`: through the `terminal` channel at an interactive terminal, which raises the launch floor like a person's command, and through `cli_unattended` otherwise, which may not loosen it. It SHALL be refused inside a run step, SHALL print the version written, or that nothing changed, or the version a conflict kept, and SHALL exit 2 on any refusal or conflict.

#### Scenario: A person updates a global playbook
- **WHEN** a person runs `apb update dup new.yaml --scope global`
- **THEN** the global store holds the new version as `current`, the output names it, and the project's `dup` is unchanged

### Requirement: The CLI lists, validates and exports a scope
`apb list --scope global` SHALL list the global store without requiring a project, and `apb list` without a scope SHALL name `apb list --scope global` when it lists no project playbook while the global store holds some. `apb validate [<id>] --scope global` SHALL validate the global copy as global, its eval suites and scenarios included. `apb export <id> --scope global` SHALL export the global version with `origin.scope: global`. `--scope` SHALL exit 2 on any other value.

#### Scenario: A fresh project
- **WHEN** a person runs `apb list` in a project without playbooks while the global store holds one
- **THEN** the output says no project playbook is listed and names `apb list --scope global`

#### Scenario: Outside a project
- **WHEN** a person runs `apb list --scope global` in a directory that is no project
- **THEN** the global playbooks are listed and the command exits 0

#### Scenario: No global store
- **WHEN** a person runs `apb list --scope global` or `apb validate --scope global` on a machine whose global store does not exist
- **THEN** the output says there are no global playbooks and the command exits 0, and `apb validate dup --scope global` reports `dup` not found and exits 1

#### Scenario: Validating and exporting a global playbook
- **WHEN** a person runs `apb validate dup --scope global` and `apb export dup --scope global`
- **THEN** the issues are those of the global copy validated as global, and the bundle holds the global version with `origin.scope: global`

### Requirement: A driver reads the scripts it changes
`playbook_get` with `detail: full` SHALL carry the scripts of the version it returns, each with its path, sha256, size and executable bit, and the text of a UTF-8 file of at most 1 MiB; any other file SHALL carry no text and say why (`binary` or `too_large`).

#### Scenario: A gate script is read
- **WHEN** `playbook_get` is called with `detail: full` for a version holding `scripts/check.sh`
- **THEN** the answer's `scripts` lists `check.sh` with its text

### Requirement: An update can change scripts
`playbook_update` SHALL take an optional `scripts` list of `{ path, content, executable }`, written over the base version's scripts, and an optional `remove_scripts` list of paths to delete; every other script of the base SHALL be carried. `apb update --scripts-dir <dir>` SHALL give the whole new tree instead. A path SHALL be relative to the version's `scripts/` directory, and every path rule and limit of an import SHALL be checked before anything is written.

#### Scenario: A gate script is corrected
- **WHEN** `playbook_update` is called with a YAML whose script node runs `scripts/check.sh` and `scripts` holding the entry `check.sh`
- **THEN** the new version's `scripts/check.sh` is the given content and the base's other scripts are carried unchanged

#### Scenario: A binary script survives
- **WHEN** the base also holds a binary `scripts/blob.bin` and the update writes only `check.sh`
- **THEN** the new version's `scripts/blob.bin` has the base's bytes

#### Scenario: A path outside scripts
- **WHEN** a `scripts` entry names `../escape.sh`, or `remove_scripts` names a path the base does not hold
- **THEN** the update is refused and nothing is written

#### Scenario: A path named twice
- **WHEN** two `scripts` entries name `check.sh`, or `remove_scripts` names `blob.bin` twice
- **THEN** the update is refused before any entry is applied, and nothing is written

#### Scenario: The same scripts again
- **WHEN** `playbook_update` is called with the current YAML and the current version's scripts
- **THEN** nothing is written and the answer carries `unchanged: true`

### Requirement: A script update is recorded as the import of the update
A resulting script tree that differs from the base's and is not empty SHALL be written by the import path from a bundle apb assembles from the update, on the version the update read. Its provenance SHALL be that bundle's import record with `imported.update` naming the channel the update came through (`mcp`, `terminal` or `cli_unattended`, never a person: the name carries no trust meaning) and that base. A tree equal to the base's SHALL be a save carrying the scripts; an empty tree a save without scripts and no import record, approved as a YAML save is.

#### Scenario: The record of an agent's script update
- **WHEN** an agent's `playbook_update` writes scripts on top of `current` 1.1.0
- **THEN** the sidecar reads `created_by: import`, no file name, the digest of the bundle's canonical JSON, the scripts by fingerprint, the trust digest, `imported.update.by: mcp` and `imported.update.base_version: 1.1.0`

#### Scenario: The scripts are removed
- **WHEN** `playbook_update` is called with `remove_scripts` naming every script of the base
- **THEN** the new version holds no scripts, carries no import record and is approved

#### Scenario: The base's scripts sent back
- **WHEN** `playbook_update` changes the YAML and sends the base's own scripts unchanged
- **THEN** the version is a save: it carries no import record and is approved when the base was

### Requirement: A version is never published without its import record
A version that carries an import record SHALL have that record written and made durable before the version itself is published, so that no crash or power loss leaves a version holding unapproved scripts without the record that holds it.

#### Scenario: A crash between the record and the version
- **WHEN** a script update stops after its record is written and before its version is published
- **THEN** no version exists, and the next version apb writes under that number replaces the record with its own

#### Scenario: Two publications of one number
- **WHEN** two writers publish the same version number of one playbook, with or without a config dir
- **THEN** they take turns: the second finds the number taken and moves on, and no publication writes over or removes another's record

### Requirement: Changed scripts run only after a digest approval
A version an update wrote with a changed, non-empty script tree SHALL NOT be approved by the update, through any channel. Every start, trial and child of it SHALL be refused `imported_scripts_require_approval` until an approval names its exact trust digest, and `acknowledge_untrusted` SHALL NOT bypass it. A YAML save on top of it before the approval SHALL keep its import record.

#### Scenario: An agent starts its own script update
- **WHEN** an agent's `playbook_update` with scripts returns and the agent calls `playbook_run` of that playbook with `acknowledge_untrusted: true`
- **THEN** the start is refused `imported_scripts_require_approval` with the same digest

#### Scenario: The person trusts it
- **WHEN** the person runs the returned `command` (`apb trust approve <id> --scope <scope> --version <version> --digest <digest>`) at an interactive terminal and types the playbook's id
- **THEN** the version is approved as the person's and a run of it starts without an acknowledgement

#### Scenario: A YAML save on top of it
- **WHEN** a YAML-only update is saved on top of that version before its approval
- **THEN** the new version keeps the import record and its start is refused the same way

### Requirement: Scripts are a person's to approve
An approval of a version whose scripts an import or an update wrote SHALL be a person's: `apb trust approve` at an interactive terminal outside a run step, naming the digest, after the scripts are shown and the playbook's id is typed, recorded as `locally_approved`. An agent's approval (MCP `playbook_approve`, `apb trust approve` without an interactive terminal) SHALL be refused `script_approval_needs_a_person` with the version, the digest, the scripts and the command the person runs, and SHALL record nothing, unless the machine's `policy.yaml` sets `trust.agent_script_approval: allow`; an approval made under it SHALL name the digest and SHALL be recorded as `agent_generated`. A project's `policy.yaml` SHALL only narrow the setting, and a `policy.yaml` that does not read SHALL deny. Where the config dir is redirected away from the default one (`APB_CONFIG_DIR`, `XDG_CONFIG_HOME` or `HOME`), the setting SHALL allow an agent only when the default config dir's `policy.yaml` allows it too, a default one that cannot be named or does not read denying. A run step (`APB_RUN_ID` or `APB_HOST_TASK` set) SHALL NOT approve a playbook version through any surface, whatever the setting. A version whose sidecar exists and does not read, or reads `created_by: import` without its import record, SHALL wait for a digest approval as if its record listed scripts, and a save on top of such a version that is not approved SHALL be refused. The rule SHALL decide in `versioning::approval::scripts_verdict` alone, the same for an import and an update, and SHALL NOT revoke an approval already recorded. The rule guards against mistakes and against agents acting through apb's surfaces, not against a process that already has the user's shell and filesystem.

#### Scenario: An agent approves by default
- **WHEN** an agent calls `playbook_approve` with the digest of a version whose scripts an update wrote, on a machine whose `policy.yaml` does not set the key
- **THEN** the answer is `script_approval_needs_a_person` with `apb trust approve <id> [--scope global] --version <version> --digest <digest>`, nothing is approved, and a start stays refused `imported_scripts_require_approval`

#### Scenario: The machine allows agents
- **WHEN** the machine's `policy.yaml` sets `trust.agent_script_approval: allow` and an agent calls `playbook_approve` with the digest
- **THEN** the version is approved as `agent_generated` and a run of it starts

#### Scenario: A project cannot allow
- **WHEN** only the project's `policy.yaml` sets `trust.agent_script_approval: allow`
- **THEN** an agent's approval is refused as by default

#### Scenario: A self-made bundle
- **WHEN** an agent imports a bundle with scripts and calls `playbook_approve` with its digest
- **THEN** the answer is `script_approval_needs_a_person` and nothing is approved

#### Scenario: Without a terminal
- **WHEN** `apb trust approve <id> --digest <digest>` of such a version runs without an interactive terminal
- **THEN** it is refused with exit 2 and the command to run at a terminal, unless the machine allows agents

#### Scenario: An approval recorded before
- **WHEN** the trust store already approves the version's digest, whoever recorded it
- **THEN** a run of it starts, whatever the setting

#### Scenario: A run step under allow
- **WHEN** the machine's `policy.yaml` sets `trust.agent_script_approval: allow` and `playbook_approve` is called from a run step with the digest
- **THEN** it is refused as a run step, nothing is approved, and the same approval outside the run is recorded

#### Scenario: A redirected config dir
- **WHEN** an agent's `APB_CONFIG_DIR` names a directory whose `policy.yaml` sets `trust.agent_script_approval: allow` and the default config dir's file does not
- **THEN** its approval is refused `script_approval_needs_a_person` and nothing is approved

#### Scenario: A record that cannot be read
- **WHEN** the sidecar of a version an update with scripts wrote does not parse, or reads `created_by: import` without its import record
- **THEN** a start of it is refused `imported_scripts_require_approval`, an agent's approval is refused as for any such version, and a save on top of it is refused until a person approves it by its digest

### Requirement: An update names the approval it needs
Whenever the version an answer of `playbook_update` names waits for a digest approval, written or unchanged, the answer SHALL carry its scripts, `approval: digest_required`, the `digest`, the person's `command` and an instruction to show the scripts to the person; the instruction SHALL name `playbook_approve` only where the machine lets an agent approve scripts, and otherwise the command the person runs at an interactive terminal. `apb update` SHALL print the scripts and the one `apb trust approve` command with the scope, the version and the digest.

#### Scenario: A person's script update
- **WHEN** `apb update dup new.yaml --scope global --scripts-dir scripts` runs at a terminal
- **THEN** the version is written unapproved with `imported.update.by: terminal`, and the output names `apb trust approve dup --scope global --version <version> --digest <digest>`

#### Scenario: From a run step
- **WHEN** `apb update` or `apb trust approve` runs with `APB_RUN_ID` or `APB_HOST_TASK` set
- **THEN** it is refused with exit 2 and nothing is written or approved

### Requirement: An update without scripts carries the base's scripts, and the docs say so
An update without `scripts` SHALL carry the base version's scripts and keep the approval rule of a save. The description of `playbook_update` and the authoring howto SHALL state that rule, what `scripts`, `remove_scripts` and `--scripts-dir` change, and that a person approves changed scripts by their digest.

#### Scenario: A YAML-only update
- **WHEN** `playbook_update` is called without `scripts` for a playbook whose base has approved scripts
- **THEN** the new version carries the base's scripts unchanged and is approved

#### Scenario: The description
- **WHEN** a host reads the description of `playbook_update`
- **THEN** it says that an id without scope is the project's playbook and that an update keeps the scripts unless `scripts` is given
