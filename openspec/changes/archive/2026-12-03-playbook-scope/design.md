# Design: playbook-scope

Line numbers are those of main after `failure-gate` merged (PR #326,
2026-12-03), the base of this change. Find every site by the name given
here; a line is a hint. `failure-gate`'s design
(`openspec/changes/archive/2026-12-03-failure-gate/design.md`) holds the
incident and the findings P1, P2 and P6; the findings below are the rest.

## Findings

| Problem | Verdict | Evidence at the base |
|---|---|---|
| P3 a run and get, update, list and validate resolve one id differently | documented behaviour against the contract | `playbook_run` takes `scope` (`crates/apb-mcp/src/server/args.rs` `PlaybookRunArgs`, line 79; the match in `server/run.rs` `playbook_run_for`, line 378, answers `unknown_scope`). `playbook_get`, `playbook_list` and `playbook_validate` open `Registry::open(root)` (`crates/apb-mcp/src/tools/playbook.rs` lines 59, 136, 308, through `tools/mod.rs` `open`); `playbook_update` (line 27) checks `root/.apb/playbooks/<id>` by hand and saves through `save_definition_by(root, ..)`. The catalog marks the collision (`crates/apb-mcp/src/catalog.rs` `apply_shadowing`, line 104); get and update do not. |
| P4 a global playbook cannot be read, updated, listed or validated through MCP or the CLI | documented behaviour against the contract | `playbook_approve` takes `scope` (`args.rs` `PlaybookApproveArgs`, line 884; `tools/trial.rs` `approve_playbook`, line 381, through `scope_parent`, `tools/mod.rs` line 70, whose unknown value is a plain `ToolError::Engine`); the four tools do not. The CLI has no update (`crates/apb-cli/src/main.rs` `enum Command`, line 142); `List` is a unit variant (line 271) and `run_list` (`crates/apb-cli/src/run.rs` line 257) needs a project (`util.rs` `open_registry`); `run_validate` (line 286) hard-codes `PlaybookOrigin::Project`, the eval suite and scenario paths under `root/.apb/playbooks` and the preflight calls; `export_cmd` (`manage.rs` line 431) calls `bundle::export_bundle(root, ..)` (`crates/apb-core/src/bundle/mod.rs` line 115), which opens the project registry and writes `scope: "project"`. `apb make-global` refuses `global_id_taken` (`crates/apb-mcp/src/promote/plan.rs`). |
| P5 an update cannot change scripts, and nothing says it keeps them | documented in code only | a save carries the base's scripts (`crates/apb-core/src/versioning/mod.rs` `create_version_impl` line 165, `VersionScripts::CarryFrom`); `save_definition_by` (line 419) passes `imported_scripts: None`; the description of `playbook_update` (`server/playbook.rs`) and `docs/HOWTO-authoring.md` do not say it; MCP has no bundle tool. |
| P7 a failed global run offers no patch | the gap `failure-gate` left on purpose | `RunView::repair_with` (`crates/apb-engine/src/run_view/repair.rs` line 107) answers `WHY_NOT_GLOBAL` for `RunScope::Global`, so `next_action/repair.rs` `actions` offers no `patch_playbook`; `next_action/command.rs` renders no line for a patch (line 357), and the CLI and the dashboard name MCP and the project editor instead (`crates/apb-cli/src/actions.rs` line 36, `web/src/lib/NextActionsPanel.svelte` line 254). |
| F1 `apb validate` cannot validate a global playbook | defect | P4 |
| F2 `apb list` says "no playbooks in .apb/playbooks" while the global store holds some, and fails outside a project | defect | `run.rs` `run_list` |
| F5 the descriptions of `playbook_get` and `playbook_update` do not say the id is the project copy, nor that an update carries the scripts | defect | `server/playbook.rs` |

What exists to build on:

1. The global store has the layout of a project's `.apb`
   (`<config_dir>/playbooks/<id>/<version>/`, `current` with its history,
   `meta/<version>.yaml`); `crates/apb-core/src/store.rs` `resolve` opens it
   with `Registry::open_dir`, and `global_playbooks_parent` names it.
2. Writers that already take a store parent and an origin:
   `versioning::validate_in`, `floor_key_in`, `write_provenance_in`,
   `create_draft_in_by` (a global capture) and `write_version_in` (the
   shipped defaults). `FloorKey::global(id)` keys the global launch floor.
3. The import path: `bundle::import_bundle` checks a bundle
   (`check_bundle`: format, id, every script decoded and checked by
   `bundle/scripts.rs` `import_scripts`: the path rule, case-folded
   collisions, a file used as a directory, the entry count, the per-file
   and total sizes) before anything is written, records
   `ImportProvenance`, and writes through `save_imported`. A bundle read
   from no file already has a defined digest: `PlaybookBundle::digest(None)`,
   "over its canonical JSON" (`bundle/mod.rs`).
4. The approval of an imported version by its exact digest
   (`versioning/approval.rs`: `pending_import` reads
   `imported.scripts`, `approve_version` is store-agnostic), enforced by
   `gate::check_import_approval` on every start, trial and child, and
   already reached with a scope by `playbook_approve` and `apb trust
   approve --scope`.
5. `failure-gate`'s repair: `RepairView` (`scope`, `patchable`,
   `why_not`), the `patch_playbook` action (`next_action/repair.rs`), the
   one command renderer (`next_action/command.rs` `render`, filling
   `NextAction.command` in `next_action/mod.rs` `for_surface`), the CLI's
   action lines (`apb-cli/src/actions.rs` `lines`) and the dashboard's
   `commandLine` snippet, whose `patch_playbook` branch links the project
   editor.
6. `apb version list|use|history --scope global` already reads and moves a
   global playbook's `current`: the rollback of a global update.

## Decisions

### D1: one scope rule, and an explicit scope on the playbook tools

**Decision.** An id without `scope` is the project copy, on every tool.
`playbook_get`, `playbook_list`, `playbook_validate` and `playbook_update`
take `scope: Option<String>`, `project` (the default) or `global`, and
resolve the id in that store only.

`crates/apb-mcp/src/tools/mod.rs` gains:

1. `pub(crate) fn unknown_scope(value: &str) -> Value`, the one place the
   answer is built: `{ "error": "unknown_scope", "detail": "scope must be
   \"project\" or \"global\", got `<value>`" }`, the answer `playbook_run`
   gives today (a payload, not a tool error).
2. `pub(crate) enum ScopeArg { Store(Scope, PathBuf), Unknown(Value) }`
   and `pub(crate) fn scope_arg(root: &Path, scope: Option<&str>) ->
   Result<ScopeArg, ToolError>`: `None` and `project` give
   `(Scope::Project, <root>/.apb)`, `global` gives `(Scope::Global,
   global_playbooks_parent())` (`ToolError::Engine("no global config
   dir")` when it does not resolve), any other value `Unknown(unknown_scope(v))`.

`playbook_run_for` keeps its own origin match and calls `unknown_scope`
for the refusal; `approve_playbook` moves from `scope_parent` to
`scope_arg`, so the six tools with a playbook `scope` answer an unknown
value the same way. `scope_parent` stays for capture, templates and
memory, unchanged. The `unknown_scope` row of `MACHINE_CODES`
(`server/freeze_tests.rs`) names `apb_mcp::tools::unknown_scope` once the
literal moves there; the fixture line `mcp unknown_scope` is unchanged.

Argument structs in `server/args.rs`: `PlaybookGetArgs` gains `scope`;
`playbook_list` gets its own `PlaybookListArgs { workspace, scope }`
(`WorkspaceArg` is shared with other tools); `playbook_validate` gets
`PlaybookValidateArgs { id, workspace, scope }` (it uses `PlaybookIdArgs`
today); `playbook_update` gets `PlaybookUpdateArgs { id, yaml, scope,
scripts, remove_scripts }` (`PlaybookWriteArgs` stays for
`playbook_create`), with `scripts: Option<Vec<ScriptArg>>`, `ScriptArg {
path: String, content: String, executable: Option<bool> }` and
`remove_scripts: Option<Vec<String>>` (D3). Each `scope` field carries
the doc `PlaybookRunArgs.scope` has.

Answers:

1. `playbook_list` keeps its array; each entry is the `PlaybookSummary`
   with `scope` inserted by the tool (the core struct, shared with HTTP
   and the CLI, is not changed). A missing global store lists nothing.
2. `playbook_get` reads through `Registry::open_dir` of the store and
   carries `scope`. With `detail: full` it also carries `scripts`, the
   files under the returned version's `scripts/` (`content::read_tree_files`
   with the default limits), each `{ path, sha256, bytes, executable,
   content }`, `content` the UTF-8 text of a file of at most 1 MiB and
   absent otherwise, with `content_omitted: "binary"` or `"too_large"`:
   what a driver reads before it changes a script (D3). The candidate
   block (`add_candidate`) is a project playbook's only and is left out
   for a global id. `estimate: true`
   gives, for a global id, the estimate a global start computes:
   `tools::budget::playbook_estimate` takes the scope and, for `global`,
   resolves the playbook with `apb_core::store::resolve` and calls a new
   `apb_engine::run_estimate::for_resolved_playbook(resolved, execution)`
   (`EstimateTarget::for_resolved` with no overrides, then `estimate`
   over the execution root), the same pair `budget::check_resolved` uses
   before a global start.
3. `playbook_validate` validates with the store's origin
   (`PlaybookOrigin::Global` for global, so V14 applies) and runs
   `preflight::missing_references` with that origin and the store's
   version dir; the answer carries `scope`.
4. `playbook_update`: D2 and D3.

**Alternatives.** *The run's scope as the default.* Cost: get and update
take no run id. *Refuse an ambiguous id until `scope` is given.* Cost:
every caller of a project copy of a shared id breaks without a change of
its own. *Every tool with a scope answers `unknown_scope`.* Cost: capture,
templates and memory change their refusal shape for no repair need.

### D2: a new version of a global playbook is an update

**Decision.** The save path takes a store. `versioning` gains

```rust
/// A playbook store: the parent of its `playbooks/` directory and the
/// origin its definitions are validated and floored as.
pub struct PlaybookStore { pub parent: PathBuf, pub origin: PlaybookOrigin }
impl PlaybookStore {
    pub fn project(root: &Path) -> Self;      // <root>/.apb, Project
    pub fn global(parent: PathBuf) -> Self;   // the global store's parent, Global
    pub fn playbooks_dir(&self) -> PathBuf;   // parent/playbooks
}
```

(the caller passes `apb_core::store::global_playbooks_parent()`;
`versioning` does not call `store`, which keeps the module graph free of
a new cycle).

`create_version_impl`, `finish_version`, `write_with_import`,
`approve_written` and `unchanged_import` take `&PlaybookStore` instead of
`root`, and use `store.playbooks_dir()`, `validate_in(&store.parent,
store.origin, ..)` (instead of `validate_playbook(root, ..)`, the same
check for a project), `floor_key_in(&store.parent, store.origin, id)` and
`write_provenance_in`. The move of `current` keeps going through
`current::move_current` on the store's playbook dir, so the pointer lock,
the intent file and the history line are that store's.

New public entries:

1. `pub enum SaveScripts { Carry, None }`: `Carry` carries the base's
   scripts (today's save), `None` writes the version without scripts
   (`imported_scripts: Some(&[])`, no import record).
2. `pub struct SaveRequest<'a> { yaml, base_version: Option<&'a str>,
   version_override, make_current, channel, scripts: SaveScripts }` and
   `pub fn save_definition_in(store, id, &SaveRequest) -> Result<Saved,
   _>`: what `save_definition_by` does today over any store, then
   `approve_written`. `base_version: Some(v)` pins the write to `v`
   (below). With `SaveScripts::None` the "unchanged" answer also requires
   the compared version to hold no script (`same_scripts(.., &[])`).
   `save_definition_by(root, ..)` keeps its signature and today's
   behaviour as the project wrapper (`base_version: None`,
   `SaveScripts::Carry`).
3. `pub fn save_imported_in(store, id, yaml, base_version,
   version_override, make_current, scripts, provenance, channel)`;
   `save_imported(root, ..)` stays the project wrapper (`base_version:
   None`, `SaveChannel::Person`).

A pinned base (`base_version: Some(base)`, which only an update passes)
means, in `create_version_impl`, `unchanged_import` and the "unchanged"
check of `save_definition_in`:

1. the playbook directory and `<base>` must be there when the write
   starts, else `NotFound(<id>@<base>)` and nothing is written: a pinned
   write never creates a playbook;
2. the version is numbered from `<base>` (`next_minor_version` over the
   existing versions), carries `<base>`'s scripts when it carries any and
   copies `<base>`'s layout;
3. `current` moves only while it still names `<base>`
   (`MoveCurrent { expected_from: Some(Some(base)), .. }`); a move refused
   `stale` returns a `VersioningError::Conflict` saying the current
   version moved from `<base>` to the version it names while the update
   was written and the new version was kept, not current; the version
   stays as a save that does not move `current` leaves it;
4. "unchanged" compares the request with `<base>`: equal while `<base>` is
   still `current` answers `unchanged` with `<base>` and writes nothing;
   equal while `current` names another version is the same conflict,
   nothing written.

A pinned base is a version number, as `MoveCurrent::expected_from` is: it
detects an update or a move of `current`, not a delete of the playbook
while the write runs. A save racing a delete can recreate the id's
directory today, and the update keeps that behaviour rather than adding a
second identity for a playbook directory; what it must not lose holds
there too, since a changed script tree carries its import record before
its version is published (D3).

The tool layer has one update entry shared by MCP and the CLI,
`apb_mcp::tools::playbook::update(root, &UpdateRequest, channel) ->
Result<Value, ToolError>` with `UpdateRequest { id, yaml, scope:
Option<&str>, scripts: UpdateScripts }` and `enum UpdateScripts { Keep,
Change { write: Vec<BundleScript>, remove: Vec<String> },
Tree(Vec<BundleScript>) }` (`Keep` without either MCP list, `Change` from
MCP's `scripts` and `remove_scripts`, `Tree` from `--scripts-dir`). In
order it:
resolves `scope_arg` (an unknown value returns its answer, nothing
written); refuses an id with the reserved prefix `apb-` with
`apb_core::bundled::reserved_id_message` (shipped content changes only
through apb's own install path; the message says to save a copy under an
own id; a `ToolError::Conflict`); answers `NotFound` when the store
holds no `<id>` directory or no `current`; reads that `current` once as
the base; then writes as D3 routes it, every write pinned to that base
(`base_version: Some(base)`).

The answer is `{ id, version, scope }`, with `unchanged: true` when
nothing was written, and D3's approval members whenever the version it
names waits for a digest approval.
`playbook_update` (channel `SaveChannel::Agent`) and `apb update` (D4)
call it. `apb make-global` is unchanged: it stays the move of a project
playbook and keeps refusing `global_id_taken`.

What the catalog shows meanwhile: a global update without scripts is
approved by `approve_written` when its carried scripts are vouched, so the
global copy stays active and approved; a changed script tree leaves
it unapproved until its digest is approved, and `apply_shadowing` then
prefers an active, approved project copy of the same id. The rollback of
a global update is `apb version use <id> <version> --scope global`. The
HOWTO says both.

**Alternatives.** *Unban `make-global` for an existing id.* Cost: it would
overwrite every version and the history of the global playbook with the
project copy. *Pass `root` and an origin flag.* Cost: every helper would
rebuild the store path twice and the floor key could drift from it.

### D3: an update can change scripts

**Decision.** `playbook_update` takes `scripts`, the files to write over
the base's scripts (`ScriptArg { path, content, executable }`, `content`
UTF-8 text, `executable` absent means false; a path the base holds is
replaced, another one added), and `remove_scripts`, paths of the base's
scripts to delete; every other script of the base is carried, so a
binary or a large script the driver does not touch survives. `apb update
--scripts-dir <dir>` gives the whole new tree instead: the regular files
under `<dir>`, an empty directory meaning none. A path is relative to the
version's `scripts/` directory, as a bundle entry's is: the entry
`check.sh` is the file a node runs as `scripts/check.sh`. A driver reads
the scripts it changes with `playbook_get` `detail: full` (D1).

`tools::playbook::update` builds the resulting tree from the base it read
(D2): the base's scripts (`bundle::read_scripts_dir` of
`<base>/scripts`, none when it has no `scripts/`), each `scripts` entry
written over its path, each `remove_scripts` path deleted; or the
`--scripts-dir` tree as given. A `remove_scripts` path the tree does not
hold, or a path in both lists, is refused (`ToolError::Conflict`, nothing
written). It then routes:

1. `UpdateScripts::Keep`, or a resulting tree equal to the base's (the
   same paths, bytes and executable bits): a save carrying the base's
   scripts (`SaveScripts::Carry`), with the approval rule of a save;
2. an empty resulting tree: a save without scripts (`SaveScripts::None`)
   and no import record: nothing is left for a digest to cover
   (`pending_import` needs a script), so `approve_written` approves it as
   a YAML save;
3. any other tree: `bundle::update_with_scripts`.

A changed tree is written by the import path, from a bundle apb
assembles from the update. `apb_core::bundle` gains

1. `BundleScript::from_text(path, content, executable)` (base64 of the
   UTF-8 bytes) for the MCP entries;
2. `pub fn read_scripts_dir(dir) -> Result<Vec<BundleScript>,
   ScriptsError>`, the body of today's `export_scripts` over any
   directory, refusing a `dir` that is not a directory
   (`export_scripts(version_dir)` keeps its own "no `scripts/` exports
   none" case, then calls `read_scripts_dir(&version_dir.join("scripts"))`);
3. `pub fn update_with_scripts(store, id, yaml, base: &str, scripts:
   Vec<BundleScript>, channel) -> Result<Saved, BundleError>`, which
   builds `PlaybookBundle { apb_bundle: 2, id, version: "", playbook:
   yaml, layout: None, scripts, origin: None }` (the whole tree), runs
   `check_bundle` on it (every check an import of a file makes: the path
   rule, case-folded collisions, a file used as a directory, the entry
   count and the sizes, before anything is written), and writes through
   `save_imported_in(store, id, yaml, Some(base), None, true,
   ImportedScripts::Bundle(&files), &provenance, channel)`.

The provenance is the import record of that bundle, every existing field
with the meaning it has today:

| Field | Value | Why it is true |
|---|---|---|
| `created_by` | `import` | the version is written by the import path |
| `imported.bundle_digest` | `bundle.digest(None)` | the digest the import path defines for a bundle read from no file: over its canonical JSON |
| `imported.file_name` | absent | the bundle was no file |
| `imported.source_id`, `source_version` | the id, `""` | what the bundle declared; an empty version lets the store assign the next minor one of the base, as a save does |
| `imported.source` | absent | no exporter wrote the bundle |
| `imported.scripts`, `digest`, `imported_at_ms` | as every import writes them | |
| `imported.update` (new) | `{ by, base_version }` | names what assembled the bundle |

`ImportProvenance` gains one field,
`#[serde(default, skip_serializing_if = "Option::is_none")] pub update:
Option<UpdateOrigin>` with `UpdateOrigin { by: String, base_version:
String }`: `by` is `agent` (`SaveChannel::Agent`) or `person`
(`SaveChannel::Person`), `base_version` the version number `current`
named when the update read it, the one the write is pinned to
(`NewVersion.base_version`), whatever `current` names meanwhile. Its doc
says it is set only for a bundle a playbook update assembled and is
absent for `apb import`. Nothing reads it to decide: the approval rule
reads `imported.scripts`, as before.

The record is in place before the version is. Today a version is
published by one rename and its sidecar is written after it, so a crash
in between leaves a version holding scripts and no import record, which
an explicit start could run on an acknowledgement (the same holds for
`apb import`). `commit_version_dir` gains `record: Option<&VersionProvenance>`:
when `Some`, its publication closure, which `floor::publish` runs under
the floor lock every version publication on the machine takes, refuses
an existing target with `AlreadyExists` (the taken-number path that bumps
the version), writes the record as `meta/<version>.yaml` with
`atomic_write`, makes it durable with `fsutil::sync_dir` of `meta/` (and
of the playbook directory when this write created `meta/`), the pattern
the floor store uses for its own file, then renames; a failed rename
removes that record. `create_version_impl` and
`create_run_patch_version` pass the provenance they will write whenever
it carries an import record (the request's own or the inherited one,
`digest` still empty), `write_version_in` passes `None` (shipped content
has no import record), and `finish_version` then rewrites the record with
the stamped digest. A crash after
the record and before the rename leaves a record for a version that does
not exist: the next version apb writes under that number writes its own
record over it, and until then it can only hold, never free, a version
of that number.

The trust rule of changed scripts is the import's, for every channel: the
version is never approved by the write, `pending_import` holds it, every
start, trial and child of it is refused
`imported_scripts_require_approval` until an approval names its exact
digest, and `acknowledge_untrusted` does not bypass it. An apb 1.0.0 that
reads such a version holds it the same way, because the rule it checks is
the same unchanged `imported.scripts` record; a later YAML save on top of
it keeps the record (`inherited_import`) until the approval.

Every answer of `update` names the approval the version it returns
needs: when `approval::pending_import` holds that version (with its trust
digest now, `LoadedPlaybook::trust_digest`), the answer carries `scripts`
(that list: path, sha256, bytes, executable), `approval:
"digest_required"`, `digest` and `instruction`; this holds for a version
just written, for an `unchanged` answer, and for a YAML save on top of a
version still waiting. No answer reads `imported.digest`.

Who approves is D7: a person by default, an agent only where the machine
allows it. The answer of an update carries the person's `command` (`apb
trust approve <id> [--scope global] --version <version> --digest
<digest>`), and its `instruction` names `playbook_approve` only where an
agent may approve; `apb update` prints the scripts and that command. The
version is not approved by the update itself, through any channel: the
CLI cannot tell who wrote the files of the directory, and the approval is
the step where the exact content is named, as after `apb import`.

The description of `playbook_update`, `docs/HOWTO-authoring.md` and
`docs/MCP.md` say what an update keeps, what `scripts`,
`remove_scripts` and `--scripts-dir` change, and how changed scripts are
approved.

**Alternatives.** *Write `created_by: import` with a digest over the YAML
and the scripts* (the first draft). Cost: `bundle_digest` would hold a
digest of no bundle. *Truthful provenance in a new field read by
`pending_import`* (`created_by: user` plus the field). Cost: apb 1.0.0
reads only `imported.scripts`, so it would start the version on a plain
acknowledgement. *`create_with_scripts`.* Cost: no import record, a
required version, always current, the person's channel: an agent's
scripts would run on an acknowledgement and skip the agent floor check.
*A `scripts` list that replaces the whole tree over MCP.* Cost: a driver
fixing one script must send every other one back, and loses a binary
one it cannot send as text. *Approve a person's update in the same
command.* Cost: the CLI cannot tell who wrote the directory; a separate
approval command keeps the one place a person names a digest.

### D4: the CLI reads and writes a scope

**Decision.** `crates/apb-cli/src/util.rs` gains `parse_scope(&str) ->
Result<apb_core::scope::Scope, ExitCode>`, printing `--scope must be
project or global` and exiting 2 (the words of `apb run`).

1. `apb update <id> <file> [--scope project|global] [--scripts-dir <dir>]
   [--json]` (`Command::Update`, new module `crates/apb-cli/src/update.rs`
   `update_cmd`): reads the YAML file, reads `--scripts-dir` with
   `bundle::read_scripts_dir` (an empty directory removes the scripts),
   and calls `apb_mcp::tools::playbook::update` with
   `SaveChannel::Person` at an interactive terminal outside a run step
   (`StepCaller::from_env().describe().is_none()`) and
   `SaveChannel::Agent` otherwise. It prints `updated <id> (<scope>) to
   <version>` or `<id> (<scope>): unchanged at <version>`, and for a
   version written with scripts the scripts and the approval command
   (`import_preview::print_approval_hint`, which takes the playbook dir
   and the scope and adds `--scope global` for a global one); `--json`
   prints the answer instead. Exit 0 when written or unchanged, 2 on any
   refusal (an unknown scope, an id the store does not hold, a reserved
   id, a validation error, a loosened launch floor, a refused script).
2. `apb list [--scope project|global]` (`Command::List { scope }`):
   `global` lists the global store through `Registry::open_dir` and needs
   no project (a global store that does not exist prints `no global
   playbooks` and exits 0); `project` (the default) behaves as today and, when it lists
   nothing while the global store holds playbooks, adds the line `the
   global store holds <n> playbook(s): apb list --scope global`.
3. `apb validate [<id>] [--scope project|global]`: `global` validates
   over `Registry::open_dir` of the global store with
   `PlaybookOrigin::Global`, the eval suites and scenarios under
   `<global parent>/playbooks/<id>`, `missing_references` with that origin
   and version dir, and the profile models of that store; the project
   findings (`preflight::findings`) run only when the current directory
   is a project.
4. `apb export <id> [--scope project|global] [--version] [--out]`:
   `bundle::export_bundle_in(store, id, version)` writes `origin.scope`
   from the store's origin; `export_bundle(root, ..)` stays the project
   wrapper.

`apb import` stays project-only: a global playbook's scripts change
through `apb update --scope global --scripts-dir`.

### D5: the patch action of a global run

**Decision.** This builds on `failure-gate`'s repair:

1. `RepairView::repair_with` stops answering `WHY_NOT_GLOBAL` (the
   constant and its re-export in `run_view.rs` are removed): `patchable`
   is `why_not.is_none()`, where `why_not` keeps, in order, external data,
   the reserved id and the unreadable scope. A global run whose id is not
   reserved and that did not read external data is patchable.
2. `next_action/repair.rs` gives `patch_playbook` the argument
   `given("scope", &repair.scope)` after `id`, and after `yaml` the
   optional `scripts` (hint: `the scripts to write over the version's
   scripts, each path relative to scripts/, when the cause is in a
   script; remove_scripts deletes one`); its reason becomes `patch the
   <scope> playbook `<id>`: read it with playbook_get, change <what>,
   write a new version with playbook_update, both with scope <scope>`, and
   the `yaml` hint `the corrected definition: read the current one, its
   scripts included, with playbook_get detail full and scope <scope>,
   change <what>`. MCP needs no new mapping (`tools/actions.rs`
   `tool_path` passes `scope` through), and the call it renders reads as
   `PlaybookUpdateArgs`.
3. `next_action/command.rs` renders the patch: `apb update
   --scope=<scope> <id> <file>`, `<file>` a placeholder, so the line is
   not runnable as printed (`runnable: false`).
4. The CLI drops its special case (`apb-cli/src/actions.rs` `lines`): the
   patch prints its command like every action.
5. The dashboard (`NextActionsPanel.svelte` `commandLine`) shows, for a
   `patch_playbook` whose given `scope` is `project`, the editor link and
   then the command line; for `global`, the command line and no editor
   link: the editor (`#/edit/`, `PlaybookEdit.svelte`) reads and writes
   the project copy, and the global playbook page stays read-only.

The supervisor's patch of a global run stays refused
`patch_global_unsupported`; the driver's patch is `playbook_update` with
the scope.

### D6: release 1.1.0

This change is the last before 1.1.0, so it carries the release: the
workspace version and the six exact internal pins of `Cargo.toml` become
`1.1.0`, `Cargo.lock` follows through cargo, the install examples that
name the current version (`crates/apb-cli/README.md`, `docs/INSTALL.md`)
name `1.1.0`, and `docs/release-notes/v1.1.0.md` (started by
`failure-gate`) gains this change's section and corrects its own line
that offered the patch to project runs only. The tag is not part of the
change.

### D7: who approves scripts

**Decision** (the owner's, settled in the implementation's review round
2; the threat model, the invariant and items 7 to 9 settled in review
round 3). By default scripts an import or an update wrote are approved
only by a person. A setting on the machine can let an agent approve them,
for full autonomy.

**Threat model.** Like the launch floors and the signed stores, the rule
guards against mistakes and against agents acting through apb's surfaces:
MCP tools, the CLI, a run step. It does not guard against a process that
already has the user's shell and filesystem: such a process can run any
code directly, without apb, or write the trust store, a sidecar or a
`policy.yaml` itself, so no rule inside apb can hold it. A terminal
confirmation (the typed playbook id) is the person signal every
person-only CLI command in apb uses (`apb review`, `apb publish approve`,
`apb passkey`, `apb trigger`, `apb connector approve`); a program that
drives a terminal already has the user's shell and is outside the model.
An environment variable an agent sets for a CLI it runs (`APB_CONFIG_DIR`,
`XDG_CONFIG_HOME`, `HOME`) is inside it: it is an argument to apb's
surface, not a write the agent makes itself.

**Invariant.** A version whose scripts need a digest approval runs only
after an approval of that exact digest recorded through a person's
channel, or through an agent's channel where the machine's own policy
allows it; a run step never approves. "Needs a digest approval" is
decided from the version's import record, and a record that cannot be
told counts as needing one.

Every approval path, and what holds it:

| Path | Approves such scripts | Held by |
|---|---|---|
| `apb trust approve --digest` at an interactive terminal outside a run step, after the scripts are shown and the id typed | yes, recorded `locally_approved` | `Approver::Person` from `approver_here` (`launch::at_terminal`, `consent::ask_typed`); the digest checked by `approve_version` |
| `apb trust approve` without an interactive terminal (or a terminal that cannot be asked) | only under `allow`, by the digest, recorded `agent_generated` | `Approver::Agent(policy_file::agent_script_approval)`, then `scripts_verdict` |
| MCP `playbook_approve` | the same | the same |
| Any of them from a run step (`APB_RUN_ID` or `APB_HOST_TASK` set) | never, whatever the setting | `StepCaller` in `apb_mcp::tools::approve_playbook`, the one approval path of every surface (the CLI also refuses before it asks) |
| An agent channel whose config dir is redirected away from the default one | only when the default config dir's `policy.yaml` allows it too | `policy_file::agent_script_approval` (item 8) |
| A save's own approval of the version it wrote | never | `ScriptsAsk::Save` |
| The dashboard, the HTTP API | no approval of a version at all | no route |
| `acknowledge_untrusted` on a start | never stands in | the run gate asks `ScriptsAsk::Run` |

Every way the waiting state could clear, and what holds it:

| Way | Result | Held by |
|---|---|---|
| An approval of the exact digest through a path above | clears, as intended | the table above |
| An approval recorded earlier for the same digest (the same YAML and scripts) | clears: a recorded approval counts, whoever recorded it | `TrustStore::is_approved`; `apb trust revoke` takes it back |
| A script or the YAML edited after the approval | does not clear: the digest changes | the trust digest covers the YAML and every script |
| A save on top of the waiting version (dashboard, MCP or CLI update, supervisor patch, a format-1 import carrying `current`) | does not clear: the new version keeps the import record | `inherited_import` |
| The same save when the base's record cannot be told | refused (`VersioningError::Conflict`) until the base is approved | `inherited_import` (item 9) |
| Moving `current` (`apb version use`, a promotion) | does not clear; the move reports `awaiting_approval` | the run gate; `current::awaits_approval` |
| Copying to another store (`apb make-global`), the trash and its restore, a bundle export and import | does not clear: the sidecar moves with the version, and an import writes a new record | `scope_move`, trash, `import_bundle` |
| The sidecar exists and does not read or parse | does not clear: waits as if it listed scripts | `import_record_in` (item 9) |
| The sidecar reads `created_by: import` without its `imported` block | does not clear, the same | `import_record_in` (item 9) |
| The sidecar removed entirely | clears to the rule of a version written by hand: it still needs an ordinary approval or an acknowledgement to run | outside the model: removing a file is a filesystem act, and a version with no sidecar cannot be told from one a person wrote by hand |
| A redirected config dir with `allow`, used by an agent's CLI | does not clear | item 8 |
| The trust store or a `policy.yaml` written directly | outside the model | a filesystem act |

1. One rule, in `versioning::approval::scripts_verdict`, for every version
   whose scripts need a digest approval, however they got there: an
   import of a bundle and an update alike. `ScriptsAsk::Approve` names its
   approver (`Approver::Person`, or `Approver::Agent` with the setting in
   force where the agent works); an agent where the setting is `deny` is
   `ScriptsVerdict::PersonRequired`, named digest or not, and
   `approve_version` refuses it `ApproveError::PersonRequired` with the
   version, the digest and the scripts. A person, or an agent where the
   setting is `allow`, still has to name the digest. A save's own approval
   is `ScriptsAsk::Save`, which never clears such scripts.
2. A person: `apb trust approve` at an interactive terminal (stdin and
   stderr terminals, `/dev/tty` open) outside a run step. For a version
   holding such scripts and named by its digest, the command lists the
   scripts and the digest (`approval::scripts_to_approve`) and asks the
   person to type the playbook's id (`consent::ask_typed`, as other
   person-only commands); another answer approves nothing. Recorded
   `LocallyApproved`. A terminal that cannot be asked counts as none.
3. An agent: MCP `playbook_approve`, and `apb trust approve` without an
   interactive terminal. Refused `script_approval_needs_a_person` with the
   version, the digest, the scripts, the `command` the person runs
   (`approval::person_command`) and a sentence saying so, unless the
   setting allows it; then recorded `AgentGenerated`, never as a person's.
   Without a terminal `apb trust approve` of any version is the agent's.
   Inside a run step `apb trust approve` stays refused whatever the
   setting.
4. The dashboard offers no approval of a playbook version, so it is no
   approving channel; its version history keeps showing the command.
5. The setting: `trust.agent_script_approval: allow | deny` in
   `policy.yaml` (`policy_file::trust`, resolved by
   `Policies::agent_script_approval`), default `deny`. The machine's file
   sets it, a project's only narrows it (the stricter wins, so a
   project's `allow` changes nothing), and a file that does not read
   denies. `apb doctor`'s policy line names it.
6. The run gate is unchanged: it asks `ScriptsAsk::Run`, whose answer is
   the trust store's, so approvals already recorded keep their effect and
   `acknowledge_untrusted` still does not bypass it.
7. A run step never approves, on any surface and whatever the setting:
   `apb_mcp::tools::approve_playbook`, the one approval path MCP
   `playbook_approve` and `apb trust approve` share, refuses a caller
   whose `StepCaller` names a run (`APB_RUN_ID`) or a host task
   (`APB_HOST_TASK`) with the refusal the CLI and every other person's
   decision use (`StepCaller::refusal`, a tool error over MCP, exit 2 on
   the CLI). The answer of an update made from a run step names the
   person's command and says a run step never approves, never
   `playbook_approve`.
8. The setting is read for agent channels only (a person's approval never
   reads it), and with the protection the launch check gives a redirected
   agent channel (`gate::launch::effective_for`): where the config dir is
   redirected away from the default one (`APB_CONFIG_DIR`,
   `XDG_CONFIG_HOME` or `HOME`; `config::config_dir_redirected`), the
   default config dir's `policy.yaml` is read too and the stricter holds,
   so `allow` counts only when the default dir allows it as well; a
   default dir that cannot be named, or whose file does not read, denies.
   It is one function, `policy_file::agent_script_approval`, so MCP, the
   CLI and the update's instruction agree. The launch check's one
   carve-out, the config dir an `apb eval` hands its cases, needs no twin:
   a case is an `apb run` whose steps are run steps (item 7), so nothing
   in a case approves.
9. The import record fails closed (`versioning::import_record_in`, the
   one reading `scripts_verdict`, `inherited_import` and the move of
   `current` share): a sidecar that exists and does not read or parse, or
   that reads `created_by: import` without its `imported` block (an import
   and an update with changed scripts both write `created_by: import`), is
   `ImportRecord::Unknown`, which waits like a record listing scripts and
   shows the scripts as they are now. A sidecar that names no import, or
   none at all, keeps the rule of a version written by hand. A save on top
   of a version whose record is unknown and not approved is refused,
   since the new version could carry no record; once a person approves
   the base by its digest, the save goes through.

**Alternatives.** *A per-project setting that can allow.* Cost: a repository
the agent can write would carry its own permission. *A confirmation an
agent cannot drive (a passkey, a signed-in dashboard session) for the
approval.* Cost: a new person channel for one action, against a threat
(a program driving the user's terminal) that already has the user's shell
and can run the scripts without apb. *Refuse every agent approval under a
redirected config dir.* Cost: an agent in a setup the person redirected
on purpose (a sandbox, a test) could not approve even where the default
dir allows it; holding the setting to the default dir's file closes the
same hole. *A signed import marker
beside the sidecar.* Cost: a new store for a deletion that is a
filesystem act outside the model; the fail-closed reading covers the
damage the model includes (a file that does not read, a block that is
gone). *Revoke approvals
agents recorded before.* Cost: playbooks that ran yesterday stop for a
decision nobody asked the person to make again; `apb trust revoke` does
it for one digest. *A dashboard approval.* Cost: a new person channel
(signed-in session, passkey) for one action; the terminal command covers
it.

## Crash windows and races

1. A version that carries an import record (a script update, an import,
   or a save on top of an unapproved one) has its record written before
   its rename, under the floor lock (D3); a crash in between leaves a
   record for a version that does not exist, which holds and never frees.
   A failure (not a crash) after the rename removes the version and its
   record, as today.
2. Before every rename, `floor::publish` raises the launch floor to the
   new version's declaration under its lock; a crash or a failed rename
   after the raise leaves the floor stricter than any version. This is
   today's behaviour for every save, it fails safe (stricter, never
   looser), and a person lowers a global floor with `apb launch floor
   <id> --global --lower-to <policy>`.
3. A crash after the record is final and before the move of `current`
   leaves a recorded version `current` does not name; the pointer's own
   intent file covers a crash inside the move.
4. An update reads `current` once and pins its write to it (D2 "A pinned
   base"), so the version's base, its carried or overlaid scripts and
   `imported.update.base_version` agree; another update that moves
   `current` meanwhile makes this one's move refuse `stale` (its version
   kept, not current, holding its import record when its script tree
   changed). A playbook missing when the update starts is not found; a
   delete of the playbook while the update writes, or a delete and a
   recreate of the same id, is the race every save has with a delete
   today (D2, the paragraph after "A pinned base"), accepted: the version
   it leaves is still held by its import record when its scripts
   changed.
5. An approval names the digest the person saw; a script changed after
   the update digests differently and is refused `digest_mismatch`.

## Compatibility

1. The MCP tool schemas (`crates/apb-mcp/tests/fixtures/mcp-tools-1.0.json`):
   optional `scope` on `playbook_get`, `playbook_list`, `playbook_validate`
   and `playbook_update`, and optional `scripts` (items `path`, `content`,
   `executable`) and `remove_scripts` on `playbook_update`, added by the
   freeze writer. No
   existing argument object gains a required member; `required` of the
   four tools is unchanged.
2. The machine codes: one new code, `script_approval_needs_a_person`
   (D7), added to `MACHINE_CODES` and its fixture line by the freeze
   writer. `unknown_scope` keeps its fixture line; its `MACHINE_CODES` row
   names the new producer. The reserved id
   refusal is a `ToolError::Conflict` carrying
   `bundled::reserved_id_message`, the text every create path already
   gives. `digest_required` in the update answer is a value of
   `approval`, not a refusal head, and is a frozen code already.
3. The result contracts (`mcp-results-1.0.json`): the patch action's new
   argument is `next_actions[].arguments.scope`, a key the `run_wait`
   failed variants already freeze through `rerun_from_run`; the value of
   `repair.why_not` for a global run changes, and values are not frozen.
   `playbook_get`, `playbook_list`, `playbook_validate`, `playbook_update`
   and `playbook_approve` have no frozen result variant; their new keys
   (`scope`, `scripts`, `approval`, `digest`, `instruction`) join none.
   The `patch_playbook` action's optional `scripts` is a `fill` entry,
   no `arguments` key.
4. The playbook store (`crates/apb-core/tests/fixtures/store-1.0/`):
   `ImportProvenance` gains the optional `update`, absent at its default,
   so every 1.0 sidecar reads and writes as before. The fixture is
   extended through `store_freeze_test::write_freeze` with one more
   version of the frozen `imported` playbook, written with one script by
   the import path, not made current, whose sidecar carries `update`; its
   expectation reads the sidecar and that `pending_import` holds the
   version; no existing file changes.
5. Older binaries: a version a 1.1 update wrote with scripts reads in apb
   1.0.0 as a version imported from no file, and 1.0.0 holds it for the
   same digest approval. A global version a 1.1 update wrote without
   scripts reads like any saved version. Nothing in a run's journal or
   files changes.
6. Not frozen and changed: the CLI's text (`apb update`, the `--scope`
   flags, the patch line), the generated TypeScript (`UpdateOrigin`, the
   `update` member of `ImportProvenance`), the dashboard. The tool
   descriptions change for the four tools; the wire test pins only
   `playbook_catalog` and `run_status`, and the duty text is unchanged, so
   no transcript is re-recorded and TIER0 stays byte-identical.

## Size

About 61 changed files: apb-core 10 (fixture included), apb-engine 6,
apb-mcp 13 (fixture included), apb-cli 10 (its README included),
apb-server 1, web 5, docs 8, `Cargo.toml` and `Cargo.lock` 2, this change
6. Smaller than the 80 aimed at; no other known problem belongs to this
release.

## Review record

Reviewed with `failure-gate`, four rounds before this change's own
closure pass; its items were settled there (round 1 items 5 and 6, round
2 items 4 to 6, round 3 item 5, round 4 items 5 and 8), except round 3
item 4, left open on purpose and settled here by D3 (the provenance of a
script update). This change's own rounds follow.

### Round 1

Codex judged D3's provenance truthful and the gate downgrade-safe for a
completed write. Dispositions:

1. BLOCKING, a crash between the version's rename and its sidecar lets an
   explicit start run unrecorded scripts on an acknowledgement. Fixed:
   the import record is written before the rename, under the floor lock
   (D3 "The record is in place before the version is"; spec "A version is
   never published without its import record"; task 3.2).
2. BLOCKING, a whole-list `scripts` cannot fix one script safely, and
   `playbook_get` returns no script bytes. Fixed: `playbook_get` `detail:
   full` returns the scripts (D1 item 2); over MCP `scripts` writes over
   the base's and `remove_scripts` deletes, the rest carried (D3); the
   patch action offers `scripts` as optional (D5).
3. MAJOR, an `unchanged` answer to a script update has no fresh
   `imported.digest`. Fixed: the approval members come from
   `pending_import` and the trust digest of the version answered, for a
   written and an unchanged version alike; no answer reads
   `imported.digest`.
4. MAJOR, `imported.update.base_version` can be false under concurrent
   updates. Fixed: an update reads `current` once and pins its write to
   it (`SaveRequest.base_version`, `save_imported_in`'s base), so the
   recorded base is the one written on.
5. MAJOR, the floor raise before the rename is a durable write the crash
   account left out. Recorded (crash item 2): today's behaviour for every
   save, it fails stricter, and `apb launch floor --global --lower-to`
   lowers it.
6. MAJOR, the freeze fixture recorded a script the version did not hold.
   Fixed: the fixture version is written by the import path with its
   script, and its expectation asserts that `pending_import` holds it
   (task 6.1).
7. MINOR, `apb list --scope global` without a global store. Fixed: it
   prints `no global playbooks` and exits 0 (D4 item 2, a spec scenario,
   task 4.1).

### Round 2

Codex resolved round-1 items 2 to 7 and kept item 1 open. Dispositions:

1. BLOCKING, round-1 item 1 still open: the record written before the
   rename is not durable, since `atomic_write` does not sync `meta/`.
   Fixed: the record is synced with `fsutil::sync_dir` of `meta/` (and of
   the playbook directory when `meta/` is new) before the rename, the
   pattern the floor store uses (D3; spec "made durable").
2. MAJOR, the pinned import's "unchanged" check compared with `current`.
   Fixed: with a pinned base it compares with the base, and answers
   `unchanged` only while the base is still current; otherwise a
   conflict, nothing written (D2 "A pinned base" item 4).
3. MAJOR, a delete between the read and the write recreated the playbook
   on a deleted base. Fixed: a pinned write refuses a missing playbook or
   base, and staging no longer creates directories above its own, so a
   playbook deleted meanwhile is not recreated (narrowed in round 3: the
   staging rule is dropped, item 1 stays). The move of `current` is now a compare and set on
   the base through the existing `MoveCurrent::expected_from`, which also
   keeps a concurrent update's move (item 3; spec "An update writes on
   the version it read").
4. MAJOR, the spec gated every non-empty `scripts` list while a resent
   base tree is a save. Fixed: the gate names a changed, non-empty tree.
5. MINOR, staging always creates `scripts/`. Fixed: the tests expect an
   empty `scripts/` for a version without scripts, as every such version
   has today.

### Round 3

Codex resolved round-2 items 1, 8, 10 and 11, kept item 9 open and
raised two majors; no blocking finding, the last round. Dispositions:

1. MAJOR, round-2 item 9 still open: non-recursive staging does not stop
   a deleted playbook directory from being recreated (`stage_definition`
   and the sidecar's `atomic_write` create parents too). Narrowed rather
   than extended, after the deletion rule drew a major in two rounds: the
   non-recursive staging is dropped and the change promises only that a
   playbook or version missing when the update starts is not found. A
   delete racing the write is the race every save has with a delete
   today, accepted, and safe for scripts because the import record lands
   before the version (D2, the paragraph after "A pinned base"; crash
   item 4; spec "An update writes on the version it read").
2. MAJOR, a delete and recreate of the same id and version defeats a
   pin by version number. Accepted with the same reason: the pin and
   `MoveCurrent::expected_from` compare version numbers by design, a
   second identity for a playbook directory is out of proportion to the
   race, and `imported.update.base_version` is documented as the number
   `current` named when the update read it, which stays true.
3. MAJOR, `update_with_scripts` returns `BundleError`, which `ToolError`
   does not convert. Fixed: task 3.5 adds `From<BundleError> for
   ToolError`, mapping `Versioning` and `Registry` through their existing
   conversions, so a refused move answers the conflict.

## Review of the implementation, round 1

What the review of the implemented change moved, beyond the specs above:

1. A pinned write that loses `current` returns
   `VersioningError::CurrentMoved { kept, detail }`, records no approval
   of the kept version, and `playbook_update` answers it as the payload
   `{ error: "conflict", id, scope, version, detail }` with the kept
   version's approval members; `apb update` prints the kept version and
   exits 2. A failure to read the approval state after a write keeps the
   answer of the write with `approval: unknown` and the reason.
2. `imported.update.by` names the channel (`mcp`, `terminal`,
   `cli_unattended`, `UpdateVia`), never a person: an agent can type at a
   terminal, so the name carries no trust meaning and nothing decides by
   it.
3. `apb update` and `apb trust approve` are refused inside a run step.
4. Every version publication takes the playbook directory's
   `.publish.lock` from the check that its number is free to its rename,
   so two publications take turns also where no config dir gives the
   floor lock, and no publication writes over or removes another's
   import record. The test-only fault point is gone: the crash outcome
   is tested on the state it leaves.
5. Every decision about scripts an import or an update wrote is
   `versioning::approval::scripts_verdict` (the run gate, `approve_version`
   behind every approval surface, the automatic approval of a save, the
   version listing). Who may approve such scripts was left to the owner;
   round 2 settles it (D7).
6. `GET /api/playbooks/<id>/versions` takes `scope`, and the dashboard's
   global page lists a global playbook's versions read-only.
7. `apb validate --scope global` without a global store validates nothing
   and exits 0, as `apb list --scope global` lists nothing.

## Review of the implementation, round 2

1. BLOCKING (security review), an agent could write scripts (MCP
   `playbook_update` with `scripts`, `apb update --scripts-dir`, or `apb
   import` of a bundle it made) and approve them itself
   (`playbook_approve` with the digest, `apb trust approve --digest`
   without a terminal), so code ran on the machine without a person; the
   test that pinned the flow (`scope.rs`) is replaced. Fixed by the
   owner's decision, D7: a person approves by default, an agent only
   where the machine's `policy.yaml` sets `trust.agent_script_approval:
   allow`, recorded as the agent's. The negative tests came first: an
   agent's MCP approval refused by default, allowed with the machine
   setting, a project's setting unable to allow, `apb trust approve`
   without a terminal refused and at a terminal accepted after the typed
   id, an import's scripts under the same rule, the run gate still
   refusing an unapproved digest, an approval recorded earlier still
   counting.
2. MINOR (Codex), two `scripts` entries with the same path were overlaid,
   the last one winning, and could answer `unchanged`. Fixed: a path
   named twice in `scripts` or in `remove_scripts` is refused before the
   overlay, and nothing is written.
