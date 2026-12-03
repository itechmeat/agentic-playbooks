# global-playbooks Specification Delta

## MODIFIED Requirements

### Requirement: A supervised global start is refused
`apb run --supervise --scope global` SHALL be refused with the code `supervise_global_unsupported` before any definition is read, and `playbook_run` with `scope: global` and `supervise: "self"` SHALL be refused with `supervise_self_global_unsupported`; neither SHALL write a run or remembered input. Each refusal SHALL say to start the run without supervision and that a failed run returns `repair` from `run_wait` with the next actions.

#### Scenario: Supervise with the global scope
- **WHEN** a person runs `apb run <id> --scope global --supervise`
- **THEN** the command exits 2, names `supervise_global_unsupported` and the path without supervision, and creates no run directory

#### Scenario: Supervise self over MCP
- **WHEN** an agent calls `playbook_run` with `scope: global` and `supervise: "self"`
- **THEN** the answer is `supervise_self_global_unsupported` with a `detail` naming the path without supervision, and no run exists
