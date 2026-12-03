# Tasks: playbook-scope

Work in order, one task at a time. Before a section, read its decision in
`design.md` and the spec delta it names. Tick each box (`- [x]`) as soon
as the task is done, so an interrupted run resumes from the first open
box.

For every behaviour: write the failing test first, run it and see it
fail, then write the code. A compile error is an acceptable first failure
only for a test that names a type or function that does not exist yet.

Line numbers are those of main after `failure-gate` merged. Find every
site by the name the task or the design gives; a line is a hint.

Search the code with zg before opening files: `zg --rg -F <symbol>
<path>` (exact text) or `zg "<question>"` (orientation only). Verify an
edit with plain `rg`, never through the index.

## Environment

Set this in every shell before any cargo command:

```sh
export CARGO_BUILD_JOBS=6 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export CARGO_TARGET_DIR=$HOME/.cache/apb-playbook-scope-target TMPDIR=$HOME/.cache/apb-playbook-scope-tmp
mkdir -p "$TMPDIR"
```

Run cargo and bun under `nice -n 15 ionice -c 3`, and nextest with
`-j 6`. Never build under `/tmp` or `/dev/shm`, and never put a target
dir, cache or temp data inside the worktree. Before the first web command
run `(cd web && bun install --frozen-lockfile)` if
`web/node_modules/.bin/vite` is missing. Never touch the real
`~/.config/apb`: tests get a config dir under `$TMPDIR` through the
existing helpers (`crate::common::env_lock` in the core suite,
`CROSS_ENV_LOCK` and `APB_CONFIG_DIR` in the MCP server tests, the
`apb(cfg)` helper of `global_run_cli_test.rs`). Never stop a process you
did not start. Do not commit, push or open a pull request unless the
person who assigned the work says so.

Commands (each crate has one integration binary, `main`):

1. A unit test: `cargo test -p agentic-playbooks-<crate> --lib <module path>::<name>`
   (`core`, `engine`, `mcp`; the MCP server tests live under
   `server::tests::<module>`).
2. A suite test: `cargo test -p agentic-playbooks-core --test main <file module>::<name>`
   (`-p apb` for the CLI's suite; a CLI unit test runs as
   `cargo test -p apb <name>`).
3. A freeze writer: run the command the failing freeze test prints
   (`APB_WRITE_FREEZE=1 ...`); the writer only adds; review its diff, then
   run the test again without the switch. A failing freeze test is never
   fixed by editing a fixture by hand.
4. The generated TypeScript:
   `APB_WRITE_TS=1 cargo test -p agentic-playbooks-server --lib ts_contract`,
   then the same without the switch.
5. Before the last task: `cargo fmt --all -- --check`,
   `cargo clippy --workspace --all-targets -- -D warnings`,
   `cargo metadata --format-version 1 >/dev/null && code-ranker check .`,
   `cargo nextest run --workspace -j 6` (or `cargo test --workspace`),
   `(cd web && bun run test && bun run check)`,
   `scripts/third-party-notices.sh --check`,
   `openspec validate playbook-scope --strict`.

## 1. D1: the scope argument

Spec: `specs/playbook-scope/spec.md`, "One id, one scope rule".

- [x] 1.1 Create `crates/apb-mcp/src/server/tests/scope.rs` and register it
  in `crates/apb-mcp/src/server/tests.rs` beside `mod repair;` with a
  comment line ("The scope of a playbook id on the playbook tools").
  Fixture: a helper that takes `CROSS_ENV_LOCK`, sets `APB_CONFIG_DIR` to
  a temp dir, inits a project, writes a project `dup` 1.0.0 and a global
  `dup` 1.1.0 (as `global_scope_playbook_runs_in_current_project` in
  `tests.rs` writes a global playbook) with a prompt node naming the
  scope, so the two read apart. Red tests:
  `playbook_get_without_a_scope_reads_the_project_copy`,
  `playbook_get_with_scope_global_reads_the_global_copy` (version 1.1.0,
  `scope: global`, no `candidate` key),
  `playbook_get_with_scope_global_and_estimate_reads_the_global_playbook`
  (`estimate.playbook` is `dup` and `estimate.version` 1.1.0),
  `playbook_get_full_carries_the_scripts` (a version with
  `scripts/check.sh` and a 3-byte non-UTF-8 `scripts/blob.bin`: `detail:
  full` lists both with path, sha256, bytes and executable, `content` of
  `check.sh` is its text, `blob.bin` has no `content` and
  `content_omitted: "binary"`; `detail: summary` carries no `scripts`),
  `playbook_list_entries_carry_their_scope` (default: `scope: project`),
  `playbook_list_with_scope_global_lists_the_global_store` (a project
  with no playbook; the global `dup` with `scope: global`),
  `playbook_validate_with_scope_global_validates_with_the_global_origin`
  (a global playbook whose node binds `{ name: x, scope: project }`
  carries V14; the project validation of the same YAML does not),
  `an_unknown_scope_answers_unknown_scope_on_every_tool` (`scope: team`
  on `playbook_get`, `playbook_list`, `playbook_validate`,
  `playbook_update`, `playbook_run` and `playbook_approve`: each answer is
  the payload `{ error: unknown_scope, detail: ... "got `team`" }`, and
  the project and the global store hold no new version).
- [x] 1.2 In `crates/apb-mcp/src/tools/mod.rs` add `unknown_scope`,
  `ScopeArg` and `scope_arg` (design D1). Call `unknown_scope` from
  `server/run.rs` `playbook_run_for` (the `other =>` arm of its origin
  match) and move `tools/trial.rs` `approve_playbook` from `scope_parent`
  to `scope_arg` (`ScopeArg::Unknown(v)` returns `Ok(v)`). In
  `server/freeze_tests.rs` change the `unknown_scope` row of
  `MACHINE_CODES` to `apb_mcp::tools::unknown_scope`.
- [x] 1.3 In `server/args.rs` add `scope` to `PlaybookGetArgs`, and add
  `PlaybookListArgs { workspace, scope }`, `PlaybookValidateArgs { id,
  workspace, scope }`, `PlaybookUpdateArgs { id, yaml, scope, scripts,
  remove_scripts }` and `ScriptArg { path, content, executable:
  Option<bool> }` (each `scope` with the doc of `PlaybookRunArgs.scope`;
  `scripts` documented "files to write over the base version's scripts,
  the others are kept"; `ScriptArg.path` documented "relative to the
  version's scripts/ directory: check.sh is the file a node names
  scripts/check.sh"; `remove_scripts` documented "paths of the base
  version's scripts to delete"). Switch the handlers in
  `server/playbook.rs` to them. `PlaybookWriteArgs` stays for
  `playbook_create`.
- [x] 1.4 In `tools/playbook.rs`: `playbook_list(root, scope)`,
  `playbook_get(root, id, version, detail, scope)` and
  `playbook_validate(root, id, scope)` over `scope_arg` and
  `Registry::open_dir(parent)`; `playbook_list` inserts `scope` into each
  serialized summary and answers `[]` when the global store does not
  exist; `playbook_get` calls `add_candidate` for the project only,
  inserts `scope`, and with `DetailMode::Full` inserts `scripts` (design
  D1 item 2; the 1 MiB text limit a `const` beside it); `playbook_validate` passes the store's origin
  (`PlaybookOrigin::Global` for global) to `ValidationContext` and to
  `preflight::missing_references` with `reg.version_dir(..)` of that
  store, and inserts `scope`.
- [x] 1.5 `crates/apb-engine/src/run_estimate.rs`: add `pub fn
  for_resolved_playbook(resolved: &ResolvedPlaybook, execution: &str) ->
  Result<RunEstimate, EngineError>` (`EstimateTarget::for_resolved(resolved,
  execution, &RunOverrides::default())`, then `estimate` over
  `std::slice::from_ref(&resolved.execution_root)`).
  `crates/apb-mcp/src/tools/budget.rs` `playbook_estimate` takes
  `scope: apb_core::scope::Scope`: project as today; global resolves with
  `apb_core::store::resolve(root, &PlaybookRef { origin: Origin::Global,
  id, version })` and calls `for_resolved_playbook`. The `playbook_get`
  handler passes the scope it resolved.
- [x] 1.6 Update the descriptions of the four tools in
  `server/playbook.rs`: an id without `scope` is the project's playbook;
  `scope: "global"` reads (or, for `playbook_update`, writes) the global
  store; `playbook_list` names that each entry carries its scope. Keep
  the duty text of `playbook_update` (`driver_repair_contract!`) as its
  last sentence. Run the MCP freeze writer for the new arguments, review
  that only `scope`, `scripts` (with `path`, `content`, `executable`) and
  `remove_scripts` were added and no `required` list changed, and run 1.1
  green.

## 2. D2: the save path over a store

Spec: `specs/playbook-scope/spec.md`, "A global playbook is updated where
it lives"; `specs/global-playbooks/spec.md`.

- [x] 2.1 Red tests in `crates/apb-core/tests/suite/versioning_test.rs`
  (a temp project and a temp `APB_CONFIG_DIR` under `env_lock`, the
  global store at its `playbooks/`):
  `a_global_save_moves_the_global_current_and_leaves_the_project_copy`
  (project `dup` 1.0.0, global `dup` 1.1.0; `save_definition_in(&PlaybookStore::global(cfg),
  "dup", &SaveRequest { .. })` writes 1.2.0, `current` and the history
  line are the global store's, the project's `current` and versions are
  unchanged),
  `a_save_pinned_to_a_base_writes_on_that_base` (`base_version:
  Some("1.0.0")` and `make_current: false` while `current` names 1.1.0:
  the new version is 1.2.0, the next free minor version after 1.0.0, and
  carries 1.0.0's scripts and layout),
  `a_pinned_save_does_not_move_a_current_that_moved` (`base_version:
  Some("1.0.0")`, `make_current: true`, `current` at 1.1.0: a
  `VersioningError::Conflict`, `current` still 1.1.0, the new version
  kept),
  `a_pinned_save_equal_to_its_base_is_unchanged_only_while_it_is_current`
  (the YAML of 1.0.0 pinned to 1.0.0: `unchanged` while 1.0.0 is
  current; a `Conflict` and no new version once `current` is 1.1.0),
  `a_pinned_save_of_a_deleted_playbook_writes_nothing` (the playbook
  moved to the trash before the save: `NotFound`, no playbook directory
  recreated),
  `an_agent_global_save_is_held_by_the_global_floor` (a person's global
  save declaring `agent_launch: deny` raises the global floor of `dup`;
  an agent's global save declaring `allow` is then refused with
  `VersioningError::Launch(FloorError::Loosened { global: true, .. })`
  and writes nothing),
  `a_global_save_validates_with_the_global_origin` (a `scope: project`
  profile ref is refused with V14),
  `a_global_save_writes_the_diagram_and_the_sidecar` (`playbook.mmd`
  beside the YAML, `meta/1.2.0.yaml` with `created_by: user`),
  `a_save_without_scripts_removes_them_and_is_approved` (a base with
  `scripts/check.sh`; `SaveScripts::None` writes a version whose
  `scripts/` holds no file, approved in the trust store),
  `a_save_without_scripts_is_unchanged_only_when_the_current_has_none`
  (same YAML: with base scripts a version is written; on a base without
  scripts `unchanged: true`).
- [x] 2.2 In `crates/apb-core/src/versioning/mod.rs` add `PlaybookStore`,
  `SaveScripts` and `SaveRequest` (design D2), move `create_version_impl`,
  `finish_version`, `write_with_import`, `approve_written` and
  `unchanged_import` onto `&PlaybookStore` (`validate_in` replaces
  `validate_playbook` in `create_version_impl`; `floor_key_in` replaces
  `FloorKey::project_of`), add `save_definition_in` and
  `save_imported_in`, and keep every project entry's signature as a
  wrapper over `PlaybookStore::project(root)`, and the pinned base of
  design D2 (its four rules; `stage_version` is unchanged)
  (`create_version`,
  `create_version_with_override`, `save_definition`,
  `save_definition_by`, `create_with_scripts`, `save_imported`,
  `create_run_patch_version`'s `finish_version`, `restore_from_trash`'s
  `approve_written`, `bundle/preview.rs`'s `unchanged_import`).
  Re-export `PlaybookStore`, `SaveScripts` and `SaveRequest` where
  `save_definition_by` is exported.
- [x] 2.3 Red tests in `server/tests/scope.rs`:
  `playbook_update_with_scope_global_writes_the_global_store` (the
  global-playbooks scenario "The project holds an older copy": answer
  `version: 1.2.0, scope: global`, project unchanged; then `playbook_run`
  with `scope: global` journals version 1.2.0 and origin `global`),
  `playbook_update_refuses_a_reserved_id` (a global `apb-x` written into
  the scratch store; the call is a tool error carrying `reserved_id` and
  the store is unchanged),
  `playbook_update_of_an_id_the_scope_does_not_hold_is_not_found` (the
  project holds `only-here`; `scope: global` is not found).
- [x] 2.4 In `tools/playbook.rs` add `UpdateRequest`, `UpdateScripts` and
  `update(root, &UpdateRequest, channel)` (design D2, the order of its
  checks, the base read once) with the `Keep` route only for now, and
  make `playbook_update` the MCP handler's call of it with
  `SaveChannel::Agent`. Run 2.1 and 2.3 green.

## 3. D3: scripts in an update

Spec: `specs/playbook-scope/spec.md`, "An update can change scripts" and
"Changed scripts run only after a digest approval".

- [x] 3.1 Red tests in `crates/apb-core/tests/suite/bundle_test.rs`
  (`update_with_scripts` takes the whole new tree and the base):
  `an_update_with_scripts_holds_exactly_the_given_tree` (base with
  `scripts/a.sh` and `scripts/b.sh`; a tree of `check.sh` only),
  `an_update_entry_path_is_relative_to_scripts` (the entry `check.sh`
  lands at `scripts/check.sh`, and `preflight::missing_references` of the
  version reports no V92 for a node naming `scripts/check.sh`),
  `an_update_with_scripts_is_recorded_as_an_assembled_import` (`created_by:
  import`; `imported.file_name` and `imported.source` absent;
  `source_id` the id, `source_version` empty; `bundle_digest` equal to
  `PlaybookBundle { apb_bundle: 2, id, version: "", playbook: yaml,
  layout: None, scripts, origin: None }.digest(None)`; `update.by` is
  `agent` and `update.base_version` the base given),
  `an_update_with_scripts_is_written_on_its_base` (`current` moved to
  1.1.0 after the base 1.0.0 was read: the version is computed from
  1.0.0 and `update.base_version` says 1.0.0),
  `an_update_with_scripts_waits_for_its_digest` (`approval::pending_import`
  is `Some`; `approve_version` without a digest answers `DigestRequired`,
  with the answer's digest approves),
  `an_update_with_unsafe_scripts_writes_nothing` (one table: `../escape.sh`,
  `A.sh` beside `a.sh`, `a` beside `a/b`; each refused, no version
  directory and no sidecar written),
  `an_update_with_the_current_scripts_is_unchanged`,
  `a_yaml_save_on_an_unapproved_script_update_keeps_its_record`,
  `a_person_update_records_the_person` (`SaveChannel::Person` gives
  `update.by: person`).
- [x] 3.2 Red unit test in `crates/apb-core/src/versioning/mod.rs` tests:
  `an_import_record_is_written_before_its_version` (inject the fault
  after the record through a new test-only point in the style of
  `versioning/current/fault.rs`, `commit_fault::fail_after_record`, whose
  error is returned after the record is written and before the rename;
  the import fails, no version directory exists, `meta/<v>.yaml` holds
  the import record, and a plain `save_definition` then writes that
  version number with a sidecar that has no import record). The record is
  made durable with `fsutil::sync_dir` before the rename (design D3);
  the test does not observe it, the review of the diff does.
- [x] 3.3 In `crates/apb-core/src/versioning/imported.rs` add
  `UpdateOrigin` (ts derive as `ImportProvenance` has) and the field
  `ImportProvenance.update` (design D3, its doc), and `update: None` in
  every struct literal (`bundle/mod.rs` `import_bundle`,
  `tests/suite/versioning_test.rs`, `tests/suite/store_freeze_test.rs`);
  re-export `UpdateOrigin` where `ImportProvenance` is exported. Correct
  the doc of `ImportProvenance.bundle_digest` to "`sha256:<hex>` of the
  bundle as read: the file's bytes, or the canonical JSON of a bundle read
  from no file" and the doc of `VersionProvenance.imported` in
  `sidecar.rs` to name an update's assembled bundle. In `versioning/mod.rs`
  give `commit_version_dir` its `record` parameter and pass it from
  `create_version_impl` and `create_run_patch_version` (`None` from
  `write_version_in`), design D3 "The record is in place before the
  version is": the existing-target check, the record and its
  `fsutil::sync_dir`, the fault point, the rename, and the record removed
  only when the rename itself fails.
  In `crates/apb-core/src/bundle/scripts.rs` add `BundleScript::from_text`
  and `read_scripts_dir` and rebuild `export_scripts` on it. In
  `crates/apb-core/src/bundle/mod.rs` add `update_with_scripts` (design
  D3) over `check_bundle` and `save_imported_in`. Run 3.1 and 3.2 green,
  and `cargo test -p agentic-playbooks-core --test main bundle_test` and
  `versioning_test` whole.
- [x] 3.4 Red tests in `server/tests/scope.rs`:
  `playbook_update_with_scripts_answers_the_digest_and_the_scripts`
  (`scripts` with path, sha256, bytes, executable; `approval:
  digest_required`; `digest` equal to the version's trust digest;
  `instruction` names `playbook_approve`; since round 2 (task 10.3) it
  names the person's `command` instead by default),
  `playbook_update_with_one_script_keeps_the_others` (a base with
  `scripts/check.sh` and a non-UTF-8 `scripts/blob.bin`: `scripts`
  writing `check.sh` gives a version whose `blob.bin` has the same
  bytes),
  `playbook_update_with_remove_scripts_of_every_script_is_approved` (an
  empty `scripts/`, no import record, approved),
  `playbook_update_refuses_removing_a_script_the_base_lacks` (and a path
  in both lists; nothing written),
  `playbook_update_with_the_base_scripts_resent_is_a_save` (`scripts`
  holding `check.sh` with its current content and a changed YAML: the
  version has no import record and is approved when the base was),
  `an_unchanged_update_of_a_waiting_version_names_its_approval` (send the
  same YAML and scripts again right after a script update: `unchanged:
  true` with `approval: digest_required` and the same `digest`),
  `a_run_of_a_script_update_waits_for_the_digest_approval` (global scope:
  `playbook_run` with `acknowledge_untrusted: true` is refused
  `imported_scripts_require_approval`; `playbook_approve` with the
  digest and `scope: global` approves; the run then starts; replaced in
  round 2 by task 10.3, since an agent no longer approves by default).
- [x] 3.5 In `tools::playbook::update` build the tree and route it
  (design D3, the `Change` and `Tree` routes), map the MCP `scripts` with
  `BundleScript::from_text` and `remove_scripts` into
  `UpdateScripts::Change` in the handler, add `impl
  From<apb_core::bundle::BundleError> for ToolError` in
  `crates/apb-mcp/src/tool_error.rs` (`Versioning(e)` and `Registry(e)`
  through their existing conversions, so a refused move answers the
  conflict of design D2; `Scripts` and `Format` as `ToolError::Conflict`,
  nothing written; the rest `Engine`), and build the approval members
  from `approval::pending_import` of the version answered (its trust
  digest from `Registry::open_dir(parent).load(id, Some(version))` and
  `LoadedPlaybook::trust_digest`). Update the description of
  `playbook_update` with the scripts rule (design D3, its last paragraph
  but one). Run 3.4 green and the MCP freeze test.

## 4. D4: the CLI

Spec: `specs/playbook-scope/spec.md`, "The CLI reads and writes a scope".

- [x] 4.1 Red tests in `crates/apb-cli/tests/suite/global_run_cli_test.rs`
  (its `apb(cfg)`, `seed_global` and `seed_project` helpers):
  `apb_update_writes_a_new_project_version`,
  `apb_update_with_scope_global_writes_the_global_store` (project copy
  unchanged),
  `apb_update_with_scripts_dir_writes_them_and_prints_the_approval`
  (`seed_global` leaves the global `dup` at 1.0.0: the output holds `apb
  trust approve dup --scope global --version 1.1.0 --digest sha256:`; the
  test has no terminal, so the sidecar says `update.by: agent`),
  `apb_update_refuses_an_unknown_scope` (exit 2, `--scope must be project
  or global`),
  `apb_list_with_scope_global_lists_outside_a_project`,
  `apb_list_with_scope_global_and_no_global_store_says_so` (`no global
  playbooks`, exit 0),
  `apb_list_without_a_scope_names_the_global_option`,
  `apb_validate_with_scope_global_validates_the_global_copy` (a V14 case
  fails as global, passes as project),
  `apb_export_with_scope_global_exports_the_global_version` (a project
  `dup` and the global `dup` with different prompts: the bundle holds the
  global YAML and `origin.scope: global`).
- [x] 4.2 `crates/apb-cli/src/util.rs` `parse_scope`. `crates/apb-cli/src/main.rs`:
  `Command::Update { id, file, scope, scripts_dir, json }` (doc lines
  from design D4), `List { scope }`, `Validate { name, scope }`, `Export
  { .., scope }` (each `--scope` a `String`, default `project`), and the
  dispatch. New `crates/apb-cli/src/update.rs` with `update_cmd`
  (design D4 item 1; `--scripts-dir` gives `UpdateScripts::Tree`, no
  flag `UpdateScripts::Keep`). `run.rs` `run_list` and `run_validate` over the
  scope (design D4 items 2 and 3). `manage.rs` `export_cmd` over
  `bundle::export_bundle_in` (add it in `bundle/mod.rs`, design D4 item
  4, with `export_bundle(root, ..)` its project wrapper).
  `import_preview.rs` `print_approval_hint` takes the playbook dir and
  the scope instead of `root`, and prints `--scope global` for a global
  one; `import_cmd` passes the project's. Run 4.1 green.

## 5. D5: the patch of a global run

Spec: `specs/driver-repair/spec.md`; `specs/global-playbooks/spec.md`.

- [x] 5.1 Red tests. `crates/apb-engine/src/next_action/tests.rs`: rename
  `a_failed_global_run_offers_no_patch` to
  `a_failed_global_run_offers_the_patch_with_its_scope` (codes
  `PatchPlaybook, RerunFromRun, ResumeRun, ReadReport`; the patch's given
  `scope` is `global`), add `an_apb_prefixed_global_run_offers_no_patch`,
  and in `the_repair_commands_render` replace the patch's `is_none()`
  with `["apb", "update", "--scope=project", "p", "<file>"]` and
  `runnable == false`. `crates/apb-engine/src/run_view/repair.rs` tests:
  rename `repair_of_a_global_run_is_not_patchable` to
  `repair_of_a_global_run_is_patchable` (`scope: global`, `patchable`,
  no `why_not`). `crates/apb-mcp/src/tools/actions.rs`
  `the_repair_calls_match_their_tool_schemas`: the patch carries
  `given("scope", "global")` and an optional supplied `scripts`, parses
  as `PlaybookUpdateArgs` with `scope: Some("global")`, and lists
  `scripts` in `fill` as not required. `crates/apb-cli/src/actions.rs`: replace
  `a_patch_action_is_not_labelled_a_supervisors` with
  `a_patch_action_prints_its_update_command` (`  $ apb update
  --scope=global p <file>`). `crates/apb-cli/tests/suite/run_wait_cli_test.rs`
  `apb_runs_prints_the_repair_commands`: expect `$ apb update
  --scope=project gate <file>` instead of the MCP sentence.
- [x] 5.2 Implement design D5 items 1 to 4: `run_view/repair.rs`
  (`WHY_NOT_GLOBAL` and its re-export in `run_view.rs` removed, the doc
  of `patchable`), `next_action/repair.rs` (the argument, the reason and
  the hint), `next_action/command.rs` (the `PatchPlaybook` arm, out of
  the `return None` arm, and its comment), `apb-cli/src/actions.rs` (the
  special case and its comment removed). Run 5.1 green.
- [x] 5.3 The dashboard. `web/src/lib/NextActionsPanel.svelte`
  `commandLine`: the editor link only for a `patch_playbook` whose given
  `scope` is `project`, followed by the command line; a global patch
  shows the command line only (design D5 item 5). In
  `web/src/lib/NextActionsPanel.test.ts` extend `a patch action links to
  the editor` with `scope: project` and a `command`, asserting both the
  `#/edit/w/gate%20pb` link and `next-action-cli`; add `a global patch
  action shows its command line and no editor link` (no `#/edit/` href
  in the panel). `web/src/lib/versioninfo.ts` `provenanceLabel`: an
  import with `update` reads `scripts from an update by an agent` (or
  `by a person`), and the carried form `, with scripts from an update`;
  tests in `web/src/lib/versioninfo.test.ts` (`describe('imported
  versions')`). Regenerate the TypeScript (Environment item 4; add
  `apb_core::versioning::UpdateOrigin::decl(&cfg)` beside
  `ImportProvenance` in `crates/apb-server/src/ts_contract.rs`). Run
  `(cd web && bun run test && bun run check)`. Check the failed-run page
  of a project run and of a global run in a real browser against a
  rebuilt dashboard: the project patch shows the link and the line, the
  global one the line only.

## 6. The store freeze

- [x] 6.1 In `crates/apb-core/tests/suite/store_freeze_test.rs`
  `write_freeze`, after the import sidecar of step 2: write `imported`
  1.1.0 through the import path, not made current:
  `save_imported(&root, "imported", <its YAML at 1.1.0>, Some("1.1.0"),
  false, ImportedScripts::Bundle(&[TreeFile { rel: "check.sh", bytes:
  b"exit 0\n", executable: false }]), &provenance)` with `provenance` a
  literal (`bundle_digest` `sha256:` and 64 `1`, no `file_name`,
  `source_id: imported`, `source_version: ""`, no `source`,
  `imported_at_ms: 1_790_000_000_001`, `scripts` the one `ScriptEntry::of`
  that file, `digest` empty, `update: Some(UpdateOrigin { by: agent,
  base_version: 1.0.0 })`). `kind_of` gains `path.contains("/scripts/")`
  as the kind `scripts`, with an expectation `expect_scripts` in
  `EXPECTATIONS`: `imported` 1.1.0's `scripts/check.sh` reads `exit 0`
  and `approval::pending_import(<imported dir>, "1.1.0", <its definition
  digest>, &TrustStore::load())` lists `check.sh`. In `expect_sidecars`
  read `imported` 1.1.0: `created_by` `import`, `update.by` `agent`,
  `update.base_version` `1.0.0`, `imported.digest` equal to its
  definition digest. Run the store writer; its diff may add only the
  1.1.0 YAML, its diagram, its script and its sidecar; a change to any
  existing file is a compatibility break: stop and report it. Run the
  store freeze tests without the switch.

## 7. Docs and mirrors

- [x] 7.1 `docs/HOWTO-authoring.md`: in "playbook.yaml structure" (the
  save paragraph) and "Sharing a playbook": an id's scope, `apb update`
  and `playbook_update` with `scope`, what an update keeps (the scripts,
  unless `scripts`, `remove_scripts` or `--scripts-dir` changes them;
  `playbook_get` `detail: full` shows them), that changed scripts wait for a digest approval for an agent
  and a person alike and how each approves, the catalog's shadowing while
  a global update waits, and the rollback `apb version use --scope
  global`. In "Repairing a failed run": a global playbook is patched with
  its scope; a shipped one is reported.
- [x] 7.2 `docs/HOST-INTEGRATION.md` "When the run ends failed":
  `patch_playbook` for a project or global run that did not read
  external data, `playbook_update` with `id` and `scope` given.
  `docs/MCP.md`: the rows of `playbook_list`, `playbook_get` (scope, the
  scripts of `detail: full`), `playbook_validate` and `playbook_update`
  (scope, `scripts`, `remove_scripts`, the approval members), the save
  paragraph (the scripts rule), the next actions entry of
  `patch_playbook`. `docs/CLI.md`: `apb update`, and `--scope` on `apb
  list`, `apb validate` and `apb export`.
- [x] 7.3 `CLAUDE.md` and `AGENTS.md` (the mirror rule: the same text in
  both): in the `apb-core` bullet, `versioning` gains "`PlaybookStore`
  (the parent and origin of a store) with `save_definition_in` and
  `save_imported_in` over it, `SaveScripts`", and `bundle/` gains
  "`update_with_scripts` (an update's scripts written by the import path
  from a bundle apb assembles, `imported.update`), `export_bundle_in`,
  `read_scripts_dir`", and `commit_version_dir` "writes a version's
  import record before its rename, under the floor lock"; in the `apb-mcp` bullet, `tools/playbook` gains
  "`update`, the one update entry MCP and `apb update` share, and
  `scope_arg`/`unknown_scope` in `tools/mod.rs`"; in the `apb-cli`
  bullet, "`update.rs` is `apb update`; `apb list`, `apb validate` and
  `apb export` take `--scope`".
- [x] 7.4 `docs/release-notes/v1.1.0.md`: change item 2 of "The driver
  repairs a failed run" to offer `patch_playbook` to "a run that did not
  read external data, project or global", and add the section "Global
  playbooks and scripts in an update" (the scope rule, `apb update`, the
  `--scope` flags, scripts in an update and their digest approval for an
  agent and a person, the patch of a global run with its CLI line and the
  dashboard's editor link for project patches) and, under
  "Compatibility", the new optional arguments, the sidecar field
  `imported.update`, and that apb 1.0.0 holds a version an update wrote
  with scripts for the same digest approval.

## 8. Release 1.1.0

- [x] 8.1 `Cargo.toml`: `[workspace.package] version = "1.1.0"` and the six
  internal pins `version = "=1.1.0"`; run `cargo metadata --format-version
  1 >/dev/null` and check that `git diff Cargo.lock` changes only the
  seven workspace packages' versions. `crates/apb-cli/README.md` and
  `docs/INSTALL.md`: the exact-version install example names `1.1.0`.
  Run `cargo test -p apb --test main crate_manifests_test`.
- [x] 8.2 All gates of Environment item 5. Tick this box last.

## 9. Review round 1

- [x] 9.1 A pinned write that loses `current` approves nothing and
  answers `CurrentMoved`; `playbook_update` answers the conflict as a
  payload naming the kept version; an unread approval state after a
  write answers `approval: unknown` (versioning, tools/playbook, update).
- [x] 9.2 `imported.update.by` names the channel through `UpdateVia`; the
  dashboard and docs name the channel; the store freeze entry is written
  by `bundle::update_with_scripts`, `imported_at_ms` normalized.
- [x] 9.3 `apb update` and `apb trust approve` refused inside a run step.
- [x] 9.4 `.publish.lock` around every publication (draft debris and the
  scope move's live-claim check know it); `commit_fault` removed.
- [x] 9.5 `approval::scripts_verdict`, the one decision over imported
  scripts, asked by the gate, `approve_version`, `approve_written` and
  the version listing.
- [x] 9.6 The versions route takes `scope`; the global page lists the
  versions.
- [x] 9.7 `apb validate --scope global` without a store; the negatives of
  an id only the global store holds, `remove_scripts` paths and
  `--scripts-dir` trees; the MCP and CLI tests keep to mapping and answer
  shape.

## 10. Review round 2: who approves scripts (design D7)

- [x] 10.1 Red tests first, then the rule: `policy_file::trust` (the
  `trust:` section, `AgentScriptApproval`, default `deny`, a project only
  narrowing, a file that does not read denying; the doctor line names
  it), and in `versioning::approval` the `Approver`, `ScriptsAsk::Save`,
  `ScriptsVerdict::PersonRequired`, `ApproveError::PersonRequired`,
  `person_command` and `scripts_to_approve`; `approve_version` records
  the approver's origin.
- [x] 10.2 Core tests (`bundle_test`):
  `an_update_with_scripts_waits_for_a_persons_approval_of_its_digest`,
  `an_agent_approves_scripts_only_where_allowed_and_as_itself`,
  `an_approval_recorded_before_the_rule_keeps_its_effect`,
  `an_imported_version_with_scripts_is_a_persons_to_approve`; the
  section's unit tests in `policy_file` (`trust_tests`).
- [x] 10.3 MCP: `playbook_approve` asks as an agent under the setting in
  force at its root and answers `script_approval_needs_a_person` with
  the version, digest, scripts and `command`; an update's instruction
  names `playbook_approve` only where allowed. Tests (`scope.rs`, the
  pinned flow replaced): `an_agents_approval_of_updated_scripts_is_refused_by_default`
  (the run gate still refuses, acknowledged),
  `an_agent_approves_updated_scripts_where_the_machine_allows_it`,
  `a_projects_policy_cannot_let_an_agent_approve_scripts`,
  `an_imported_versions_scripts_follow_the_same_rule`; `policy_test`
  `playbook_approve_needs_the_digest_of_imported_scripts` refused by
  default. The code joins `MACHINE_CODES` and its fixture by the writer.
- [x] 10.4 CLI: `apb trust approve` is the person's at an interactive
  terminal (the scripts listed, the id typed through
  `consent::ask_typed`) and the agent's without one. Tests
  (`phase9_cli_test`, the pseudo-terminal helper moved to `common`):
  `trust_approve_of_imported_scripts_without_a_terminal_is_an_agents`,
  `trust_approve_of_imported_scripts_at_a_terminal_is_a_persons`.
- [x] 10.5 A path named twice in `scripts` or `remove_scripts` is refused
  before the overlay (`playbook_update_refuses_a_script_path_named_twice`).
- [x] 10.6 Docs: GUARDRAILS.md "Who approves scripts", HOWTO-authoring,
  MCP.md, CLI.md, llms.txt, the 1.1.0 release notes, CLAUDE.md and
  AGENTS.md; the live specs. All gates again.

## 11. Review round 3: the script-approval rule fails closed (design D7)

- [x] 11.1 The threat model and the invariant in D7 and GUARDRAILS.md "Who
  approves scripts", with every approval path and every way the waiting
  state could clear, each with the mechanism that holds it.
- [x] 11.2 A run step never approves: `apb_mcp::tools::approve_playbook`,
  shared by MCP `playbook_approve` and `apb trust approve`, refuses a
  `StepCaller` run step whatever the setting; an update made from a run
  step names the person's command only. Test (`scope.rs`, under `allow`):
  `a_run_step_never_approves_scripts_whatever_the_setting`.
- [x] 11.3 The typed id at a terminal stays the person signal (rejected
  finding: a program driving a terminal already has the user's shell);
  the docs say so.
- [x] 11.4 `policy_file::agent_script_approval` holds a redirected config
  dir to the default one's `policy.yaml` (the stricter holds; a default
  dir that cannot be named or does not read denies). Tests:
  `policy_file::trust_tests::a_redirected_config_dir_is_held_to_the_default_ones_setting`,
  `scope.rs` `a_redirected_config_dir_alone_does_not_let_an_agent_approve_scripts`,
  `phase9_cli_test`
  `trust_approve_of_imported_scripts_without_a_terminal_is_an_agents`;
  the tests that allow agents make their config dir the default one.
- [x] 11.5 The import record fails closed (`versioning::import_record_in`,
  `ImportRecord`): a sidecar that does not read, or `created_by: import`
  without its record, holds the version; a save on top of such an
  unapproved base is refused; the move of `current` and the version
  listing read the same. Test (`bundle_test`):
  `an_import_record_that_cannot_be_told_holds_the_version`.
- [x] 11.6 Docs: GUARDRAILS.md, MCP.md, CLI.md, HOWTO-authoring, the 1.1.0
  release notes, CLAUDE.md and AGENTS.md, the live spec. All gates again.
