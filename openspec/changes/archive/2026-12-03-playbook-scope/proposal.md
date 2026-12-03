# Proposal: playbook-scope

## Why

The second half of the findings of the incident `failure-gate`
describes: a run of a global playbook failed at a gate script, and the
agent driving it could not repair it. `failure-gate` (merged, 1.1.0) now
tells the driver to repair a failed run, but leaves a global run without
a patch (`repair.why_not`: "a global playbook cannot be updated by this
apb version"), and three gaps stay:

1. `playbook_run` takes a `scope`, but `playbook_get`, `playbook_update`,
   `playbook_list` and `playbook_validate` resolve an id in the project
   only (`crates/apb-mcp/src/tools/playbook.rs`), so a driver that reads
   or updates "the playbook it ran" reads or changes another copy when
   the project holds the same id.
2. Nothing writes a new version of an existing global playbook: there is
   no `scope` on update, no `apb update`, `apb make-global` refuses
   `global_id_taken`, `apb list` and `apb validate` read the project
   only, `apb export` exports the project only.
3. An update keeps the base version's scripts and cannot change them
   (`crates/apb-core/src/versioning/mod.rs`, a save carries the base's
   scripts); MCP has no bundle tool, so an agent cannot repair a gate
   script at all, and neither the tool description nor the howto says an
   update keeps the scripts.

## What changes

1. **One scope rule** (capability `playbook-scope`, new): an id without
   `scope` is the project copy on every tool; `playbook_get`,
   `playbook_update`, `playbook_list` and `playbook_validate` take an
   optional `scope` and resolve the id in that store only; an unknown
   value answers `unknown_scope` on these four, `playbook_run` and
   `playbook_approve`; the answers carry `scope`.
2. **An update of a global playbook** writes the new version into the
   global store through the save path a project version takes
   (`versioning::PlaybookStore`), with the global launch floor and the
   global validation origin. `make-global` stays the move of a project
   playbook; a shipped `apb-` playbook is not updated.
3. **The CLI**: `apb update <id> <file> [--scope] [--scripts-dir]`, and
   `--scope` on `apb list`, `apb validate` and `apb export`.
4. **Scripts in an update**: `playbook_get` `detail: full` returns the
   version's scripts; `playbook_update` takes `scripts` (written over the
   base's, the others carried) and `remove_scripts`, `apb update` a
   `--scripts-dir` (the whole tree). A changed tree is written by the
   import path from a bundle apb assembles from the update, so the
   version carries the import record apb 1.0.0 already enforces, plus a
   new optional `imported.update` naming who made the update; the record
   is now written before the version is published. It runs only after an
   approval of its exact digest, for an agent's update and a person's
   alike. Without a change the base's scripts are carried, as today, and
   the docs say so.
5. **Who approves scripts** (the owner's decision): by default only a
   person approves scripts an import or an update wrote, at an interactive
   terminal (`apb trust approve --digest` after typing the playbook's
   id); an agent's approval (MCP `playbook_approve`, the CLI without a
   terminal) is refused `script_approval_needs_a_person` with the command
   the person runs, unless the machine's `policy.yaml` sets
   `trust.agent_script_approval: allow`, a project's file only narrowing
   it and a config dir redirected away from the default one counting it
   only where the default one allows it too. A run step never approves,
   on any surface. An approval made under it is recorded as the agent's.
   Approvals already recorded keep their effect. A version whose import
   record exists but cannot be read is held as if it listed scripts.
6. **The patch of a global run**: `failure-gate`'s `patch_playbook` action
   carries the run's scope, is offered for a global run, and renders as
   `apb update --scope=<scope> <id> <file>` on the CLI and the dashboard,
   whose editor link stays for a project patch only.
7. **Release 1.1.0**: the version bump of every crate and the lockfile,
   and this change's section of `docs/release-notes/v1.1.0.md`.

## Impact

- New optional MCP arguments (`scope` on four tools, `scripts` on
  `playbook_update`), recorded by the freeze writer; no result variant
  these tools return is frozen; one new machine code,
  `script_approval_needs_a_person`, joins the freeze.
- A new `trust:` section in `policy.yaml`; apb 1.0.0 fails a file that
  holds it (an unknown section), refusing agent launches until upgraded.
- A new optional sidecar field `imported.update`; the store freeze is
  extended through its writer; every 1.0 sidecar reads as before, and a
  version written with scripts by an update is held by apb 1.0.0 too.
- A new CLI command `apb update` and `--scope` flags; the CLI's text is
  not covered by the freeze.
- The playbook store layout is unchanged.
- Builds on `failure-gate` (merged): the `repair` object, the
  `patch_playbook` action, the command renderer and the dashboard's
  next actions. Size: about 60 changed files.

## Status

Closure pass done against main after `failure-gate` merged; design
review with Codex recorded in `design.md` "Review record".
