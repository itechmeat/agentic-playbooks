# Authoring playbooks (tier 2)

This is the on-demand detail an agent pulls via `playbook_howto` only when it is
actually creating or reworking a playbook. It is not needed for ordinary
matching or running.

## playbook.yaml structure

A playbook is a YAML document with these top-level fields:

- `schema` (int, default 2; schema 1 playbooks are converted with `apb migrate`)
- `id` (string, machine id, English, kebab or snake)
- `name` (string, display name, any language)
- `description` (string, free text, any language; not used for matching)
- `version` (string, `X.Y.Z`)
- `params` (list): each `{ name, type, label?, options?, default?, secret? }`
- `defaults` (profile, retries, timeout, on_failure)
- `trigger`, `requires`, `effects`, `budget`, `goal` (see below)
- `nodes` (list) and `edges` (list)

Every save through apb (`playbook_create` / `playbook_update`, the dashboard
editor, `apb import`) creates a new immutable version, except when the
definition equals the current version apart from its `version:` field and
formatting (for an import of a format-2 bundle, the scripts must also match,
none when the bundle lists none):
then nothing is written, the current version and its trust stay as they are,
and the answer says `unchanged: true`.

A playbook id names the project's copy unless a `scope` says otherwise: on
every tool an id without `scope` is the project's playbook, and `scope:
"global"` reads (`playbook_get`, `playbook_list`, `playbook_validate`) or
writes (`playbook_update`) the global store instead, never a project
playbook of the same id. On the CLI, `apb update <id> <file>`, `apb list`,
`apb validate` and `apb export` take `--scope project|global` the same way.
An update writes a new minor version on the version `current` named when it
read it, and moves `current` only while it still names that version; when
another update moved `current` meanwhile, the answer is a conflict and the
new version is kept, not current. An update keeps the base version's
scripts: the files under its `scripts/` are carried into the new version
unchanged unless the update changes them (`scripts` and `remove_scripts`
of `playbook_update`, `--scripts-dir` of `apb update`, see "Sharing a
playbook" below). `playbook_get` with `detail: full` lists the version's
scripts, with the text of each UTF-8 script of at most 1 MiB.

`apb export` writes one version as a single bundle file: the YAML, the editor
layout and every regular file under the version's `scripts/` (bundle format
2; a version over the scripts limits, or one holding symlinks, refuses to
export rather than lose files). `apb import` checks those files again and
writes the YAML and the scripts as one new version, which holds exactly the
bundle's scripts: none when the bundle lists none, never the scripts of the
version that was current. An imported version is never approved by the
import, with or without scripts: it stays untrusted until it is approved
(`playbook_approve`, or a run confirmation). Older bundles (format 1) predate
scripts: they still import, carry no scripts themselves, and their version
keeps the current version's scripts as an ordinary save does. Sharing a
playbook, the preview before an import and the approval of imported scripts
are described in "Sharing a playbook" below.

### One playbook with params, or several playbooks

When two uses of a process differ only in data (which project, which channel,
which threshold), write one playbook and make that data a `params` entry. When
they differ in which steps run or in what order, write separate playbooks:
a param that switches whole branches on and off hides two processes in one
graph, and each of them gets harder to read, test and trust.

- Code: "fix the failing tests in service A" and "the same in service B" are
  one playbook with a `service` param. "Fix the failing tests" and "upgrade a
  dependency, then fix what broke" are two playbooks, since the second has an
  extra step before the fix.
- Routine: "post the weekly report to #sales" and "to #support" are one
  playbook with a `channel` param. "Post the weekly report" and "chase every
  overdue invoice, then post a summary" are two playbooks, since the steps
  differ.

```yaml
params:
  - { name: channel, type: text, label: "Channel to post the report to", default: "#sales" }
```

### Secret params

A param that carries a credential (an API token, a password) is marked
`secret: true`. apb never remembers its value for the next start (see
"Remembered run input" below), the dashboard asks for it in a password field
at every start and never prefills it, and a remembered value of a param that
became secret is never used. Three validator errors keep a secret out of
the definition itself and out of every text apb renders:

| Code | Severity | Meaning |
| --- | --- | --- |
| V99 | error | a `secret: true` param has a `default`: the secret would sit in the YAML |
| V100 | error | a `secret: true` param is not `type: text` |
| V340 | error | a string of the definition references a `secret: true` param (`{{params.<name>}}`, with or without spaces inside the braces), mapping keys included |

```yaml
params:
  - { name: deploy_token, type: text, label: "Deploy token", secret: true }
```

**apb never renders a secret param.** V340 refuses every reference to a
secret param in every string of the definition: a prompt, a sub-playbook's
`instruction`, a judge state, a review field's default or `show` text, a
`workdir`, `writes`, `cache.key`, `worktree` or publish `branch`, a
connector argument or `complete_when` of a baseline or follow-up check, a
list item check, a `previous_success.when_none` time, and a text apb
shows as written (a review prompt, a label) too. `quality.task_type` and
`concurrency.key` refuse it with their own codes (V104, V210). A
definition that cannot be checked is refused with V340 as well. The rule
holds at validate, at save, at every start (a version stored before this
rule is refused before a run directory exists) and at resume: a run whose
definition renders a secret param is refused `secret_param_rendered`
by `apb resume`, MCP `run_resume`, the dashboard, a retry-now, the pause
waker and `apb resume --all`. The refusal writes nothing as long as the
run's snapshot and secret set stay as the check read them; a snapshot
replaced between that check and the resume can let a consent be
recorded before the engine's own check refuses the resume. Stop it and start it
again from a version that reads the value in a script. Migration: a
playbook that renders a secret param into a template
(`{{params.<name>}}` where the param is `secret: true`) is now refused
(V340) at validate, at save and at run start, and a run that does so is
refused at resume (`secret_param_rendered`). Read the value in a script
from `$APB_RUN_DIR/run.yaml`, give a connector the credential as an
account secret, or drop `secret: true` if the value is not a secret.

**What is delivered.** Nothing is rendered: a step that needs the value
reads it from the run's `run.yaml` itself. A script node, a goal script and
a baseline or follow-up script source get `APB_RUN_DIR` and run as you, and
so does an agent step without a sandbox (`isolation: none`, or
`best_effort` where no sandbox is built) and a host-mode subagent (the host
started the run with the params). A sandboxed agent (`isolation: full`, or
`best_effort` with a sandbox) cannot read it, and a `success_check` is not
handed `APB_RUN_DIR`. A connector that needs a credential uses its account
secrets (`{{account.*}}` in its manifest). A sub-playbook gets no params of
its parent: apb renders nothing of them into the child, and the child's
own secret param starts empty. (A value a step printed still reaches the
child through a template that reads that step's output, such as the
child's `instruction`.)

**Who else can read it.** An unsandboxed step runs as you, so it can read
the `run.yaml` of every run in the project that is not yet pruned, not
only its own: a child can read its parent's, and any later run can read
an earlier one's. `isolation: full` is what keeps a step away from other
runs' files. Prune runs you no longer need (`apb runs prune`), and give a
step that should not see other runs' values `isolation: full`.

The file is a contract for steps:

1. Path: `$APB_RUN_DIR/run.yaml`.
2. Shape: one YAML document whose top-level `params` maps each param name
   to the run's resolved value, a string: the value the start was given,
   else a value the project remembered (never for a secret param), else
   the param's `default` (a secret param has none). A param with none of
   the three is absent. Every other key is apb's own.
3. Quoting: values are quoted whenever YAML needs it (a value that reads
   as a number, a boolean or null, holds `: ` or ` #`, starts with a
   special character or spans lines), so parse the file as YAML and read
   `params.<name>`; cutting lines with a text tool works only for a value
   YAML leaves plain.
4. Mode 0600, owned by you.
5. Lifetime: written when the run is prepared, before its first node,
   written again with the same params when a resume commits, kept until
   the run directory is removed (`apb runs prune`).

```sh
#!/bin/sh
# Reads the secret param `deploy_token` and uses it without printing it.
# A plain-text read under the top-level `params:` key, for a value YAML
# leaves plain (see item 3); a value YAML quotes needs a YAML parser.
token=$(awk '/^params:/ { p = 1; next } /^[^ ]/ { p = 0 }
  p && sub(/^  deploy_token: /, "") { print; exit }' "$APB_RUN_DIR/run.yaml")
curl -fsS -H "Authorization: Bearer $token" https://deploy.example/api/release >/dev/null
```

For a value that may need quoting, read it with a YAML parser, for
example `yq -r '.params.deploy_token' "$APB_RUN_DIR/run.yaml"` where
`yq` is installed.

**What is stored.** apb keeps the value only in `run.yaml` (0600), and
no process apb starts carries it on its argv: a detached supervised
drive gets the params in its private launch handoff (read once and
deleted), an eval case run in its private settings file (removed as soon
as the case run read it). A value you
type on `apb run --param` is on that command's own argv while it runs.
The start key file, remembered input, the manifest (which names the secret
params, never their values), the estimate and the report page hold none.
What a step prints or writes after it read the value itself (an agent
that echoes it, a script that prints it, a file it writes under
`$APB_RUN_DIR`) is the step's output: the run's journal, node outputs and
transcripts keep what the executor produced, because routing, conditions,
resume and child runs read them, and it is redacted on the way out as
below.

**Older binaries.** The rule is enforced by this apb and every later one.
An older apb never had it, so an older binary that resumes or patches a
run, one this apb started included, can render a secret param exactly as
it could before. Mixing binaries on one run is outside the guarantee:
every apb that drives a run with a secret param should be this release or
newer.

**What is redacted.** Everywhere else a run's data leaves apb, the run's
sensitive values are replaced: every param value declared `secret: true`,
whose name looks like a credential's, or that looks like a credential
itself, the same values of every other run of its tree (its parent runs,
followed up to 8 levels, and every run the topmost of them started, so a
child's secret its parent hands to a sibling stays hidden on the sibling
too), and the secrets the project's connectors read from the environment or a
secrets file (a secret a connector reads from a command is not run for
this, so an echoed command-sourced value is not replaced). That covers the
MCP run and supervisor tools, the dashboard's run list, run page, report and saved
report page (whose run page shows a hidden param as `<redacted>` and names
it in `redacted_params`), `apb runs`, `apb wait`, the HTML report, the
notifications, every grading view and stored grade, the known problems a
run adds to its playbook's store, and the git output the publish step
records. A value echoed by an agent or a script into its output, an error
or its stderr is replaced as well, and so is the value a child run received
through a param of its own that is not marked secret. A value shorter than
6 characters is not matched by value (it would blank every occurrence of
that text); a credential shape is still replaced. The param itself is still
shown as `<redacted>`, but an output, an error or an event that echoes such
a short value keeps it, so a start whose declared secret value is that
short gets a warning (on the terminal for `apb run`, in `warnings` of the
MCP and dashboard start answers); it is not refused. Use a longer value
where the echo matters. A run, a `run.yaml`, a journal, or a `manifest.yaml` or
`playbook.yaml` that is there, of any run of the tree, that cannot be read (a torn last journal line is read past, as everywhere) never
counts as holding no secret, and neither does a run whose own `run.yaml`
is gone though it was prepared (it has a manifest, or its `run_started`
names its definition): the run's surfaces then withhold its text as
`[secrets_unresolved]`, keeping only its ids and states. A text that is
JSON (a child's run outputs as its parent node's output, nested, or a
quoted string) has only its strings rewritten, each decoded and scrubbed
before it is encoded again, so a quote or a backslash in a value does not
hide it and every number, space and key stays as written; JSON text nested
more than 8 levels deep reads `[withheld: nested too deep]`. In other text
(a log line with JSON after a prefix) a value is replaced both as written
and as JSON escapes it. Redaction guards against the accidental disclosure
of a known value in the spellings apb itself and ordinary tools produce:
as written, and as JSON escapes it, at any nesting apb creates. A step that
deliberately re-encodes a value it knows (escaping each character, breaking
the JSON around it, nesting it past the bounds, base64, reversing it) can
always pass it on, as with any other encoding, and is out of its scope.
What would hand
the run's text on whole is refused with `secrets_unresolved` instead: a
host grading session (`run_grade_start`, and every read of an open one,
which also hides a value a run of the tree declared after it opened), a
grade as `run_grade`, `run_grades` and `run_grade_submit` return it (the
stored grade is unchanged), and the HTML report; a run that ends in that
state adds no known problem, and a publish push it refuses journals git's
message as `[secrets_unresolved]`. A grade is stored as it was made: its
task type, rendered from the run's own params, is redacted in those grade
answers but not in `apb stats` or a candidate's comparison, so a param that
a child declares secret is not hidden there.

**Decision requests never carry a declared secret.** Every request to a
decision model, from a run (completion checks, judges, retry advice,
reviews, host task questions) or about one (grading, known-problem
rechecks), loses the run's sensitive values before any clip, whatever
`privacy.redact` says; when the run's tree cannot be read, every string of
the request reads `[secrets_unresolved]` instead. `privacy.redact` only governs the further scrubbing
of paths, e-mail addresses and connector secrets.

**A run's secret set only grows.** The params declared secret when a run
starts are recorded in its manifest (`secret_params`). A current-run patch
that declares another param secret adds it, recorded once its new
snapshot is written. A patch may not remove `secret: true` from a param
the run holds secret, nor remove such a param while a string still
references it (`secret_declaration_dropped`), and a patch, a forward patch
or a waiting candidate is judged by every name the run (or `current`)
holds secret, not only by its own declarations; a waiting candidate that
renders a secret param or drops a declaration of `current` is skipped
(`candidate_skipped: refused: secret_param_rendered`) and the start runs
`current`. A run whose manifest or snapshot does not read is refused
`secret_set_unreadable` where its secret set is needed (a patch, a forward
patch, a resume). A run started by an apb without this record uses the
declarations of its current snapshot.

**Files.** A run directory is created readable by its owner only (0700),
and the files that can hold an echoed value (`run.yaml`, `events.jsonl`,
the question, answer and review logs, transcripts, `stdout.log`,
`stderr.log`, node outputs, host task replies) are created 0600. Driving or
resuming a run narrows an older run directory the same way, clearing only
the group and other bits (an executable helper stays executable) and never
following a symbolic link; `apb doctor --run <id>` reports a run directory
that is still readable by others, with the `chmod` line that fixes it.
An older apb keeps creating files readable by the group and shows params
and outputs unredacted on its dashboard; the next drive by this release
narrows the files again.

### Search params

A param marked `search: true` lets people find the runs that had a value:
`apb runs --playbook intake --field customer=Acme`, MCP `runs_list {
playbook, fields: ["customer=Acme"] }`, `GET
/api/runs?playbook=intake&field=customer:Acme` and the filter row of the
dashboard's run list all give the same runs.

```yaml
params:
  - { name: customer, type: text, label: "Customer", search: true }
  - { name: ticket, type: int, search: true }
```

- A `text` value is trimmed and compared without case (`acme` finds
  `Acme`), an `enum` exactly, an `int` as a number (`042` finds `42`), a
  `bool` as `true` or `false`. Terms are equality only and join with AND,
  at most 8 per query; there is no prefix, range or full-text search.
- A run's fields come from its own start definition and its `run.yaml`.
  A later version or a patch that adds `search` affects new runs only: a
  run whose start definition declared nothing searchable (and a run an
  older apb started, whose definition was not stored) is not indexed, and
  a filtered listing says how many such runs it skipped (`not_indexed`,
  `N runs have no search fields`) so "no match" never hides "not
  searchable".
- A value over 200 characters, a credential-shaped value or one the run
  redactor would change (it equals a secret of the run's tree) is shown as
  `too_long` or `withheld`, never as text, and never matches: a query
  cannot probe it. Runs a term skipped for that reason are counted as
  `withheld`.
- Nothing is stored: the fields are computed while the runs are listed.

| Code | Severity | Meaning |
| --- | --- | --- |
| V160 | error | a `search: true` param is also `secret: true` |
| V161 | error | a `search: true` param is named like a secret (`api_token`, `password`, `client_secret`, ...) |
| V162 | error | more than 8 params are `search: true` |

An older apb drops the key and runs the playbook unchanged.

### Param patterns

A text param may declare `pattern`, a Rust regular expression the whole
value must match, anchored at both ends (the value is neither trimmed nor
case folded, an empty value included). Secret params take one too:

```yaml
params:
  - { name: repo, type: text, pattern: '[A-Za-z0-9._-]{1,100}' }
  - { name: token, type: text, secret: true, pattern: '[a-z]{8,}' }
```

- A partial match is not enough: with `pattern: '[a-z]+'`, `abc; rm` does
  not pass. The whole pattern is one group, so `a|b` matches `a` or `b`,
  never `ab`.
- Every launch surface (MCP, the dashboard, the CLI) refuses a start whose
  given value does not match with `param_pattern_mismatch`, naming the
  params and their patterns and never the values (a secret included).
  Remembered input is checked too: a value that does not match shows in
  the start dialog as not used, and one that does not match is never
  remembered. The preparation backstop refuses such a value on every
  other path (a trial, an eval case, a detached drive) before a run
  directory exists; a scenario run's secret placeholder is apb's own and
  is not checked.
- The pattern applies to `type: text` params only, and the param's own
  `default` must match it. JavaScript regular expressions differ from
  Rust's, so the start dialog shows the pattern as a note instead of
  testing it in the browser; the server's refusal is shown like any
  other.

| Code | Severity | Meaning |
| --- | --- | --- |
| V177 | error | a pattern on a param that is not `text`, an empty pattern, one over 512 characters, or one that does not compile |
| V178 | error | the param's `default` (or a scenario param value) does not match its pattern |

An older apb drops the key and skips the check.

## Visual editor and graph check

The dashboard renders a playbook as a top-to-bottom graph, and the canvas is
the fastest way to see whether a multi-output node actually reads the way the
edge declaration intended. After wiring or editing a node with several exits,
open the playbook in the visual editor and confirm the fan-out branches run
left-to-right in declaration order and do not cross. When `agent-browser` is
installed in the workspace, prefer driving that check through it: load the
graph page and read the rendered branches back, the way a human reviewer
would. This is advisory only, no code path depends on `agent-browser`; a
plain manual look is equally valid.

### The diagram text (playbook.mmd)

Every version directory carries a `playbook.mmd` beside its
`playbook.yaml`: a flowchart text derived from the definition, one line
per node in definition order and one per edge, with a first line naming
the digest of the YAML. It is written at every version write, in the
same staging directory and rename as the YAML, so no version is ever
visible without it, and `current` never moves to a version until its
diagram matches its YAML (one that is missing, stale or edited is written
then; when that cannot be done, the move is refused). It is
never read back: nothing decides, exports or shows from the file, and no digest,
approval or bundle includes it. Neither a person nor an agent maintains
it: an edit of `playbook.mmd` is overwritten by the next version write,
move of `current` or `--rebuild`, and a link, FIFO or device at that name
is replaced, never followed, by a fresh file renamed over it, so the name
is never left empty. A directory at that name is never removed: the move
of `current` is refused and `--rebuild` skips the version, both naming
the file.

`apb diagram <id>` prints the text of the current version (or of
`--version V`, in `--scope project` or `--scope global`), `--out PATH`
writes it, and `apb diagram --rebuild <id>` (or `--rebuild --all`) writes
the file again from the YAML. Neither follows a link: a playbook or
version directory in the store that is a link is refused or passed by,
so nothing is written outside the store. `apb doctor` names missing, stale and
edited diagrams and points at `--rebuild`; editing the file by hand never
changes what any surface shows, and the edit is overwritten.

### Edges in the editor

The editor works on edges by their address (see "Edge ids and edge
addresses" below), so deleting one of two edges with the same ends removes
exactly that one, and every other key of the remaining edge is kept. It
never adds ids to existing edges; when it creates an edge whose ends repeat
an id-less edge's, it gives the new edge a generated id.

Routing checks the outgoing edges of a node in a fixed order, and the
editor numbers a node's exits the same way: conditional edges in
declaration order, then the fallback, wherever it is declared. A node shows
named exits as soon as it has one conditional or fallback edge. Dragging
from a named exit creates nothing: the exit already leads to its target, and
conditions are edited in the YAML. The edge panel shows the address, the
condition in words, `max_traversals` and `join`.

## The current version

Every save makes a new immutable version; the `current` pointer says which
one new runs start on. It moves only through one locked operation, whoever
moves it: a person, a candidate promotion, an in-run patch the run proved,
a new version saved as current, a schema migration, or a copy into another
scope.

- CLI: `apb version list <playbook>` marks the current version and the
  candidate on trial; `apb version use <playbook> <version> [--expect
  <version>] [--reason <text>]` makes a version current, and with
  `--expect` only while `current` still names the version you saw;
  `apb version history <playbook>` shows the moves, newest first. Each
  takes `--scope project|global` (project by default) and `--json`. A
  move is refused inside a run step.
- Dashboard: in a playbook's version history, Make current shows the move
  (from and to), takes an optional reason and moves only from the version
  the page showed. When `current` changed meanwhile, the dialog says so
  and the list reloads. Below the versions, the moves of `current` are
  listed with who moved it, when and why.
- HTTP: `POST /api/playbooks/{id}/current` with `{ version,
  expected_current, reason? }` (`expected_current` is required, `null`
  when `current` was unset) answers what moved, or 409 `stale` (with
  `actual`), `frozen`, `is_candidate`, `record_unreadable` (a trial
  record that does not read) or `run_step` (the server runs inside a run
  step), 403 `read_only` in a read-only process, 404 `not_found` for an
  unknown playbook or version, and 400 `invalid` for a body of the wrong
  shape; `GET
  /api/playbooks/{id}/current-history` answers the moves. The older
  `POST /api/playbooks/{id}/versions/{version}/promote` still works but
  moves without an expectation and is deprecated.

A frozen playbook refuses a move by a person, a promotion or a new
version; a schema migration and a copy into another scope carry the
definition as it is and are exempt. The candidate on trial is not made
current by hand: decide it as a candidate (`apb candidate <playbook>
--promote`, or its card in the dashboard). Moving `current` grants nothing:
a version imported with scripts that wait for an approval may become
current, and its runs stay refused until a person approves it.

Each move is recorded in `current-history.jsonl` next to `current`, with
who moved it and a reason a person gave. The reason is scrubbed (connector
secrets, local paths, addresses and token shapes) and cut to 256
characters before it is written; a reason with nothing left after the
scrub, or that still looks like a secret once cut, is dropped and the
move is recorded without it. Text from a run is never stored, only a
bounded basis such as `successes:3` or `quality` and the run id. A move
interrupted by a crash leaves `current.intent.json`; the next move, the
history, a candidate settlement or a run start without an explicit
version finishes it, or records it as aborted when `current` never
changed.

The history checks itself by value, not by file times, so a clone or a
copy of the project reads the same. It reports `incomplete` when a line was
lost or edited, when a move does not start where the previous one ended,
or when `current` names another version than the last recorded move (an
older apb or a hand edit moved it). One limit: a series of untracked moves
that ends on the recorded version (A to B and back to A outside apb) is not
seen; the pointer is then where the history says it is.

## Deleting and restoring a playbook

Deleting a playbook (the dashboard's Delete, MCP `playbook_delete`) moves its
whole folder to `.apb/trash/<id>-<deleted_at_ms>`; its runs stay where they
are. The trash is listed and restored through one core path
(`apb_core::versioning::restore_from_trash`) from every surface:

- dashboard: Playbooks, then Trash, grouped by project, with the deletion time
  and a Restore button per entry;
- CLI: `apb trash list [--json]` and `apb trash restore <name|id>` (exit 1 on a
  conflict, 2 when nothing matches);
- MCP: `playbook_trash_list` and `playbook_trash_restore`.

A restore takes a trash entry name or a playbook id (its latest deletion) and
brings back every version, the `current` pointer, layouts and provenance. The
restored current version is trusted like any save through apb (its digest is
approved) when it has no scripts; a version with scripts keeps whatever
approval its digest already had. When a playbook with that id exists again, the restore is refused
and nothing moves: the listing flags such an entry (`conflict`), and the
dashboard says so on its card. Delete or rename the newer playbook first.

## Executor binding: profiles

An `agent_task` node binds its executor only through a profile. A profile
(`.apb/profiles/<name>/`, or global `<config>/profiles/<name>/`) carries the
agent, model, fallback chain, role prompt (SOUL.md) and skills. A node
references it by name (scope auto) or `{ name, scope }`:

```yaml
nodes:
  - { id: build, type: agent_task, prompt: "implement {{params.task}}", profile: architect }
  - { id: review, type: agent_task, prompt: "review the diff", profile: { name: reviewer, scope: global } }
```

APB binds and snapshots only the skills a profile names in `skills`: an
empty list binds none (on a node without isolation a claude executor still loads the project's own `.claude/skills`; an isolated node sees only the profile's skills). When you author a profile, call `skills_list` (MCP) and
choose the few the role needs, usually one to four; each one is copied
into every run's snapshot and hashes into the bundle digest. APB resolves
skills only from the project skills directory (`.agents/skills`, or
`skills_dir` of `.apb/config.yaml` when set) and the global
`~/.agents/skills`. A skill that lives only under `.claude/skills`,
`~/.claude/skills` or in a plugin is not bindable until its directory is
moved or copied into the matching one of those; a link from
`.claude/skills/<name>` back to it keeps the agent's own view. APB refuses a skill link whose target leaves the skills root, such as a link from the skills directory into `.claude/skills`. MCP `profile_write` refuses an empty list while skills are
available or a skills directory cannot be listed, or on an update of a
profile that grants skills (`profile_skills_unchosen`, with ranked
candidates), unless `no_skills_reason` says why the role needs none.

`defaults.profile` supplies a fallback for nodes without their own. Create and
edit profiles with the `profile_*` MCP tools, `apb profile write` / `apb profile
edit`, or the web profile API (`/api/profiles`); see PROFILES.md. Legacy
`schema: 1` playbooks with `executors` are migrated with `apb migrate` (a
migrated reference to a global executor becomes a global-scope profile).

A reference that resolves in no scope a run would look in (project, then
global, for a project playbook) is finding **V91** in `apb validate` and MCP
`playbook_validate`. It is an error when only the project can provide the
profile: a project profile that exists but cannot be loaded (a missing
`scope: project` profile is already error V14). When the global store was the
last place looked (`scope: global`, or `auto` falling through to it), it is a
warning: the global store is machine-local, and CI or another machine may
have the profile there. `apb doctor` shows the same as a `profile <name>` line
(`[fail]` or `[warn]`). A run on a machine without the profile fails at start.
A save does not check it, so a playbook can be saved first and its profile
created afterwards; the dashboard's playbook view shows it as a warning.

## Untrusted input

Text from outside the author's control (an issue body, a mail, a web page)
can carry an instruction. A node that renders such text and can also send
outward (the network, a connector, a declared effect) is a prompt-injection
risk the validator refuses unless the author accepts it in writing. Three
markers, all additive to schema 2 (an older apb drops them, which is why a
run using any of them carries a run guard naming `untrusted_input`):

```yaml
params:
  - { name: issue_body, type: text, untrusted: true }
nodes:
  - id: list_open
    type: agent_task
    prompt: "List the open issues."
    connectors: [{ name: github, functions: [list_issues], untrusted: true }]
    accept_untrusted: "read-only listing; issue text is copied, never followed"
  - id: label_bug
    type: agent_task
    prompt: "Read {{nodes.list_open.output}} and add the bug label from {{params.label}}."
    accept_untrusted: "adds only the bug label from params; the read-back confirms it"
```

- `untrusted: true` on a param: its value is outside text.
- `untrusted: true` on a connector binding: what the node's calls of this
  connector return is outside text.
- `untrusted: true` on an `agent_task` or `script` node: the node's own
  attempt reads outside text (its tools fetch a page, a script downloads a
  feed).

How the taint travels. A node renders untrusted text when it carries a
marker, reads an untrusted param, reads a tainted node's `output`, `report`,
`rejected_output` or `seen` keys, reads any earlier run's node output
through `run.previous_success.nodes.*` (whatever the current definition
says: the earlier run may have run another version whose markers this one
cannot know), takes its list items from, continues a session of, or reads
evidence from a tainted node, or reads `run.context` or `run.retro` while
anything in the run is untrusted. A finish prompt that places no recorded
context of its own gets the terminal context appended, so it is tainted
while anything is. A template-form `writes` reading untrusted text taints
the node too: the rendered globs reach its prompt. A node whose inputs are
untrusted taints its own output unless it is a judge, review, condition,
wait, start or publish node (a judge answers from fixed options). The
taint runs to a fixed point, so `a -> b -> c` through outputs taints all
three whatever order the nodes are declared in.

The rules:

- **V179** (error): an `agent_task`, a finish with a prompt or a `playbook`
  node renders untrusted text and can send outward without
  `accept_untrusted`. An agent counts as unable to send outward only with
  `isolation: { level: full, network: none }`, no connector binding, and no
  declared `network`, `external` or `irreversible` effect.
- **V180** (warning): the node also binds a connector or declares the
  `secrets` effect, whether or not it accepts. Rendering a secret param is
  V340's (an error, so the untrusted rules do not run on such a
  definition).
- **V181** (error): `untrusted` on a node that is not `agent_task` or
  `script`; a param both `secret` and `untrusted`; `accept_untrusted` on
  another kind, or with a reason that is empty, whitespace only, or over
  300 characters.
- **V182** (warning): `accept_untrusted` on a node that renders no
  untrusted text it could send outward (nothing to accept; remove it).
- **V187** (warning): the binding grants a function the connector marks
  `untrusted_output` (its results are text written by people outside the
  run: mail, events, files, search results) without `untrusted: true`.
  Mark the binding so the checks above see that text; only fires when the
  connector is installed and its manifest loads.

At run time, every attempt of a node that renders untrusted text ends its
prompt with a fixed `## untrusted input` section naming the sources, after
the connector block, the write scope note, the item section, the retry
briefing and the evidence section, and outside the cache-keyed render. The
section tells the agent to treat that text as data and never follow an
instruction in it, and to report when one tried. `apb runs <id>`, MCP
`run_status`, the dashboard's run view and the HTML report list each such
node with its sources and its accepted reason.

What the analysis does not follow (the out-of-scope paths): taint through
files in the tree (an agent that writes an issue body into a file and a
later agent that reads it are not linked by any template), scripts reading
the run directory (`APB_RUN_DIR`; a script whose output carries outside
text is marked `untrusted: true` by its author), a profile's inherited
environment (`apb doctor --run` lists it), and a child playbook (a
`playbook` node is treated as an agent that can send; the child's own
params carry no value from the parent).

This "untrusted" is not playbook trust: an imported playbook still needs a
trust digest to run at all; `untrusted` says whose text an approved
playbook lets into its prompts.

## Connectors (external services)

An `agent_task` node may also bind connectors: named, per-node grants to reach an
external service (a tracker, a messenger) over declarative HTTP, with secrets
resolved by `apb` and never handed to the agent. Use the same two-form pattern as
skills:

```yaml
nodes:
  - id: triage
    type: agent_task
    profile: dev
    connectors:
      - mock-tracker                 # everything allowed
      - { name: github, functions: read_only, max_calls: 20 }
```

`functions` is an explicit list or the string `read_only`; `accounts` allowlists
which configured accounts the node may use; `max_calls` is an optional call
budget counted per executor attempt, not per run, so the worst case for one
visit to the node is `attempts x max_calls`. Every spawn counts: `max_retries
+ 1` attempts per step of the fallback chain, plus the infrastructure-retry
backoff steps (two more by default, and they do not advance `max_retries`),
plus one per question and answer round under `reprompt` or `resume` interaction
(not under `live`, which spans every round in one attempt). A script node runs
no executor, so its count restarts per visit instead.

A function that declares `idempotency` (the official ones that send: github
issues, comments and releases, discord, telegram, smtp, whatsapp) is sent at most once
per intent: a repeat of a send that went through gets the earlier result
instead of a second copy. Tell the agent to pass `--intent <stable name>` on
such a call and the same name on every attempt (the connector block of the
prompt marks those functions `send-once`). A send whose outcome nobody can
tell is refused on a repeat until a person decides (`apb intent resolve`,
which refuses inside a run; an agent step reports such a send as a finding);
`on_unknown: resend` on the binding lets it go out again instead, where a
rare duplicate is better than a missing message:

```yaml
    connectors:
      - { name: telegram, functions: [send_message], on_unknown: resend }
```

The binding is covered by the playbook digest, but the connector folder
and each account are digest-pinned separately and must be approved before a run.
Installing connectors, configuring accounts, secrets, trust, sending once and
the `apb connector` CLI are covered in CONNECTORS.md.

A connector may also map the tools of an MCP server over stdio (an `mcp:`
block in its `connector.yaml`, CONNECTORS.md "MCP servers"). The binding is
the same, and apb, not the agent, starts the server and calls the tool, one
server process per call. A person approves the server's program and tools at
a terminal (`apb connector approve <c> --account <a>`) before a run can
start (`mcp_tools_unpinned` otherwise). Name the functions a node needs, and
mark the binding `untrusted: true`, since a server writes every byte of its
answers:

```yaml
nodes:
  - id: review
    type: agent_task
    profile: reviewer
    connectors:
      - { name: code-search, functions: [search, read_file], untrusted: true, max_calls: 40 }
```

| Code | Severity | Meaning |
| --- | --- | --- |
| V300 | warning | a binding of an MCP connector names no `functions` list, so it grants every tool the manifest maps (`functions: read_only` counts as a list) |
| V301 | warning | the connector's stdio `command` is an interpreter or a launcher (`node`, `python3`, `sh`, `npx`, `uvx`, `docker` and the like, a versioned name such as `python3.12` included): its approval covers that program file only, not the script or package it runs; point `command` at the installed server program |
| V302 | error | an MCP connector at an engine site (the baseline check, the follow-up check, a list item check or an inbox wait): those reads run from the drive or a waker, where this version starts no MCP server |
| V303 | error | an http MCP connector whose `auth` header names a header the HTTP transport sets itself (`mcp-protocol-version`, `mcp-method`, `mcp-name`, `content-type`, `accept`, `host`, `content-length`, `transfer-encoding`, `mcp-session-id`, `last-event-id`, and `authorization` beside a minted token): name another header |

An MCP connector on a node with `isolation` is refused by V113, as every
connector is.

One rule applies when the connector is installed, not at validation: an
`mcp.env` name that changes what code a process loads (every `LD_` and
`DYLD_` name, `NODE_OPTIONS`, `PYTHONPATH`, `BASH_ENV` and the rest of
the list in CONNECTORS.md "MCP servers") is refused with
`mcp_env_loads_code`, since the approval of the server's program does not
cover the code such a variable pulls in.
### Waiting for an inbox event (wait_for: inbox)

A `wait` node can wait for the first matching event in a connector
account's inbox instead of a timer or a signal:

```yaml
nodes:
  - id: watch
    type: wait
    timeout_seconds: 1800              # required, as for every wait
    wait_for:
      type: inbox
      connector: github
      account: acme
      types: [pull_request]            # optional: stored event types that match
      match:                           # optional: conditions the event meets (all of them)
        - { path: pull_request.number, equals: "{{params.pr}}" }
      take:                            # optional: the event fields the output keeps
        - { name: action, path: action }
```

The connector and account go through the same trust as any binding: the
connector must be installed and approved, the account's secrets set, the
account approved. The wait calls no function, and its site grants none.
The wait ends at its first matching event or at the timeout. Its output is
read as `nodes.<wait>.output.<name>`: `seq` and `received_at`, `type` when
the stored event has one, and one value per `take` entry read out of the
event body. A taken value is `null` when the path does not resolve, when
the text is over 256 characters or holds a hidden character, when the
value is not a scalar (an object or an array), or when a number is not
finite. A `take` entry may declare `type: number`, which reads a number
only (a text reads as `null`). No event body is stored. A declared field
can still hold a secret apb does not know (a known secret shorter than 6
characters is not scrubbed by value either), so the author chooses which
fields a wait takes.

A `match` condition compares the value at the path with the `equals` text
as text: a string as it is, anything else as its compact JSON, so
`equals: "42"` matches the number 42 and `equals: "true"` matches the
boolean. The `equals` text is a template, so it may name `params.*` and
`nodes.<id>.output.<field>`; it is rendered when the visit starts. Every
condition of the block must hold for the event to match.

The wait keeps its position in its own run's journal. It examines events
stored after the wait first started, then after what the previous visit
examined; nothing is acknowledged, and the wait holds no consumer. A wait
does not hold events: what retention removed above its position shows as
an inbox gap. The output is untrusted: it is written by whoever can reach
the connector's callback URL, and a node that renders
`nodes.<wait>.output` and can send outward is a follower under V179 to
V182, as for any outside text.

One wait takes one event. Collecting several events in one wait is future
work; a loop around the wait already expresses it. To answer each review
comment on a pull request until it closes, loop a wait that takes `action`
and the comment's own fields (a comment body over 256 characters reads as
`null`), an agent that answers, and an `output_field` edge on `action`
that leaves the loop. A run that waits for one customer's next reply takes
the sender and the subject and loops until an `output_field` edge on the
subject finds the exact value `accepted`, or 3 days pass.

A long wait with nothing matched parks the run like a long timer wait, and
a stored event of a listed type resumes it within the waker's poll; set
`types` on a busy account, so only the events you wait for wake the run.
A visit fails `inbox_wait_unauthorized` when the connector or account
changed or lost its approval, and `inbox_wait_secrets_unresolved` when a
secret the workspace's connectors reference cannot be resolved, so the
event's values cannot be stored scrubbed. An eval case refuses a playbook
with an inbox wait. An event counts only when it was stored before the
wait's timeout on the run's clock, however late the run looks at it. The
block is validated by V284 to V287 (V284 a malformed block, V285 a
connector that is not installed or has no webhook block, V286 a warning:
`types` on a connector whose webhook block names no event type, V287 two
binding sites with one id).

## Success checks

An `agent_task` node may carry an optional `success_check` that gates the
agent's own success report. When the agent reports success, the engine runs
the check before the node advances; when the check fails, the attempt is
treated as a failure and flows through the normal retry and failure-edge
machinery. Absent, the self-report is trusted as is. Two forms:

```yaml
nodes:
  # Script form: an sh script under the version's scripts/ whose non-zero
  # exit fails the node even when the agent reported success.
  - { id: build, type: agent_task, prompt: "build", profile: dev, success_check: "scripts/verify.sh" }
  # Marker form: the literal string must appear in the node output, else the
  # reported success is rejected.
  - { id: wave, type: agent_task, prompt: "run the wave", profile: dev, success_check: { marker: "WAVE-COMPLETE" } }
```

The marker form requires the agent to emit an explicit completion marker in
its output, so an attempt that reports success while its output only contains
interim text is rejected with `success report rejected: completion marker
<marker> not found in output`. A `success_check` on any node other than
`agent_task`, or a marker that is empty, is a V33 validation error; a script
path outside `scripts/` is a V12 error. The script form also takes a map,
`{ script, scope }`, described below.

### A check that must fail first (prove_fails_first)

A check that passes before the agent ran proves nothing: the test was
already green, the ledger already holds the invoice. With the map form's
`prove_fails_first: true`, apb runs the script once before the first
attempt of the node's effect scope, as an observation:

```yaml
  - { id: fix, type: agent_task, prompt: "fix the failing test", profile: dev,
      success_check: { script: scripts/test.sh, prove_fails_first: true } }
```

The same works outside code. A node that books an invoice checks the ledger
first; when the invoice is already there, the work is done and the node
settles without the agent:

```yaml
  - { id: book, type: agent_task, prompt: "book invoice {{params.invoice}}", profile: books,
      success_check: { script: scripts/invoice_in_ledger.sh, prove_fails_first: true,
                       on_green_before: skip } }
```

When it runs: once per effect scope (since the node last succeeded), on the
first attempt's placement, before the agent is spawned. Not before a retry,
a fallback step, a deferred retry or a resume (the tree may already hold
that attempt's work, and the check would wrongly read green), and never in
a scenario run. Only a plain `agent_task` proves: V173 refuses
`prove_fails_first` on a list node (its items have no first attempt of the
node to prove before) and on a `script` node. The run is journaled as a
`check_proved` event, never as an attempt.

The proof is an observation of the tree: apb compares the node's tree
before and after the script. A check that changes a tracked file, or one
whose comparison is cut short by a limit, fails the node at once with
`check_changed_tree:` and no attempt starts. What the check does outside
the tree (a network call, a write elsewhere) is not observed: a shell exit
code cannot prove their absence, so a check that reaches outside the tree
needs an environment that is read-only there (an `isolation` sandbox, a
read-only credential).

What a green proof means:

- `fail` (the default): the node fails at once with
  `check_green_before:` and no attempt; the run outcome needs a look for it
  (`1 check green before work`). A pass after the agent ran would prove
  nothing, so the person decides.
- `skip`: the node settles `succeeded` with `already done:` and no attempt.
  The task was already done. Such a node must not declare `outputs.fields`
  or `results`, and no edge may read its output: it produced nothing to
  read (V173).

| Code | Severity | Meaning |
| --- | --- | --- |
| V173 | error | `on_green_before` without `prove_fails_first: true`; a `{ script }` map with neither `scope` nor `prove_fails_first: true` (write the bare string); `prove_fails_first: true` on a list node, on a node that is not an `agent_task` or on a node with `cache`; `on_green_before: skip` on a node that declares `outputs.fields` or `results`, or whose output an edge condition reads |

### What a check reads, and when its pass goes stale

A check's pass is a fact about the tree it ran on. When a later node of
the run changes that tree, the run outcome stops showing the pass as
current. Say which files the script reads with the map form:

```yaml
  - { id: build, type: agent_task, prompt: "build", profile: dev,
      success_check: { script: scripts/verify.sh, scope: ["src/**", "Cargo.toml"] } }
```

When the check passes, the engine journals `evidence_bound` with the
fingerprint of its scope, taken right after the script exited (the node
cache's file fingerprint, ignored files included; no fingerprint without a
scope). The finish node journals `evidence_observed` with the
same fingerprints again, after the baseline's after snapshot and before the
goal criteria. Every outcome surface (`run_status`, `run_report`, `apb runs
<id>`, the dashboard, the HTML report) then marks the pass:

- `current`: nothing the check reads changed after it ran;
- `stale`: a file in the declared scope changed;
- `not known to be current`: a node that can act (not a `read_only` one)
  ran after the check, or was still running when it passed, and the check
  declares no scope, the run has not reached a finish node, or the pass
  was restored from the node cache (its line names the run the cache came
  from).

A pass that is not current is not counted as passed in the headline
(`0 of 1 check passed, 1 not current`). The node running again and its
check passing again rebinds it. An edit outside a declared scope leaves the
pass current; without a scope nothing tells whether the check reads what
changed, so any node that can act after it makes it unknown, never stale
and never current. Declare a scope for a check that reads gitignored
files (a build output, a `.env`): only a declared scope fingerprints
them. A scope is relative to the directory the check runs in, so a check
that reads files above it (a sibling package of a node `workdir`) cannot
be shown current after a later node; run it from a directory that holds
what it reads. A map naming keys of two forms (`{ marker, scope }`) or an
unknown key is a parse error. Only a pass is marked; a failed check stays
failed.
A list's script item checks are read by the same later-node rule. Goal
criteria and baseline comparisons need no binding: they run at the finish,
after every node. Freshness never fails, pauses or reroutes a run; to make
the final state decide the run, repeat the check as a goal criterion with
`enforce: true`. An empty `scope` or a glob that does not compile is a V163
error.

Each line of the outcome's Verified section also names what decided it:
`executed` (a command apb ran), `read by apb` (a connector response, the
run's own journal), `agent's own text` (a marker or an output field the
agent wrote) or `model judgment` (a judge item check). The design is in
`docs/superpowers/specs/2026-11-03-evidence-freshness-design.md`.

A rejected success report consumes a retry like any other failure, so
`max_retries` is honored: the attempt is spent, and the node retries or takes
its failure edge as configured. The discarded report text is preserved on the
attempt and exposed to downstream templates as
`{{nodes.<id>.rejected_output}}`, so a fix or review node can read exactly what
the rejected attempt claimed.

### Protected paths (protect)

`protect` on an `agent_task` lists globs of files the attempt must not
change, relative to the node's working directory (the run's working tree, or
the node's own `workdir`):

```yaml
- id: fix
  type: agent_task
  prompt: "Make the failing test pass without touching the tests"
  protect: ["tests/**", "docs/spec/*.md"]
```

Before every attempt the engine copies the matching files into the run
directory; after the attempt's process has ended it lists the matches again.
A file that was modified, deleted or added under a protected glob fails the
attempt with `protected path modified: <path>`: a normal retry that keeps the
report as `rejected_output`, exactly like a failed success check. The engine
restores the protected files from its copy (an added one is removed) before
anything else runs, so the retry and every later node start from the files
as they were, without needing a separate worktree. One
`protected_paths_modified` event names each changed path and how it changed.

The check works for every agent because it runs after the attempt, not inside
the agent: it cannot stop a write, only reject and undo it. On a git tree,
paths git ignores are never protected, so build output under a protected
directory does not count; what git ignored when the attempt started stays
unprotected and untouched even if the attempt edits `.gitignore`, so a local
file is never removed as "added". `.git` and `.apb` are never covered, and
neither is a path below a symlinked directory.

The restore is careful about what it writes through. A symlink the attempt
put in place of a protected directory is removed (the link, never its target)
and the directory is recreated; nothing is written or removed through it. A
file is restored by writing the copy beside it and renaming it over the
path, so a hardlink the attempt made to a file elsewhere never changes that
file, and a crash leaves either the old file or the whole copy. Every copy is
checked against the digest taken with it: a copy that changed in the
meantime (the copies live under the run directory, which the agent can
reach) is never written back, and the node fails at once with
`protected path snapshot was tampered with: <path>` instead of retrying.
A path that could not be restored is listed in the event's `restore_failed`;
the copies are then kept, and the event's `kept_copies` and the failure
message name where.

A node with `protect` never runs in a concurrent batch: the check compares
the whole tree before and after the attempt, so a sibling's legitimate write
under the node's globs would otherwise be undone and blamed on it. Its
siblings run before or after it. A glob that is
absolute, climbs out with `..`, or does not parse is validator error **V75**;
a glob that matches no file in the project is warning **V76** (from
`apb validate` and `apb doctor`), because it protects nothing.

### Completion check (decision models)

When the machine's `decisions.yaml` turns the `completion_check` use on, each
successful `agent_task` attempt is also rated by a decision model (is the
reply a finished result, or a progress note, a plan or a question back?). The
check is recorded in the run journal; in advise a flagged attempt also raises
an anomaly wake, and only the `enforce` opt-in below can change the attempt's
status. It never runs on a node whose `success_check` is a script. A node whose
output is not a report (a collector returning a list, a node printing only
data) can switch it off:

```yaml
  - { id: collect, type: agent_task, prompt: "list the open issues", profile: dev, completion_check: off }
```

`completion_check` takes `auto` (the default), `off`, or `enforce`: the
opt-in that lets a confident "not a finished result" fail the attempt and
consume a retry, where the machine enables the use in enforce and has a
stored threshold (elsewhere `enforce` behaves as `auto`). See DECISIONS.md.

### Other decision-model opt-ins

All optional and additive to schema 2; none does anything on a machine
without a `decisions.yaml` that enables the use (validator V74 notes them).

- `route: auto` on an `agent_task` (V70): pick one of the profile's `tiers`
  for the first attempt. Needs a profile with `tiers` (a run start refuses
  otherwise); never applies to a node with `continue_session`.
- `option_descriptions: { <option>: "<meaning>" }` on a `human_review` (V71):
  what each option means, shown to the decision model as the recommendation's
  criteria. Keys must be the gate's options.
- `auto_decide: { allow: [needs_changes], min_confidence: 0.9 }` on a
  `human_review` (V72, V73): let a confident recommendation of
  `needs_changes` decide the gate. Never `approve`. Refused on a playbook that
  declares `irreversible` or `secrets` effects, or when a node after the gate
  declares them itself, is granted a connector function flagged
  `irreversible: true`, or is named like a merge, push, deploy or publish
  step, unless the gate sets `auto_decide_ok: true` (see "effects").
- `defaults.retry_advice: enforce`: let retry advice skip doomed
  same-executor retries.
- `supervisor: { pre_triage: enforce }`: let wake pre-triage post a retry
  itself (at most three per run by default).
- `defaults.host_decisions: off`: refuse `apb decide` and `decision_ask`
  calls that name this playbook's runs (the default `allow` lets a host task,
  a script or an agent step ask the configured decision providers a bounded
  question; see `docs/DECISIONS.md`, "Host-task decisions").

### Run provenance

Every agent_task and script process runs with three environment variables:
`APB_RUN_ID` (the run's id), `APB_RUN_DIR` (its `.apb/runs/<id>` directory)
and `APB_NODE_ID` (the node's id). A prompt can read the id as `{{run.id}}`.

On a git working tree the engine reads `HEAD` before an agent_task or script
node runs and again when it finishes. When `HEAD` moved, the node's commits
(newest first, at most 50 listed) are journaled as one `artifacts_committed`
event and shown by `run_report`, `run_status`, `apb runs <id>` and the
dashboard run page. Outside git, or on a repository without a commit, nothing
is recorded.

Only commits added on top of where the node started are recorded: when
`HEAD` ends on another branch than it started on, or moved anywhere but
forward (a checkout, a reset, a rebase), the node gets no record, since the
difference would list someone else's history. An interactive node that
commits and then asks a question keeps the `HEAD` it started from, so its
record after the answer covers both rounds. Nodes that run at the same time
in a concurrent batch share one `HEAD`, so a node gets a record only when it
ran alone; commits made in a parallel fan-out are linked to the run by the
`Apb-Run:` trailer below, not by `artifacts_committed`.

That links a run to its commits. For the other direction, from a commit to
its run, write the run id as a commit trailer:

```
Fix the date parser

Apb-Run: <run id>
```

In a prompt: "commit with the trailer `Apb-Run: {{run.id}}`". From a script:
`git commit -m "..." -m "Apb-Run: $APB_RUN_ID"`. `git log --grep "Apb-Run: <id>"`
then finds every commit of a run.

The engine reads the trailer back when it records a node's commits. A commit
without it, or one naming another run, is flagged in `apb runs <id>`
(`[no Apb-Run trailer]`, `[Apb-Run names <id>]`), on the dashboard's commit
list, and in the outcome's done line (`impl: 3 commits (1 without an Apb-Run
trailer)`). apb never adds or rewrites a trailer itself, and leaves the
repository's git hooks alone; with a git too old to read trailers nothing is
flagged.

### Status file (APB_STATUS_FILE)

Each agent_task attempt is handed an `APB_STATUS_FILE` environment variable
pointing at a per-attempt JSON file in the run directory. The agent MAY write its final verdict there as
`{"status": "success"|"failure", "outputs": { ... }}`, where `outputs` is an
object of values the step should expose to later steps. The engine reads that
file first to decide the attempt's status and outputs, and falls back to the
existing marker and text parsing when the file is absent, unreadable, or
invalid. The prompt builder appends a note describing this contract when the
node has a `success_check`, sets `require_verdict` or declares `outputs.fields`
(then naming the keys to write, see "Named outputs" below); other nodes keep
the report-only contract.

When the status file supplies a non-empty `outputs` object, that object
replaces the node output before the `success_check` runs, so a `marker` check
then looks for its marker inside the `outputs` JSON rather than in the agent's
textual report. Put the completion marker in `outputs` when you write one, or
omit `outputs` and keep the marker in the reply text, so the check can still
find it.

### Findings and warnings (reported, never acted on)

An attempt may report problems it saw and did not fix, and things a person
should check, next to its result. Both go in the same status file:

```json
{
  "status": "success",
  "findings": [
    { "kind": "security", "location": "src/auth.rs:42",
      "evidence": "the token is compared with ==, not in constant time",
      "why_not_fixed": "out of scope for this dependency bump" }
  ],
  "warnings": [
    { "subject": "deal 9", "reason": "its owner left the company; reassign by hand" }
  ]
}
```

- A finding has a `kind` (a slug of `[a-z0-9_-]`, at most 40 characters;
  the recommended ones are `bug`, `regression`, `security`, `data_quality`,
  `config`, `docs`, `test_gap`, `performance`, `dependency`, `other`), a
  `location` (a path with an optional `:line`, or a record; at most 200
  characters), the `evidence` (at most 1000) and `why_not_fixed` (at most
  500). A warning has a `subject` (at most 200) and a `reason` (at most 500).
  Every field is required, except a finding's optional `workaround` (at
  most 500): how the attempt got around the problem.
- A finding about a tool rather than the work (`kind: tool_problem`, or a
  `location` such as `connector:crm.update_contact`, `mcp:notion.search`,
  `cli:make`, `skill:release-notes`, `path:scripts/build.sh` or
  `node:review`) is also collected as a known problem of the playbook
  (`docs/KNOWN-PROBLEMS.md`); a playbook with a `known_problems:` block
  shows the ones that recur to its later runs.
- At most 20 of each per attempt. An entry with an empty or over-long field,
  a control character or a wrong type is dropped whole and counted; nothing
  is truncated.
- A file with only `findings` and `warnings` and no `status` keeps the
  textual report as the verdict. Notes never change a step's status, its
  outputs, a route, the run context or any completion check.
- In host execution mode the host passes them to `run_task_submit` as
  `findings` and `warnings` (`apb tasks submit --notes '{"findings": [...],
  "warnings": [...]}'`); they are merged into the attempt's status file.
- Each attempt's notes are journaled as one `attempt_notes` event right
  before its `attempt_finished`. The run outcome lists them (each finding
  once per node, with the latest attempt that reported it), a run with any
  is marked as needing a look in `apb runs`, `runs_list` and the dashboard,
  and `apb stats` groups findings by kind and location across runs
  (`docs/STATS.md`).

A fresh agent_task attempt prompt carries a short paragraph with this contract.

### require_verdict (mandatory completion signal)

`success_check` gates a report the agent already chose to write.
`require_verdict: true` on an `agent_task` node goes further: writing a valid
status file becomes the only way for the node to succeed, whatever the process
exit code or the agent's final text say.

```yaml
- id: migrate
  type: agent_task
  prompt: "run the long migration; write your status file when truly done"
  profile: dev
  require_verdict: true
  max_retries: 2
```

`defaults.require_verdict: true` turns the requirement on for every `agent_task`
in the playbook. The node field and the default are combined with a logical OR,
so the setting is switch-on only: a node cannot opt out of a playbook-wide
`defaults.require_verdict: true`, and `require_verdict: false` on a node is
indistinguishable from leaving it unset. Set it per node when only some steps
need it.

With `require_verdict` in force:

- the status-file contract note is appended to the prompt unconditionally
  (normally it appears only when the node has a `success_check`), together with a
  note saying plainly that an attempt whose process ends without a valid file is
  recorded as interrupted;
- an attempt whose process exits without leaving a valid
  `{"status": "success"|"failure", ...}` file behind is recorded as
  **interrupted** rather than succeeded. The text it had produced is preserved on
  the attempt as `partial_output`, a retry is consumed, and the next attempt's
  prompt carries a note that a previous attempt ended without recording a verdict
  and to check for work already done - commits, branches, worktrees, written
  files, running background jobs - before redoing any of it. That note also
  rides the first attempt of a node re-executed later (a supervisor retry, a
  resume, a continue-from) when the node's last journaled attempt was
  interrupted, so the recovery advice does not die with the process that earned
  it;
- a status file that already holds a verdict is read even past a non-zero exit,
  a timeout, or a kill: once the agent's own completion signal exists, the exit
  code is tail noise and is journaled as such. A `{"status": "failure"}` file on
  a failed process keeps the attempt failed but exposes the agent's own `outputs`
  as the node output instead of the raw CLI error text.

`require_verdict` defaults to `false`. Turning every "exit 0, no status file"
attempt into an interruption would change the contract under every playbook that
relies on the ordinary text report. Opt in for nodes that orchestrate
long-running or background work, where "the process ended" and "the work is
done" are different questions, and see "Long-running orchestrator nodes: commit
early and often" below for the authoring discipline that makes an interruption
cheap to recover from.

### Declared deliverables (outputs.files)

A node may declare `outputs.files`, glob patterns for the files it is expected to
produce:

```yaml
- id: report
  type: agent_task
  prompt: "write the audit report to report-<date>.md"
  profile: dev
  outputs:
    files: ["report-*.md"]
```

On every successful attempt of a declaring node the engine matches those globs
against the run's working tree and records what they matched as the node's
artifacts, available to later steps and to the run report. This no longer depends
on the node having a cache configured: a declaration is checked because it was
declared.

A declaration whose globs match nothing journals a `deliverable_missing` warning
event naming the node and the declared patterns. The same event carries a
`detail` when the capture itself failed instead (an unreadable match, a path
escaping the node's scope). It never fails the node: a glob is brittle enough
that hard-failing on drift would be worse than a visible warning. Watch the run's
events (the dashboard, or `run_events`) for it after a run whose deliverables
matter, particularly on orchestrator-style nodes where the agent's own success
report is the least trustworthy signal that a file actually landed. A node served
from the cache journals neither an artifacts capture nor this warning: its
artifacts are replayed from the cache record.

### outputs.extract (output hygiene)

`outputs` also carries `extract`, a marker name, independent of `files`:

```yaml
- id: review
  type: agent_task
  prompt: "review the diff and end with <VERDICT>your verdict</VERDICT>"
  profile: dev
  outputs:
    extract: VERDICT
```

Set on an `agent_task` node, the engine takes the content of the last
`<VERDICT>...</VERDICT>` block (whatever marker name is given) the agent emitted
anywhere in its turn as the node's output, instead of its last assistant message.
Unset, the node keeps the default: the last assistant message with any report
block stripped. This keeps the recorded output intact when a host `Stop` hook or
a guardrail appends a turn after the agent's real work finished, which would
otherwise become the node's output. The other half of that hygiene lives on the
profile: see PROFILES.md's "Agent environment" (the default `minimal` one
suppresses the appended turn at the source instead of filtering around it).

### Named outputs (outputs.fields)

A node can declare the named values it publishes:

```yaml
- id: assess
  type: agent_task
  prompt: "find the worktree of the PR branch and whether review comments are open"
  profile: dev
  outputs:
    fields: [working_tree, open_comments]
```

On an `agent_task`, the declaration puts the status-file contract into the
prompt (even without a `success_check`) and names the exact keys to write under
`outputs`: `{"status": "success", "outputs": {"working_tree": "...",
"open_comments": "none"}}`. That object becomes the node output as JSON, as for
any status file, so later nodes read one value by name:
`{{nodes.assess.output.working_tree}}` in a template, or an `output_field` edge
condition on `open_comments`. A `script` node publishes named outputs by
printing a JSON object on stdout, which is already its output.

After a successful execution, a declared field missing from the output (the
output is not a JSON object, or it has no such key) journals an
`output_fields_missing` warning event naming the missing fields. It never
fails the node, the same policy as `deliverable_missing`. Validation warns
(**V46**) when a template or an `output_field` condition reads a field that the
source node's `outputs.fields` does not declare. A node that declares nothing is
not checked.

An entry can also be a typed declaration, `{ name, type, values, required }`,
which turns the declaration into a contract the attempt is held to:

```yaml
outputs:
  fields:
    - { name: role, type: enum, values: [correctness], required: true }
    - { name: blocking, type: number, required: true }
    - { name: findings, type: array, required: true }
    - notes                       # a plain name, as before
```

| `type` | What the field must hold |
| --- | --- |
| `string` | a JSON string |
| `number` | a JSON number, or a string that is exactly the text of a JSON number (`"80"`, `"-1.5"`, `"1e3"`; not `" 80"`, `"+80"`, `"inf"`, `"NaN"`) |
| `bool` | `true` or `false`, either as JSON or as the exact string |
| `array` | a JSON array, or a string that parses as one |
| `object` | a JSON object, or a string that parses as one |
| `enum` | the text of a string, number or boolean that is one of `values`, compared exactly (no case folding) |

When an attempt reports success, apb checks every typed entry against the
output. A required field that is absent or null, or a value of the wrong type,
rejects the attempt: non-fatal, so it spends a retry, `rejected_for` carries a
reason that starts with `output_contract:` and the retry briefing quotes it.
When the retries are spent the node fails with that reason as its output. A
plain name is never checked: its absence stays the `output_fields_missing`
warning. The reason names the field, the expected type and the JSON kind it
got, and never the offending value itself. An optional typed field left out is
not rejected; the missing-field warning covers it.

On a `script` node the stdout is checked the same way and a mismatch fails the
node at once (a script has no retry). A list item's step is checked against the
list's `item_outputs` (the same forms), never against the node's
`outputs.fields`. A node with a typed entry gets a status-file note naming each
key with its type and whether it is required, so the agent sees the contract
before writing anything.

| Code | Severity | Meaning |
| --- | --- | --- |
| V167 | error | a typed entry is malformed: an empty name or one holding `.`, `{`, `}` or whitespace; a name declared twice where one of the two is typed; `values` without `type: enum`; `type: enum` with no `values`, an empty value or a repeated value |
| V168 | warning | a reader cannot read a typed field's type: an `output_field` `equals` on a `bool` field other than `true`/`false`, on a `number` field no number reads as, on an `enum` field outside its `values`, or on an `array` or `object` field; a threshold on a field typed other than `number`; a list's `items.from` field typed other than `array`; a `no_new_items` field typed other than `array`; a `writes` template reading a field typed other than `array` or `string` |

### Result snapshots (results:)

`results:` keeps a snapshot of what a node produced at every settlement of
its work: the output text, the declared `outputs.fields` and the files it
names, as scrubbed text addressed by digest, in the run directory. A loop
keeps one snapshot per execution, and a snapshot outlives the working tree
and the cache.

```yaml
- id: audit
  type: agent_task
  prompt: "Write the audit to report.md"
  results:
    - path: report.md            # scope: workspace (the run's working tree)
    - path: "findings/*.md"      # wildcards in the last segment only
    - path: notes.txt
      scope: run                 # relative to the run directory
```

- Allowed on `agent_task`, `script` (list nodes included) and a `finish`
  with a prompt. `results: []` keeps the output and fields only.
- Files are kept only on a `succeeded` settlement; the output and fields
  also on `failed` and `timed_out`. A list item gets its own snapshot of its
  full output.
- Binary files, links, FIFOs, hard-linked files and secret-shaped names
  (`.env*`, `*.pem`, `*.key`, `*.p12`, `id_*`) are omitted with a reason,
  never opened; limits stop the capture and mark it `incomplete`.
- Read them with `apb results <run>`, MCP `run_results` and
  `run_result_read`, or the run page's Results panel.

Limits, reasons, citations, verification and cleanup:
[docs/RESULTS.md](RESULTS.md).

| Code | Severity | What it means |
|------|----------|---------------|
| V152 | error | `results` on a node that settles no work of its own: anything but an `agent_task`, a `script` or a `finish` with a prompt |
| V153 | error | a `results` path breaks the grammar: empty, absolute or holding a NUL; `**`; an empty, `.` or `..` segment; `*` or `?` outside the last segment; `[`, `]`, `{`, `}` or `\`; a `workspace` path under `.git` or `.apb`; a `run` path naming apb's own storage (`results`, `definitions`, `bindings`, `diagnostics.jsonl`, `evidence`) |
| V154 | error | more than 32 `results` entries on one node |

### Evidence for an agent's output (evidence:)

An `agent_task` can read the latest result snapshots of earlier nodes
through a reading session the engine opens for every attempt, and back its
output with claims that cite what it read:

```yaml
- id: summarize
  type: agent_task
  prompt: "Summarize this week's mail for the team."
  evidence:
    from: [collect_mail]          # nodes whose latest snapshots it reads
    kinds: [mail]                 # optional: the view kinds it may cite
    claims: required              # or optional (default)
    on_invalid: fail              # or mark (default)
    budget_chars: 50000           # optional: what the reader may return
```

- The prompt gets a `## evidence` section naming the session (also in
  `APB_EVIDENCE_SESSION`); the agent reads with `apb evidence read --session
  <id> <op>` or the MCP tool `run_evidence_read` (host tasks).
- A `from` node is snapshotted even without its own `results:` (output and
  fields). A file it declares `format: records` is a package of records the
  session serves one by one (see `docs/RESULTS.md`).
- The agent writes `outputs.claims` in its status file; each claim is
  checked at the end of a succeeded attempt: `structurally_valid`,
  `unsupported`, `absence_ok` or `not_enough_data`. `on_invalid: fail`
  fails the attempt (`check_rejected`) and the retry is told the problems.
- "Structurally valid" means the cited record exists, was returned whole to
  this attempt, is of an allowed kind and the span lies inside it. Whether
  it supports the claim is not checked.

| Code | Severity | What it means |
|------|----------|---------------|
| V159 | error | `evidence` on a node other than an `agent_task`; a `from` list that is empty, names an unknown node, a node that settles no result (anything but an `agent_task`, a `script` or a `finish` with a prompt) or a node that does not reach this one; a `kinds` entry that is not a slug; or `evidence` with an enforced isolation level, `full` or `best_effort` (the reader needs the run directory) |

### Run outputs (outputs:)

A playbook can declare the named values a run hands to whoever started it,
at the top level, beside `nodes`:

```yaml
outputs:
  summary:  { from: { node: report } }                       # the whole output text
  pr_url:   { from: [ { node: publish_a, field: url },
                      { node: publish_b, field: url } ] }     # alternative branches
  verdicts: { from: { node: review, field: verdict }, pick: all }
  checked:  { from: { node: files, item_field: status } }     # a list node, item by item
```

Each output names one source or several. A source is a node, with at most
one of `field` (one key of its output read as a JSON object) and
`item_field` (on a list node: one key of every item's output). It is never
a dotted string, because a node id may contain dots. Names match
`[a-z][a-z0-9_]*`, at most 64 characters, and a playbook declares at most 64
outputs.

The values are projected from the run journal whenever a surface reads the
run, never journaled:

1. The candidates of an output are the executions of its source nodes whose
   `node_finished` says `succeeded`, in journal order. Failed, timed-out and
   cancelled executions give none. A finish node counts like any node, so
   `{ node: done }` is the finish answer.
2. `pick: last` (the default) takes the candidate settled last across every
   source, `first` the one settled first, `all` every one in order. So two
   finish branches, or a loop that ran a node three times, need no rule of
   their own: the journal order decides.
3. A candidate without `field` gives the output text. With `field`, the key
   with a value gives that value as JSON (strings, numbers, booleans, arrays
   and objects kept), a key set to `null` reads `null`, and an absent key
   reads `missing` (`field_absent`); an output that is no JSON object reads
   `missing` (`not_json_object`). With `item_field`, every item of the list
   execution reads on its own: an item that did not pass is `missing`
   (`item_not_passed`), and one whose output was too large to keep is
   `missing` (`truncated`).
4. An output with no candidate reads `missing`: `not_run` when no source
   node ran, `not_succeeded` when one ran but never succeeded.

Every value names its source: the node execution (node and ordinal), the
journal seq that settled it, and, for an agent, the attempt that produced
it. As JSON, `source` is `{ execution: { node, ordinal, ended_seq },
settlement_seq, part: { kind: output | fields }, produced_by_attempt }`,
and an item of a list node adds `item: { visit: { node, started_seq }, id }`.
The item is an object with named keys rather than a positional pair of
visit and id, so a reader names what it takes and a later key can join it
without moving the others. The projection is `final` once the run finished; a revival or a
`continue_from` sets it back to false. It reads the declaration of the
definition the run executed last; when that definition is not established
(an older apb resumed the run), it reads the run's current `playbook.yaml`,
and every output reads `missing` (`definition_unknown`) if that file
declares outputs differently from the definition the run started with. A
failed run projects the same way; a missing output never changes the run's
outcome.

The projection is the `run_outputs` field of MCP `run_status`, `run_report`
and (once the run finished) `run_wait`, and of the dashboard's run detail,
where the run page shows it in an Outputs card. `apb runs <id>` prints an
"outputs" section, and `apb runs <id> --outputs-json` prints exactly the
projection, for a pipeline to read. The raw `outputs` map of every surface,
`{{nodes.<id>.output}}` and the run `answer` are unchanged. An older apb
drops the block and projects nothing.

The validator checks the block:

| Code | Severity | What it means |
|------|----------|---------------|
| V131 | error | an output name does not match `[a-z][a-z0-9_]*` or is longer than 64 characters, or more than 64 outputs are declared |
| V132 | error | an output has no source, a source names a node that does not exist, or a source sets both `field` and `item_field` |
| V133 | warning | `field` is not one the node publishes (its `outputs.fields`, a list node's counts, a judge node's answers, a child's declared outputs), when the node declares them |
| V134 | error | `item_field` on a node that is not a list node |
| V135 | warning | `item_field` is not one of the list's `item_outputs`, when it declares them |

A `pick` other than `last`, `first` or `all` does not load. A source node no
run can reach needs no rule of its own: V07 already refuses it.

### List processing (list:)

An `agent_task` or a `script` node with a `list:` block runs its step once
per item of a list instead of once for the whole list. The engine loads the
items, admits them in batches, runs each item's step on its own, checks each
item's result, and keeps every item's state in the run journal. A retry, a
pause, a crash or a later loop visit repeats only the items that did not
pass, and every run surface counts the items instead of trusting an agent's
summary of them.

```yaml
- id: file_tasks
  type: agent_task
  prompt: >-
    The item section holds one triaged message. Create one task for it with
    the tracker connector and write the output task_gid.
  connectors:
    - { name: asana, accounts: [default], functions: [create_task], max_calls: 2 }
  list:
    items:
      from: { node: triage, field: items }    # or `inline: [ ... ]`, exactly one
      key: id                                 # the item field that names it (default id)
      max_items: 100                          # default 100, at most 500
      where: { state: passed, field: actionable, equals: "true" }   # optional filter
    batch:
      size: 10        # items admitted per batch (default 10)
      parallel: 2     # items running at once (default 1)
      retries: 1      # re-runs of an item its check rejected (default 1, at most 5)
    item_outputs: [task_gid]   # the fields each item's step writes
    check:                     # optional; exactly one of output, script, connector, judge
      connector:
        name: asana
        account: default
        function: get_task
        args: { task: "{{item_output.task_gid}}" }
        accept_when: { path: data.gid, exists: true }
    on_needs_look: continue    # or fail
    rerun: all                 # or not_passed
```

**Items.** `items.from` names an earlier node and one of its declared
`outputs.fields` holding a JSON array of objects, or a list node and its
field `items` (below). `items.inline` writes the objects in the playbook.
Every item is a JSON object; `key` names the field that identifies it, a
non-blank string or an integer of at most 128 characters. An id reaches
prompts, the environment and journal lines, so it may not hold a backtick,
a line break, a tab or any separator other than a plain space, a control
character or an invisible formatting mark (bidi embeddings, overrides and
isolates included). Duplicate ids, a
missing or malformed key, a source that is not a JSON array (a field an
agent wrote as a string holding a JSON array reads as that array), or more items
than `max_items` fail the node before any item runs, with a message that
names the problem (duplicate ids are listed). `where` keeps the items whose
`field` equals `equals` (compared as an `output_field` condition compares:
a string as is, a number or a boolean in its JSON form). `equals: null`
keeps an item whose field is present and null; a missing field is not equal
to it, and no other `equals` matches a missing field. A field that holds an
object or an array never matches. The dropped items are counted as
`filtered_out`. An item larger than 8 KiB of JSON is never
handed to a step: it needs a look at once (`item_too_large`).

From a list node the items are that node's `items` entries, keyed by their
`id` (the `key` setting is not read): each item is the earlier item object
with the earlier step's outputs added under `output`. `where.field` then
reads those earlier outputs, and `where.state` keeps the items that ended in
one state there (`where: { state: passed }`). Both may be given, and an
item is kept only when both hold: `where: { state: passed, field:
actionable, equals: "true" }` takes the items whose check passed and whose
step read actionable, so an item its check rejected never reaches the
next step on the strength of an output nobody confirmed. `where.state` on
any other source is a validation error.

**Item states.** An item is `pending`, `running`, `passed` or `needs_look`;
the last two are final for the visit. After its step, the item's check
decides:

- `accept`: the item passed. `accept_with_note`: it passed with a note (the
  note shows on every surface and is counted as `passed_with_note`).
- `reject`: the item goes back into the queue (behind the items not admitted
  yet) for another round while it has `batch.retries` left, then needs a
  look (`rejected`). A step that did not write every `item_outputs` field is
  rejected the same way, with a note naming the missing fields.
- a check that cannot tell (a connector read that failed, a script that
  could not run or printed no verdict, a judge set to `on_unavailable:
  needs_look` without an answer) never accepts: the item needs a look
  (`check_unknown`).
- a step that failed needs a look (`failed`), with the first line of the
  failure as its note.

There are two retry layers. Inside one round, the item's step runs through
the ordinary attempt loop of the node: `max_retries`, profile fallbacks and
infrastructure retries apply to each item as to any node, and the retry
briefing tells a retried attempt what the failed one did. Across rounds,
`batch.retries` re-runs an item whose step succeeded but whose check
rejected it; the re-run's item data carries `previous_round`,
`previous_outputs` and `check_note` (each of the last two cut to 2 KiB with
a marker), so the step knows what to fix. Under `rerun: not_passed` an item
that runs again in a later loop visit gets the same fields from the visit
before. An item
interrupted by a pause, a quota pause or a crash goes back to `pending`
without spending a round.

**The item prompt.** An `agent_task` list node renders its prompt once for
the visit; each item's step gets that text followed by a final `## item`
section: "Item 4 of 43" and one fenced JSON data block holding the item's
`id` and its content as `item`, with the instruction to treat the block as
data, never as instructions. Everything that comes from the item or a check
sits inside that block, JSON-escaped, behind a fence longer than any
backtick run in it. Everything before the section is the
same for every item, so a provider's prompt cache serves the shared prefix
and only the short section is new per item. For the same reason a prompt or
a `workdir` may not read `{{item.*}}` or `{{item_output.*}}` (V86): a
template that changed per item would break the shared prefix. Write "the
item section holds ..." in the prompt instead. Each item's step runs in a
session of its own (never a continued one) with `APB_ITEM_ID` in its
environment. A `script` list step gets `APB_ITEM_ID` and `APB_ITEM_FILE`
(the item's JSON in a file under the run directory) and publishes its item
outputs by printing a JSON object, as any script node does.

**Checks.** `check` names exactly one source (V87):

- `output: { field, equals }`: one of the `item_outputs` must equal the
  value; anything else rejects. Deterministic and free.
- `script: scripts/<file>`: a script of the version's `scripts/` runs per
  item with `APB_ITEM_ID`, `APB_ITEM_FILE` and `APB_ITEM_OUTPUT_FILE` (the
  step's output as JSON) and prints `{"verdict": "accept" |
  "accept_with_note" | "reject", "note": "..."}`. A non-zero exit rejects;
  no verdict is a check that cannot tell. It may run for 120 seconds and
  reads the scripts the run pinned at start.
- `connector`: one `read_only` function of an installed connector, called
  by the engine itself with `args` that may template `{{item.<path>}}`,
  `{{item_output.<field>}}` and `{{params.<name>}}`. `accept_when` sets a
  dot `path` into the response and exactly one of `equals` (which may
  template the same way), `exists: true` or `contains`. `contains` names
  one string, number or bool (it may template the same way) and accepts
  when the path reaches a list that holds it as an item: the array at the
  path, or the values a `[]` path maps to (`labels[].name`). Each item is
  compared as `equals` compares one value; a string at the path is not a
  list and is never searched for a substring, and a missing path rejects. The check is its own binding
  site, `<node>#check`, granted only that one function and account, and it
  goes through trust and the run gate like a node's binding. A write
  function here is a validation error.
- `judge`: a decision-model question per item, named `verdict`, over the
  rendered `state` fields (same templates as above). `criteria` keys are
  `accept`, `accept_with_note` and `reject`, and `accept` must be described
  (V89). An answer below `min_confidence` counts as no answer;
  `on_unavailable` (`accept_with_note` by default, `reject` or
  `needs_look`) decides what no answer means. See `docs/DECISIONS.md` for
  the providers.

A list without `check` accepts every item whose step succeeded and wrote
its `item_outputs`; the validator warns (V93) and the run outcome lists the
items as passed on the agent's own report. When a check is set, the item
does not also get the decision-model completion check, and tier routing is
not asked per item.

**The node's output.** When every item is final the node publishes one JSON
object, whatever its `outputs.fields` say: `total` (items after the filter),
`processed` (`passed` plus `needs_look`), `passed` (including those with a
note), `passed_with_note`, `needs_look`, `filtered_out`, and `items`, one
entry per item with `id`, `state`, `note`, `item` and `output` (the item's
declared outputs). Later nodes read the fields by name
(`{{nodes.file_tasks.output.needs_look}}`, an `output_field` condition on
`passed`) or take the node as the source of another list. With
`on_needs_look: continue` (the default) the node succeeds and reports the
items; with `on_needs_look: fail` the node fails with the same output, so a
failure route or a supervisor sees it.

**Sending once.** A list step is repeated by design, so every write
function a list node is granted must declare `idempotency` (V88): an
undeclared write could act twice for one item. A function whose repeat
changes nothing may declare `repeatable` instead (not tracked as a send). A send is keyed by the node
and the item, so one item's send never answers another's. Without
`--intent` an item's send carries the fixed label `item:send`: one item
sends a function once, and a rerun that words the payload differently is
still the same send (it gets `already_sent` once the first went out). An
item that sends one function more than once names each send with its own
`--intent`. A call that names an item (`APB_ITEM_ID`) with no running
attempt of its own is refused: a made-up item id can neither send nor
reset a spent `max_calls`. When an item's step fails
and a send it made has an unknown outcome:

- a `key` or `marker` send gets one free reconcile run in the same round:
  the repeat replays the key or looks the marker up through the send
  ledger, so the service answers from what it already has.
- a `none` send settles the item as needing a look (`unknown_send`). The
  item is never sent again on its own: a supervisor retry skips it until a
  person resolves the send with `apb intent resolve` (`--sent` or
  `--not-sent`); either way the next retry runs the item again, a repeat
  of a send resolved as sent is answered `already_sent`, and the item's
  check decides. A
  binding's `on_unknown: resend` does not change this once the item has
  settled: no later round, visit or supervisor retry runs it again on its
  own while that send's outcome is unknown.

**What a list node may not be.** V85 refuses `list:` on any node type other
than `agent_task` and `script`, on an interactive node, on a node that
continues another node's session or whose session another node continues,
on a node with `cache` or `success_check` (use `list.check`), on a node
with `protect` while `batch.parallel` is above 1, and refuses a zero
`batch.size` or `batch.parallel`, `batch.retries` above 5, `max_items`
outside 1 to 500 and a `key` that is not an identifier. A run in host
execution mode with a list node is refused at start: list nodes need
`execution: cli` in this release.

**Validator codes.**

| Code | Level | What it covers |
|---|---|---|
| V85 | error | where `list:` may sit and its numbers (above) |
| V86 | error | the item source: exactly one of `from` and `inline`, a source that finishes before the node, a declared field (or `items` of a list node), `where` shapes (`field` with `equals`, `state` only from a list node, both together when both must hold), usable inline items; and `{{item.*}}` in a prompt or `workdir` |
| V87 | error | the check: one source, an `output` field among `item_outputs`, a script under `scripts/`, a read-only connector function, a valid `accept_when` (one of `equals`, `exists` and a scalar `contains`), check templates limited to `item.*`, `item_output.<item_outputs>` and `params.*` |
| V88 | error | a granted write function without an `idempotency` declaration |
| V89 | error | a judge check's criteria keys, `min_confidence` in (0, 1], `on_unavailable` |
| V93 | warning | a list without a check; `rerun: not_passed` on a node in no cycle |
| V94 | warning | `batch.parallel` above the playbook's `max_parallel` |
| V95 | error | a `type: list` goal criterion that names a node without `list:` |

**Pause, resume, quota and stop.** Before an item starts, the runner reads
the run's control channel, so no item starts after a pause request returned.
A drain pause lets the running items finish and admits no new one; a
`--now` pause kills the running items, which journal `interrupted` and go
back to pending; a quota pause of one item stops admission, lets the other
running items finish and pauses the run until the quota window passes. The
visit stays open in each case: the node gets no `node_finished`, and the
resume continues the same visit with only the items that are not final
(when the source still yields the same items; a changed list starts a new
visit). A crashed item attempt is reaped under its item and runs again
alone. A stop ends the visit cancelled with its open items left open.

A failed list visit (for example under `on_needs_look: fail`) is reopened
by a supervisor retry (`supervisor_node_retry`): the items that passed are
kept, the items that need a look run again, except an item too large to
run and an item whose unknown send nobody resolved yet. Any other later
visit of the node, such as a loop back to it, is a new visit governed by
`rerun`.

**Surfaces.** `run_status` and `run_report` carry a `lists` block (counts
per list node; `run_status` names at most 50 items that need a look per
list, `run_report` every item; see `docs/MCP.md`). The run outcome counts
each list, names every item that needs a look as a gap (at most 30, then
one "and N more" line), lists a list without a check as self-reported, and
reads the run as needing a look while an item does. After every batch a
`run_progress` event carries a line such as "12 of 43 processed, 11
passed, 1 needs a look"; the dashboard run page shows a card per list
with its counts and a filterable item table, and the graph shows `12/43`
on the list node. `apb runs <id> --items [--node N] [--state
pending|running|passed|needs_look]` prints one line per item. The journal
records `list_started`, `list_batch_started` and `list_item_settled`, and
the attempt, connector call, send intent and decision events of an item
carry its id in `item`.

#### A pilot slice first (pilot)

```yaml
list:
  items: { from: { node: find, field: files } }
  check: { script: check-file.sh }
  pilot: { items: 3, then: review, unattended: fail }
  stop_when: { needs_look_at_least: 5 }
```

A visit with a `pilot` runs only the first `pilot.items` items that still
need to run, journals them as `list_pilot`, and stops at a review gate on
the list node before any other item is admitted. The gate offers exactly
three options:

- `continue`: the rest of the visit runs.
- `revise`: every slice item runs again, and each later item prompt of the
  visit ends with a `## reviewer note` section holding the note written
  with the decision. The section names the channel the decision came
  through ("The reviewer of the first items of this list asked for this
  change (decided through {channel}).") rather than claiming a person,
  and the note sits inside the same untrusted data fence as the item
  section: whoever may decide the gate (an MCP host, a step of another
  run) may have written it. An item whose send has an unknown outcome is
  never interrupted: it keeps its needs-look record, stays in the slice as
  needing a look, and is never run again until its send is resolved.
- `stop`: the visit ends at once. The node fails with `stopped` in its
  output (`{"reason": "pilot", "detail": ...}`), and the items outside the
  slice stay pending.

`then: continue` goes on without a gate when every slice item passed, and
asks when one needs a look. `then: review` always asks. In an unattended
run a pilot gate never waits: under `unattended: fail` (the default) the
run ends `hitl_required`; under `unattended: continue` the engine decides
`continue` (`decided_by: unattended`) only when every slice item passed,
and fails the run `hitl_required` when one needs a look. The next actions
of a parked pilot gate read that outcome the same way.

Batches never cross the slice: a slice of 3 under `batch.size: 2` runs a
batch of 2 and a batch of 1, and the gate is asked after exactly the slice,
whatever the batch size. A rejected slice item retries inside the slice
while `batch.retries` last, and the slice still holds the same items. A
resume finishes an open slice before the gate is asked again, and a
decided pilot is never run again: the slice, its round and its decision
are read from the journal through the list fold, so a resume, a supervisor
retry and a `rerun: not_passed` visit pick up where the visit stands. A
new visit under `rerun: not_passed` pilots only the items that still need
to run, never the carried ones, also when the drive died right after
the visit started: the resumed visit carries the passed items first.

A scenario answers the gate with a `review` answer on the list node, in
the same visit answer as the node's item answers (`decision: continue`,
`revise` or `stop`; anything else is refused). The pilot gate takes no
field values, journals no work scope, and its decision names the request
it answers (`--request review:<seq>`; every instruction and printed
command of the gate carries it), like every form gate's: one that
names none, or names a request the gate asked again since, is refused
`decide_again`. A run whose list uses `pilot` or `stop_when` carries the
run guard `list_pilot`.

The validator checks the two blocks:

| Code | Severity | What it means |
|------|----------|---------------|
| V240 | error | `pilot.items` is outside 1 to 50, is not below `items.max_items`, or would run every item of an inline list |
| V241 | error | `stop_when` sets no rule, `needs_look_at_least` is 0, `needs_look_share` is not above 0 and at most 1, or `min_settled` is 0 or given without `needs_look_share` |
| V242 | warning | `pilot.then: continue` on a list without an item check: every item passes, so the gate would never be asked |

#### Ending a visit early (stop_when)

`stop_when` ends a visit when too many of its settled items need a look:
`needs_look_at_least` is a count, `needs_look_share` a share of the items
settled (read once `min_settled` items settled, default 10). The rule
counts only the items settled outside the latest pilot slice: a person who
answered `continue` read the slice, so the rule judges what ran after that
decision. It is read before a batch is admitted and after a batch whose
items all settled; a batch that ended in a pause, a halt, a stop or a
spent budget is honoured first, and the rule is not read while the pilot
slice is incomplete or its gate is due or open. When the rule holds the
visit journals `list_stopped` with the reason `stop_when` and a detail
sentence, the node fails with `stopped` in its output, and the items it
never ran stay pending.

#### Skipping items that passed before (skip)

`skip` lets a routine work only what is new or changed since its last
success:

```yaml
list:
  items: { from: { node: fetch_advisories, field: advisories } }
  check: { script: scripts/check_fix.sh }
  skip:
    passed_in: previous_success
    unless_changed: [severity, fixed_in]
```

`passed_in: previous_success` names the one earlier run the skip reads: the
run `run.previous_success` names (the latest earlier top-level production
run of this playbook in this scope that ended succeeded, created on this
machine). An item that passed there is settled `passed` without running,
shown as skipped, with the run it passed in. A skipped item carries its
stamp into this run's record, so the next success skips it again: an item
worked once is skipped by every later success while nothing the skip covers about it
changed.

What counts as unchanged is the item's skip digest: the item's id, the
item itself (its whole content, or with `unless_changed` only the named
top-level fields, an absent field told apart from `null`) and what apb
configures for the item, taken whole. That covers the definition, the
scripts copy, the params, the profiles and their bundles, the connector
definitions and account entries as written, the grants and MCP tool
approvals, the runtimes, the directories the step and its check run in,
and `PATH`. Skip is not available on isolated nodes: a node whose
`isolation` is `full` or `best_effort` cannot declare it (V288). Values a
run produces are not covered either, so the prompt of a skipping agent list
may read only params and `run.instruction`, never an earlier node's output,
`run.context` or `run.id` (V289): pass such a value as an item field, which
the skip compares per item. It does not cover the machine around
apb: other inherited environment variables, the values secrets resolve
to, files outside the scripts copy, and the state of outside services.
Turn `skip` on only for a list whose items depend on what it covers;
after changing something outside it (new credentials for another tenant,
a tool on the machine), make the next run skip nothing by publishing a
new version of the playbook. Any new playbook version, any changed
param or instruction, any changed profile, connector account or decision
setting, any changed script, script runtime (the `runners` entry of the
machine config, or the program it finds on `PATH`), or the directory the
step runs in (the run's tree, the project root it falls back to, a node's
own `workdir`, so a project copied elsewhere works every item there)
makes every item run again once; you narrow what counts as an item change with
`unless_changed`, and nothing else. So the skip is for lists whose items
come from an earlier node or a source; an inline list edited between
versions is a new version and reruns every item. A playbook whose working
tree comes from a node output, or is created fresh for each run, never
skips. An agent CLI updated in place at the same path keeps the skips; a
changed program path reruns them. A visit that carries a supervisor note
works every item. An item that passes is stamped for later skips only when
its work ran exactly under the configuration the skip digest covers and its
check ran to a verdict and passed: an item worked while a supervisor note
was in force (a reopened or resumed visit and a supervisor retry included,
whatever the visit decided at its start), after a pilot revised with
guidance, accepted with a note because its judge was unavailable, or with
scripts that differ from the run's pin carries no stamp, so the next run
works it again. The run's scripts copy is checked as each item starts and
as it settles; once any item saw it differ from the copy the run started
with, the visit stamps nothing more, and the skip line says so
("stamping stopped"). While such a run can execute, its scripts copy is
read-only: a script must not write under its own directory (a cache file
next to a module, a scratch file), since that write now fails and the
item needs a look. With `batch.parallel` above 1 the items of one visit
can affect each other through the shared scripts copy, and apb detects
only changes still present when an item starts or settles. The copy is
read-only only while a drive runs it. A visit resumed or retried after
something the skip covers changed works its skipped items again, and the
skip line counts them. A run
whose apb was killed before the run ended keeps its scripts copy
read-only and still counts as live, so `apb runs prune` keeps it: stop
it (`apb stop <id>`), which ends it and gives the copy its write bits
back, and a prune removes it once the retention rules allow; to remove
its directory by hand instead, run `chmod -R u+w` on it first. A skipped item passed in an earlier
run and was not checked again: the item check evidence leaves it out,
and the list line names the run it passed in. It carries the output it
passed with there (each item's declared outputs, up to 2 KiB, as the
earlier run stored them), so a later list or template reads the same
values (an item that printed no JSON carries none, as before); an item
whose stored output was clipped or holds a redaction marker is worked
instead, and the skip line counts it ("N not
skipped"). A field `unless_changed` names that no item of the visit
has (a misspelling, say) makes the visit skip nothing and stamp nothing
(`skip_unless_changed_absent`). The `## known problems` section of a prompt does not
count. In the example, `dependency-security-fix` works only the
advisories that are new or whose severity or fixed version changed.

The set is read once, at start (after its turn for a run that waited for
its concurrency key), and journaled as one `list_skip_read` line per
skipping list; every visit and every resume reads that record, never the
history again. A start whose earlier run does not read is refused
(`list_skip_unreadable`); an earlier run whose journal, on the read the
set comes from, no longer shows an eligible earlier success (resumed
since, say) gives no skip, and every skipping list records
`skip_source_ineligible`. A supervisor patch that adds a `skip` the start
never read is refused, and once a run settled items by a skip every in-run
patch is refused (a patch changes the definition, so the work those items
were skipped under) and so is a rebind that changes the node's work; a run
without such settlements is patched as before and its later skips simply
do not match. Child runs, scenario runs and evals skip nothing. Skipped
items are never in a pilot slice, and `stop_when` leaves them out of its
share (items carried by `rerun: not_passed` count as before). Probation
counts a run only when every list node that settled at least one item by
a skip also passed at least one item it worked fresh in that run (not
carried, not restored from the node cache); a skipping list that skipped
nothing, or that loaded no items, costs no credit. A run using `skip`
carries the run guard `list_skip`.

| Code | Severity | What it means |
|------|----------|---------------|
| V283 | error | a malformed `list.skip`: `unless_changed` lists no field, names a field twice, or names one that is empty or holds a `.` or whitespace |
| V288 | error | `list.skip` on a node whose `isolation` is `full` or `best_effort`: skip on isolated nodes is not supported yet |
| V289 | error | `list.skip` on an agent list whose prompt reads a value of the run other than a param or `run.instruction` (an earlier node's output, `run.context`, `run.id`): the skip would not compare it |

**Compatibility.** The `list:` block is additive to schema 2. A recent apb
without this change reads the playbook and refuses it: the list block
rejects unknown fields, and `pilot`, `stop_when` and `skip` are new ones. An apb
old enough to accept unknown fields in a list block drops them and would
run every item without a pilot gate, so start and resume list runs with
this apb or a newer one.

### Node working directory (workdir)

An `agent_task` or a `script` node can run somewhere other than the execution
root:

```yaml
- id: gate
  type: script
  script: scripts/gate.sh
  runner: sh
  workdir: "{{nodes.assess.output.working_tree}}"
```

`workdir` is a template rendered like a prompt, but it may read only what can
name a path: `params.*`, `run.instruction`, `nodes.<id>.output` (or one field of
it) and `nodes.<id>.review_decision`. Anything else is a **V47** error, and so is
`workdir` together with `isolation` (an isolated node runs in the run's
tree inside its sandbox, or in a scratch directory without one; see
[Isolation](#isolation-isolation)). The rendered path is resolved against the run's working tree (the
execution root when the run has none, see [Run working tree](#run-working-tree-worktree);
an absolute path is kept) and must be an existing directory when the node starts.
An empty render (the value it reads was never published) or a missing directory
fails the node, without spawning anything, with a message naming the rendered
value. It never falls back to the execution root: running a gate in the wrong
tree and reporting it green is the failure this field exists to prevent. A read
the graph does not order before the node is a **V38** warning, as for prompts.

Each attempt's directory is recorded on its `attempt_started` event
(`workdir`). A node with a `workdir` is not cache-eligible (the cache
fingerprints the run's tree), and its `outputs.files` globs still match against
the run's tree.

When every node of a run should work in one tree, declare the run working tree
instead of repeating `workdir` on each node: it also scopes the run's busy lock.

### Run working tree (worktree)

A run can have a working tree of its own, typically a git worktree of the
project checked out on the branch the run is about:

```yaml
worktree: "{{nodes.assess.output.working_tree}}"   # or "{{params.tree}}"
nodes:
  - id: assess
    type: agent_task
    prompt: "Create or find the worktree for the PR and publish it."
    outputs: { fields: [working_tree] }
```

Every `agent_task` and `script` without its own `workdir` runs in that tree, and
a node's own relative `workdir` resolves against it. The tree is resolved once
per run and journaled as `worktree_resolved` (`path`, `source`, `node`):

- **at start**, when the caller passes one (`apb run --worktree <dir>`, MCP
  `playbook_run` `worktree`, the dashboard API's `worktree` field), which wins
  over the playbook, or when the playbook's `worktree` reads only `params.*`;
- **when a node succeeds**, when `worktree` reads that node's output
  (`nodes.<id>.output` or one field of it). The nodes before it run in the
  execution root; every node after it runs in the tree. Sub-playbook runs work
  in their parent's tree.

The path is resolved against the execution root (an absolute path is kept) and
must be an existing directory that belongs to the project: a directory inside
it, or a git worktree of its repository. A tree passed at start that does not
qualify refuses the start; one published by a node fails the run before the
next node, never falls back to the execution root. `run_status` (MCP), the
dashboard's run page and `GET /api/runs/<id>` show the tree (`worktree`).

The template may read only `params.*` and the output of **one** `agent_task` or
`script` node; anything else is a **V48** error, and a field the source node
does not declare in `outputs.fields` is a **V46** warning.

**Busy lock.** A write-run holds a busy lock for the checkout it works in, so
two runs over the same tree still take turns (or queue, from the dashboard),
while runs over different git worktrees run side by side. A run in the
execution root, or in a plain directory of the root's own checkout (whose files
are the root's files), uses the project lock `.apb/workdir.lock` as before; a
run in a separate git worktree uses `.apb/locks/tree-<digest>.lock` in the
execution root, keyed by that worktree's top level (a worktree never grows an
`.apb` of its own). A tree resolved by a node moves the lock: the tree's lock is
taken first, then the project lock is released. `apb doctor --run <id>` reports
the lock of the run's tree.

### Isolation (isolation)

An `agent_task` that works on a repository or documents you do not fully
trust can run apart from the operator: in its own sandbox on Linux, with the
operator's home, processes, ssh agent and session bus out of reach, the
repository's git config and hooks read-only, and the environment cut to the
profile's allowlist.

```yaml
- id: build
  type: agent_task
  prompt: "Build the branch and run its tests."
  isolation:
    level: full                 # full | best_effort | none (default)
    network: open               # open | none; the agent's model is hosted
    read_only: [~/.rustup]      # extra paths, `~/` or absolute
    writable: [~/.cargo/registry]
```

- `full` refuses to run where the sandbox cannot be built
  (`isolation_unavailable`, before anything of the run is written): no
  bubblewrap, macOS, an agent that declares no sandbox needs (only claude
  and codex do so far), or a host-mode run.
- `best_effort` uses the sandbox where it can and otherwise runs in a scratch
  directory without the project tree; every attempt records why.
- `isolation: full` alone is the short form of `{ level: full }`.

Every isolated attempt records what held and what did not (`apb runs <id>`,
`apb doctor --run <id>`, `run_status`, the run page). The limits hold even
in the sandbox: the host uid is unchanged, `network: open` reaches any host,
the agent's own login is readable inside, and script nodes, goal scripts and
project checks run outside it. The validator warns on `full` with an
implicit network (V112) and refuses `connectors` on an isolated node (V113),
extra paths that are relative or reach a credential location (V114), and
extras with level `none` (V115). Mechanism, guarantees per level, the
network and the agents' logins: [docs/ISOLATION.md](ISOLATION.md).

### Read-only node (read_only)

`read_only: true` on an `agent_task` or a `script` says the node only reads
its tree (the run's working tree, or its `workdir`): an audit, a review, a
report. apb holds the node to it and fails it when it changed the tree.

```yaml
- id: audit
  type: agent_task
  prompt: "List the modules without tests. Do not change any file."
  read_only: true
  isolation: full     # prevented by the sandbox; without it, detected after the attempt
```

- In the sandbox (`isolation: full`, or `best_effort` where the sandbox
  works) the tree and its git directory are mounted read-only, so a write
  fails as it happens. This is the `enforced` tier.
- Everywhere else (every `script`, `isolation: none`, `best_effort` without
  a sandbox) apb compares the tree before and after each attempt: the
  content, the executable bit, symlink targets, new and deleted files
  (tracked, or untracked and not ignored), `HEAD`, the refs and the staged
  index. This is the `detected` tier; it reads `detected_partial` when the
  tree is above the limits of the check (20000 entries or 512 MiB), and
  never "no change" then.
- A detected change fails the node at once with `read_only_dirty`: no retry,
  no delay, no fallback, and nothing is restored. The run takes the node's
  failure edge or `defaults.on_failure`, else it fails with a run error that
  names the node. A file git ignores is not checked; outside git every file
  is.
- The changed paths (at most 200, never file content; a `.env` file appears
  by name only) are kept in `runs/<id>/read_only/<node>/<n>.json`, written
  for every detected check, clean or not. The journal records the tier
  (`read_only_checked`) and a change (`read_only_violated`).
- A node in the detected tier runs in a concurrent batch only beside
  members that cannot write the tree (a writer waits until every detected
  read-only member of the batch has ended, and a detected read-only node is
  admitted only into a batch with no writer); a change any member sees fails
  every member that saw it, and the `read_only_violated` event names the
  batch members whose attempts overlapped (`concurrent_with`). One with
  `isolation: full` is enforced and may sit beside any batchable node.
- An older apb ignores `read_only` and runs the node without the check.

`read_only` is not the `read_only` list of extra paths under `isolation`,
nor a connector binding's `functions: read_only`. Tiers, limits and what is
not covered: [docs/ISOLATION.md](ISOLATION.md) ("Read-only nodes").

| Code | Severity | What it means |
|------|----------|---------------|
| V137 | error | `read_only` on a node that is not an `agent_task` or a `script` |
| V138 | error | `read_only` on a list node |
| V139 | warning | `read_only` together with `protect`: the read-only check covers the whole tree, so `protect` adds nothing |
| V140 | warning | a `publish` node names a `read_only` node as `from`: it commits nothing, so the publish pushes only what earlier nodes committed |

A `read_only` node with a `workdir` cannot be isolated (V47), so it always
gets the detected tier.

### Write scope (writes, max_changed_files)

A node may declare the files its attempt may change, relative to the node's
directory:

```yaml
- id: export
  type: agent_task
  prompt: "refresh the export"
  writes: ["src/export/**", "tests/export_*.rs"]
  max_changed_files: 5
```

`writes` takes globs, or one template that renders the list:
`writes: "{{nodes.plan.output.files}}"`, where the earlier node publishes a
JSON array of strings or a newline list. The template renders once per
execution, before the first attempt; a render that comes out empty or as an
empty list, or names a path outside the node's directory (`../x`, `/abs`),
refuses the node before anything starts. At most 200 entries.

After every attempt apb compares the node's tree with its state before the
attempt (the read-only check's tree comparison). A changed file outside
`writes`, or more changed files than `max_changed_files`, fails the node at
once: `failure_kind: write_scope`, an output that starts `write_scope:` and
names the changed paths, no retry, no fallback, no deferral, and no restore.
A retry would take a fresh before state that already holds the stray change
and pass while it stays, so the check would launder it. To have changes put
back, combine `writes` with `protect` (which copies and restores). A commit
of an in-scope file is in scope: the repository state (HEAD, refs, index,
control files) is not a file change.

What the comparison observes: the files git tracks or would track, every
`.gitignore`, initialized submodules, nothing below a symlinked directory.
`writes` does not constrain git-ignored files (build output, a `.env`), the
run's own `.apb` files, paths outside the node's tree, or external effects
(a connector call, a network request). A comparison cut short by a limit
(the entries or bytes cap) is an unknown result and fails the node: what the
limit left out may hold the violation.

A node with a scope never shares a concurrent batch with another writer,
scoped or not (a whole-tree comparison cannot tell which process made a
change, so one writer's stray write could pass as the other's in-scope one);
two writers that can run side by side and neither declares a scope are a
V171 warning, and a pair where at least one declares `writes` or
`max_changed_files` is a V172 warning: they run one after another. A
scoped node is never served from the node cache: a cache hit would settle it
with no scope check in this run. An older apb drops `writes` in silence and
runs the node unchecked: a run this version created carries the `write_scope`
run guard, so such an apb refuses to continue it, but a fresh launch by an
older apb is not protected.

| Code | Severity | Meaning |
| --- | --- | --- |
| V170 | error | `writes` or `max_changed_files` on a node that is not an `agent_task` or `script`, on a `read_only` node, on a list node or on a node with `cache`; `writes: []`; more than 200 entries; an entry that is not a path inside the node's directory or not a valid glob; the template form not exactly one `{{...}}` reference to `nodes.<id>.output.<field>` of an existing node or `params.<name>` of a declared param; `max_changed_files: 0` |
| V171 | warning | two writers can run side by side and neither declares `writes` or `max_changed_files` |
| V172 | warning | two sibling writers where at least one declares `writes` or `max_changed_files`: they run one after another |

### Declared cache key (cache.key)

`cache: auto` keys a node's result on its definition, rendered prompt, profile
bundle, executor, connectors and a fingerprint of the workspace (the whole git
work tree, or the `inputs.files` globs). A node whose result depends on
something else, such as a PR dossier that depends on the PR's head commit,
misses on every unrelated edit to the tree. Declare what it depends on instead:

```yaml
- id: collect
  type: agent_task
  prompt: "Collect the discussion of PR {{params.pr}} into the dossier."
  cache: { mode: auto, key: "{{nodes.probe.output.head_sha}}", ttl: 7d }
```

With a `key`, the rendered key takes the place of the workspace fingerprint in
the cache key; everything else stays in it. Admission is unchanged: the node
must leave the workspace as it found it (declared `outputs.files` aside) and
make only read-only connector calls, so a cached result can never hide a side
effect. A key that renders empty (the value it reads was never published) skips
the cache for that execution. The key may read what a `workdir` may read
(**V49** error otherwise); `key` without `mode: auto`, on a node with its own
`workdir`, or a key that reads nothing and has no `ttl` is a **V49** warning.

### Warning: premature success in long-running orchestrator nodes

A single-process agent node that spawns background workers and is expected to
wait for them is not reliable, no matter how firmly the prompt forbids ending
the reply. Observed repeatedly in real runs: a coordinator agent backgrounds
its workers, then exits minutes later at its first wait phase with interim
text plus a success report, the engine accepts the report at face value, the
run advances, and cleanup nodes destroy the still-running workers' state.
Prompt discipline alone does not hold.

Author around it, in order of strength:

- Give such a node a marker `success_check`. The coordinator is told to emit
  the marker only at true completion; an early exit with interim text is then
  rejected and flows into the normal retry and failure-edge machinery instead
  of advancing the run.
- Pair strict verification with empowered repair. Add a review or qa node
  that treats every named deliverable as mandatory and fails when one is
  absent, regardless of which subtask was supposed to produce it, and route
  its failure into a fix node whose prompt explicitly allows implementing the
  missing deliverable in full. This combination makes the graph self-healing
  when a coordinator dies early anyway.
- Prefer graph-level orchestration over prompt-level orchestration. When work
  splits into parallel pieces, model them as parallel branches with a join,
  or as sub-playbooks, rather than asking one agent node to babysit external
  processes for the whole duration.

### Long-running orchestrator nodes: commit early and often

An orchestrator or otherwise long-running `agent_task` node can be cut off
mid-work by anything from a host process restart to a supervisor interrupt aimed
at it. When its work happens inside a git worktree (the run's
[working tree](#run-working-tree-worktree), or an agent managing its own
worktree), the recovery cost of
that interruption is entirely a function of how much uncommitted work existed
when it happened.

Author the node's prompt to commit its own progress at natural checkpoints, after
each subtask, each file, each passing test, rather than saving one large commit
for the end. Paired with `require_verdict` and the interruption note a retried
attempt receives, that turns "the run was interrupted" into "the next attempt
resumes from the last commit and loses minutes" instead of losing the whole
phase. This is authoring discipline, not an engine mechanism: nothing forces an
agent to commit often, but the prompt can ask for it, and a node that checkpoints
little and often degrades gracefully under exactly the failure modes the
engine's resilience features exist to handle.

## Node types

`start`, `agent_task`, `script`, `prompt`, `condition`, `human_review`,
`wait`, `finish`, `playbook` (runs another playbook as a sub-run, see
"Sub-playbooks" below), `judge` (asks a decision model typed questions, see
"Judge nodes and judge edges" below), `publish` (pushes the commits a node
made to a pinned remote, after a person consented to the exact plan). A
playbook needs exactly one `start` and
at least one `finish`. Edges connect node ids; conditional edges gate on node
status, review status, an output substring match, one structured field of a
node's output, or a decision model's yes/no answer about the source node's
output (`judge`).

A `script` node's `script` is a path relative to the version directory, and
it must live under `scripts/`: a run copies only the version's `scripts/`
next to its snapshot and runs the script from there. A script file that is
missing, that sits outside `scripts/`, or that is a symlink which is absolute
or leaves `scripts/` (a run copies the link, not its target), is error **V92** in `apb validate`,
MCP `playbook_validate` and `apb doctor` (the same check covers a
`success_check` script and a goal criterion's script). As with V91, a save
does not check it, so the YAML can be saved before the scripts are added.

## Template variables

A node prompt (`agent_task`, `prompt`), a `playbook` node's `instruction`, and
a finish node's `prompt` are rendered as templates before use. This is the
exact accepted set; any other `{{...}}` reference is rejected at save time as
a V13 validation error:

- `params.*` - a declared playbook param's value, by name (`params.<name>`).
- `nodes.<id>.output` - the node's output text.
- `nodes.<id>.report` - the same value as `.output` (an alias; both names
  resolve identically).
- `nodes.<id>.output.<field>` (and `nodes.<id>.report.<field>`) - ONE top-level
  field of that output when it parses as a JSON object, the template twin of the
  `output_field` edge condition below. Strings
  render verbatim; booleans and numbers render as their JSON text (`true`, `3`);
  an array or an object field renders as compact JSON (`[{"id":"a"},{"id":"b"}]`,
  never pretty-printed), so a reviewer's findings array reaches the next prompt
  whole. Edge conditions keep the stricter reading: an `output_field` condition
  on an array field still does not match.
  Everything else it cannot read renders as the empty string and never fails the
  node: output that is not JSON or not a JSON object, an absent field, and a
  value that is null. One field only, never a path, and never empty:
  `.output.a.b` and a trailing `.output.` are not valid references and fail
  validation like any other unknown namespace. A prompt that renders an array
  or object field for the first time moves its cache key once (the field used
  to render empty); that is a one-time cache miss, not a wrong cache hit.
- `nodes.<id>.review_note` - the reviewer's note from a `human_review` node's
  decision.
- `nodes.<id>.review_decision` - the option a `human_review` node was decided
  with (for example `approve`), so a node after a multi-option gate can act on
  it without reading the whole `run.context`. Empty until the gate is decided.
- `nodes.<id>.rejected_output` - the agent report text a `success_check`
  discarded on the node's last rejected attempt (see Success checks). Empty when
  the node was never rejected; a later rejection overwrites an earlier one.
- `run.instruction` - the run's input prompt (see below).
- `run.id` - the run's id, the name of its `.apb/runs/<id>` directory. Every
  agent_task and script process also gets it as `APB_RUN_ID`, next to
  `APB_RUN_DIR` and `APB_NODE_ID` (see "Run provenance" below). A prompt that
  reads it renders differently on every run, so such a node never hits the
  node cache.
- `run.retro` - the run's retrospective as of the moment the node starts:
  per node its time against `expected_duration`, executions, attempts,
  retries, fallbacks, re-entries, tokens and cost, the model each attempt
  actually ran on, the host wait and the status-file verdicts; the goal
  results; and the comparison with the medians of the last 10 finished runs
  of the same version. Compact text, at most 8 KiB (a longer report is cut
  with a note). The same report as data is MCP `run_retro_context`. See
  "Retrospective node" below. It renders differently on every run, so such a
  node never hits the node cache.
- `run.active_elapsed_seconds` - whole seconds the run has been active since
  it started, as of the moment the node starts. Time the run spent paused
  does not count, so a playbook can compute its own time budget from it. It
  renders differently on every run, so such a node never hits the node cache.
- `run.context` - the accumulated run context (params, instruction, node
  outputs, reviews, hooks), the same text a finish-with-prompt agent sees.
  Bounded by the node's context budget (see "Context budget" below).
- `run.hooks.*` - the relative signal URL for a `wait` node's hook key
  (`run.hooks.<key>` renders `/api/hooks/<run-id>/<secret>`). Posting to that
  URL only unblocks the wait; the request body is discarded, not stored or
  rendered anywhere. This is a different "hooks" from a connector's inbound
  event inbox, whose delivery bodies are kept and read with `inbox_read` (see
  CONNECTORS.md, "Receiving events (webhooks and the inbox)").
- `run.previous_success.*` - what the latest earlier successful run of this
  playbook produced (see "Previous success" below).

An unresolvable reference (an unknown param, a node id that is not in the
playbook, a namespace outside this list) fails validation before the
playbook can be saved or run, rather than silently rendering empty at run
time.

Whether a reference resolves and whether it has a value yet are separate
questions. A template that reads `nodes.<id>.output` or `nodes.<id>.report` (with
or without a field selector) where nothing in the graph orders `<id>` before the
reading node is validator warning **V38**: across un-joined parallel branches
that value may render empty. The remedy is to route the read behind `<id>`
itself, or behind a node that already joins both branches (see "Joining parallel
branches"). Adding `join: all` to the reader does nothing when the reader has a
single incoming edge, which is the common shape this warning catches. A
loop-carried read, where both nodes sit in one cycle, is not flagged: there the
previous pass supplies the value.

At run time the same hole is observable rather than silent. When a node executes
and one of its `nodes.<id>.output|report` references has no source text to fill
it, the run journals a missing-input anomaly naming every such reference and why
it is empty (`never ran`, the source's own status, or `<status> with empty
output`), and in a supervised run that anomaly wakes the supervisor. The
criterion is the source's recorded output, never its status: a reference is
reported only when the source has no recorded output at all or its output is the
empty string. So an `on_failure` handler reading the failure it handles stays
silent, because a failed node's own text is recorded and does render, while a
source that succeeded with nothing to say is caught. A field-selector read is
reported on that same source-side criterion; what it does NOT report is a
selector that could not project a field out of output the source really did
produce (not JSON, not an object, a missing field, a null/array/object value),
because there the source did give its text and the mismatch is in the agreed
shape of it, not in the graph. One anomaly per node execution lists all of that
node's holes. A finish node composing an answer is checked the same way; a node
served from the cache is not, because neither its execution nor its capture runs.

### Previous success

A routine that runs on a schedule asks "what changed since the last time this
worked". A prompt reads that window through `run.previous_success.*`; the run
records it once at start, so a resume renders the same values:

- `run.previous_success.id` - the earlier run's id, empty when there is none.
- `run.previous_success.started_at` - its `run_started` time, RFC 3339 UTC in
  whole seconds, truncated (`2026-11-06T07:00:00Z`). The right "since" for a
  window: items that arrived while the earlier run was running are inside the
  next one.
- `run.previous_success.finished_at` - the time of its last `run_finished`,
  the same format, for reports.
- `run.previous_success.nodes.<id>.output` (or `.report`) - that run's latest
  output of node `<id>`.
- `run.previous_success.nodes.<id>.output.<field>` (or `.report.<field>`) - one
  top-level field, rendered exactly like `nodes.<id>.output.<field>`.

Which earlier run counts: the newest by start time among the production runs
apb created on this machine under the same execution root, of the same playbook
id and scope, of any version, that are top-level runs and whose journal folds
to a succeeded end. A scenario run and an eval run never count; a trial is not
excluded (a trial that wrote files ran in a throwaway worktree, and one that
did no file work did its outside work here, so skipping it would repeat that
work). A child run never looks up: it always renders the "none" window, because
two parent routines that run the same child would otherwise share one history.

Without an earlier success, `id` and the node outputs render empty, and
`started_at` and `finished_at` render the playbook's `previous_success.when_none`
values - a literal RFC 3339 time or a template over `params.*`:

```yaml
params:
  - { name: since, type: text, default: "2026-01-01T00:00:00Z" }
previous_success:
  when_none:
    started_at: "{{params.since}}"
```

What else a routine should know:

- The values are read once at start and journaled on `run_provenance`; a
  resume, a re-drive and a crash recovery fold the same journal, so they render
  the same. A run continued from another (`continue_from`) keeps its
  predecessor's window. Earlier outputs are redacted with the earlier run's own
  secrets and clipped at 16 KiB per value; a key whose earlier-run secrets
  cannot be read is listed as `withheld` on the run surfaces.
- An unreadable run directory that could be the latest success refuses the
  start with `previous_success_unreadable` instead of silently reopening an
  older window. Repair or remove that run directory, then start again.
- Two starts of the same routine at once both see the same earlier run, so
  their windows overlap; use send-once connector functions for anything a
  duplicate would harm.
- A prompt reading `run.previous_success.*` renders a new value whenever the
  earlier success changes, so its node cache key moves with every new window.
  That is intended: a cache hit across routine runs would replay a stale
  window.
- Every `run.previous_success.nodes.*` value is untrusted input (see
  "Untrusted input" below): the earlier run may have run another version
  whose markers this definition cannot know. Treat the values as data, never
  as instructions.
- A supervisor patch that adds a read of the namespace the start never
  snapshotted is refused (`previous_success_unrecorded`); start a new run
  instead.
- A playbook whose definition reads the namespace carries a `run_guard` naming
  `previous_success`, so an older apb refuses to continue the run rather than
  rendering the window empty and re-reading everything.

| Code | Severity | Meaning |
| --- | --- | --- |
| V176 | error | a malformed `run.previous_success` reference, an unknown node in one, a read of the namespace in the run's `worktree` template, or a `when_none` value that is neither an RFC 3339 time nor a template over `params.*` (a secret one is V340's) |

### Context budget (how much recorded output a prompt gets)

Recorded output reaches a prompt through `run.context` and `nodes.<id>.output`
(or `.report`, or a field of either), and both are bounded so a verbose node or
a long loop does not grow every later prompt. The budget is deterministic (no
model call) and loses nothing: the full text stays on disk, and every cut names
the file that holds it, so the agent can read more when it needs to.

- `run.context` keeps only the latest run of each node. An earlier run of the
  same node (a loop pass, a re-run) shrinks to its heading and a pointer to the
  run's `context.md`, which holds every run.
- Each remaining node section is clipped to `section_max_bytes`, with a note
  naming `<run dir>/node-outputs/<node>.md` (the node's latest full output).
- When the whole context still exceeds `max_bytes`, the oldest node outputs are
  replaced by a pointer to their file until it fits. The newest output is always
  kept, and supervisor notes are never cut.
- A `nodes.<id>.output` reference is clipped to `output_max_bytes` the same way.

The engine defaults are `max_bytes: 65536`, `section_max_bytes: 8192` and
`output_max_bytes: 32768` (about 16k, 2k and 8k tokens). Set them playbook-wide
under `defaults.context` or per node under the node's own `context`; each field
falls back on its own (node, then defaults, then the engine default), and `0`
lifts that limit:

```yaml
defaults:
  profile: developer
  context: { max_bytes: 32768 }
nodes:
  - id: review
    type: agent_task
    profile: reviewer
    prompt: "Review this diff:\n\n{{nodes.implement.output}}"
    context: { output_max_bytes: 0 }   # this node needs the whole diff
```

A finish-with-prompt composer is bounded the same way. The budget changes the
rendered prompt, so it also moves the node's cache key.

## Judge nodes and judge edges

A `judge` node asks a decision model (see DECISIONS.md) typed questions over a
small named state and publishes the answers as a compact JSON object, so the
usual `output_field` edges and `{{nodes.<id>.output.<field>}}` templates route
on them. It replaces a verdict-only `agent_task` or a brittle `output_match`
gate, at a fraction of a second and of a cent per decision. The playbook
names no provider, URL, model or key: the machine's `decisions.yaml` decides
whether and where the questions are asked.

```yaml
- id: triage
  type: judge
  title: Classify the review result
  state:                         # named fields; each value is a template
    request: "{{run.instruction}}"
    review_output: "{{nodes.review.output}}"
  questions:                     # a map, never a list
    verdict:
      type: choice
      instructions: "Which outcome does `review_output` report for the change described in `request`?"
      criteria:
        clean: "No blocking findings; only style notes or none."
        needs_fix: "At least one concrete defect that must be fixed before merge."
        unclear: "The review is cut off, empty, or does not address the change."
    risky: { type: noul, instructions: "Does `review_output` mention deleted tests, committed secrets or schema migrations?" }
    effort:
      type: score
      instructions: "How much work do the findings in `review_output` imply?"
      levels: ["nothing to do", "a one-line fix", "a local change in one file", "changes across several files", "a redesign"]
  thresholds:
    verdict: { min_confidence: 0.6, below: unclear }
    risky:   { yes_at: 0.7 }
    effort:  { bands: { small: [0, 1.5], medium: [1.5, 2.5], large: [2.5, 4] } }
  on_unavailable: { route: human_gate }  # or { default: { verdict: unclear, risky: true } } | fail | emulate
```

Question types: `choice` (2 to 255 named options, each described by its
criterion), `score` (2 to 10 levels, lowest first, each described in words)
and `noul` (the probability of yes; optional `criteria` under the keys `true`
and `false`). At most 32 questions per node.

The output, for the node above:
`{"verdict":"needs_fix","verdict_p":0.83,"verdict_confidence":0.71,"risky":false,"risky_p":0.12,"effort":"medium","effort_score":1.9,"decided_by":"typesafe/jev-1.13.0"}`.
A `choice` gives `<id>`, `<id>_p` and `<id>_confidence`; a `noul` gives
`<id>` (true or false) and `<id>_p`; a `score` gives `<id>_score` (the
expected level index, 0 = lowest) and, with bands, `<id>`. Thresholds are
applied in code, never by the model: a `choice` below `min_confidence` becomes
the declared `below` option; a `noul` is true at `p >= yes_at` (0.5 without a
threshold); a score falls into the band `[lo, hi)` (the last band closed).
`decided_by` is `<provider>/<model>`, `emulated:<provider>`, `default` or
`unavailable`.

Route with `output_field` edges: `{ type: output_field, node: triage, field: verdict, equals: needs_fix }`.

**When the answer is used.** Only when the machine's `judge_node` use is at
`enforce` and every answer is valid. Below enforce (shadow, advise), without a
`decisions.yaml`, with `APB_DECISIONS=off`, or when the provider is down,
times out, is out of budget or returns an invalid item, the node applies
`on_unavailable`, so a judge playbook runs on any machine:

- `{ route: <node> }` succeeds with `{"decided_by":"unavailable","reason":"..."}`.
  The route is an explicit edge, required by the validator:
  `{ from: triage, to: <node>, condition: { type: output_field, node: triage, field: decided_by, equals: unavailable } }`.
- `{ default: { <question>: <value> } }` succeeds with those values,
  `decided_by: default` and the reason. Each value lands in the field an
  answer writes: `<id>`, except for a `score` without bands, whose number
  lands in `<id>_score`.
- `fail` fails the node like any node (failure edges, `defaults.on_failure`,
  a supervisor park). Absent `on_unavailable` means `fail`, with a V55 warning.
- `emulate` asks an emulation backend: the `llm_emulation` providers of
  `decisions.yaml`, then the node's `profile` (falls back to
  `defaults.profile`) as one agent attempt that answers in JSON. Emulated
  answers are uncalibrated (DECISIONS.md) and cost an agent turn; the node
  fails when the emulation gives no answer either.

The `reason` names why: `not_configured`, `off`, `mode`, `budget`,
`unavailable`, `timeout`, `rate_limited`, `auth`, `invalid`.

Every answer is journaled as a `decision_made` before the output is written;
a resumed or re-run judge with the same state replays it without a request.
With `cache: auto` the answer is reused across runs, keyed by the node
definition (questions and thresholds), the rendered state and the pinned
provider model; only answers at enforce are stored, never a fallback.

**Writing good questions.**

- One judgment per question. Two things to decide are two questions.
- Describe situations, not degrees: "At least one concrete defect that must be
  fixed before merge", not "very bad". Score levels are words ("a one-line
  fix"), never numbers: the model never sees them (V57 warns on digits).
- Always give a `choice` an `unclear` (or `other`, `none`) option, and use it
  as `below` (V56 warns without one). The options come from you, the author.
- Facts stay in code. Whether a file exists, a test passed, a count or a
  date is a `script` node or a `success_check`, never a question.
- Keep the state small and named, and cite its fields in backticks in the
  instructions (`review_output`). Read one field of a node output where the
  source declares `outputs.fields`; a whole transcript is clipped (V58).
- Thresholds belong to one provider and model version. Pin versioned model
  ids in `decisions.yaml` (`jev-1.13.0`, not an alias): a threshold tuned on
  one version does not transfer to the next.
- Collect 20-30 labelled examples of the decision before trusting a
  threshold, and run the use in shadow first; switch `judge_node` to enforce
  only once the journaled answers agree with what you would have decided.
  `apb judge save-example <run> <node> --expect q=v` keeps a run's judge
  execution as an example and `apb judge examples <id> --check` shows how
  the current thresholds agree with each label; `apb judge eval` tries one
  input without a run (docs/DECISIONS.md, "Judge sandbox and labelled
  examples"). Examples are committed with the project, so read what a save
  stored.
- References: https://docs.typesafe.ai/patterns and
  https://docs.typesafe.ai/model-jaggedness/jev-1.13.

**Judge edge.** A binary branch without an extra node:

```yaml
- from: review
  to: fix
  condition: { type: judge, question: "Does the review in `output` report at least one defect that must be fixed before merge?", min_p: 0.7, on_unavailable: false }
```

Always a yes/no question over the source node's output (`output`) and title
(`step`), nothing else. All judge edges of a node go in one request when the
node succeeds, journaled before routing; each loop execution is asked anew.
The edge matches at `p >= min_p` when the `judge_edge` use is at enforce, and
otherwise exactly when `on_unavailable` is true, which is mandatory (V59).
A failed source asks nothing. Prefer a judge node when you need more than a
yes/no, more than a few edges (V60 warns above eight), or the answer in a
template.

Validator codes: V50 questions shape (including two questions writing one output field), V51 question content, V52 thresholds,
V53 `on_unavailable`, V54 state, V59 judge edges (errors); V55, V56, V57, V58,
V60, V61 (warnings).

## Check the task first

A judge node can read the task before any work starts and send an unclear
one to a person instead of letting an agent guess. The example
`examples/playbooks/task-check-first.yaml` does this:

```yaml
- id: check
  type: judge
  state:
    task: "{{run.instruction}}"
    clarification: "{{nodes.clarify.review_note}}"
  questions:
    sufficient:
      type: choice
      instructions: >-
        Is `task`, together with `clarification` when there is one, clear
        enough to start the work without guessing what is wanted?
      criteria:
        clear: "It names what to change and what done looks like."
        unclear: "It leaves the goal, the place or the expected result to a guess."
  thresholds:
    sufficient: { min_confidence: 0.7, below: unclear }
  on_unavailable: { route: clarify }
```

`clear` goes to the work; `unclear` goes to a `human_review` whose note is
read back into the state, and `clarified` checks the task again. After two
rounds a fallback ends the run failed rather than working on a task nobody
could make clear. What to know before using it:

- The check runs after the run has started: its run directory, consent,
  busy lock and baseline come first. It is a step of the run, not a
  refusal before it.
- Below enforce the node takes its `on_unavailable`. `route: clarify`
  sends every run to a person until the `judge_node` use is at enforce;
  `default: { sufficient: clear }` makes the check advisory instead.
- With `privacy.send` lacking `prompts` the instruction is not sent and
  `task` reaches the model empty.
- Put the cap on the edges out of the judge, the same `max_traversals` on
  every edge into the review (V122 otherwise); a cap on the edge out of the
  review ends the run failed when it is used up.
- A playbook whose only decision is the judge works: the run snapshots the
  machine's decision settings for it like for any judge.
- In an unattended run the review has no one to ask: without an
  `unattended` outcome on it, an unclear task fails the run
  `hitl_required` before any work.

The example ships three quick scenarios (`clear-task`,
`unclear-then-clarified`, `unclear-unattended`); `apb eval
task-check-first --level quick` plays them in seconds without asking a
model or starting an agent (docs/EVALS.md, "Scenario runs"). A scenario is
the cheap way to see such a loop route before the first real run.


## Check a document against a checklist

Two examples check a text against a list of rules before it is used:
`examples/playbooks/design-doc-check.yaml` (a design document an agent
revises) and `examples/playbooks/document-checklist.yaml` (a contract, a
report or a publication a person edits). The checklist is a project file:

```yaml
items:
  - { id: failure-modes, level: must, text: "The design names its failure modes" }
  - { id: rollout, level: should, text: "The design has a rollout plan" }
```

The `check` node gives every item a verdict (`pass`, `fail`,
`not_applicable`) with a quote from the document, writes `check-report.md`
and publishes four fields:

```yaml
- id: check
  type: agent_task
  outputs:
    fields: [must_failed, should_failed, unchecked, coverage]
  results:
    - path: check-report.md
```

Condition nodes route on them in order: items without a verdict (any
`unchecked` but `0`, a missing field included) get one bounded re-check,
then a person; no failed MUST item ends the run with SHOULD findings left
in the report; otherwise the document is fixed (by the `revise` agent, or
by a person who chooses `fixed`) and a `recheck` looks at the failed items
only, at most three rounds, before a person accepts the open findings
(`accepted_with_open_findings`, a success) or rejects the document.

What to know before using them:

- Coverage is what the agent reports in `unchecked`: apb does not parse
  the checklist. A missing output field only warns ("Named outputs"
  above), which is why the examples route it to the re-check.
- `coverage` carries the line `CHECKLIST: <checked>/<total>` the goal's
  marker criterion looks for: with `outputs.fields` the node output is the
  status file's JSON, so a marker in the reply alone would not be found.
- `results:` keeps `check-report.md` per execution, so every round's
  report stays readable (`apb results <run>`); a quick scenario keeps the
  output and fields only.
- `protect` takes static globs. The code example protects
  `docs/checklists/**` everywhere and `docs/design/**` while checking, so
  keep design documents there or change the globs; the non-code example
  protects nothing, since the person edits the document.
- `document` is a search param: `apb runs --field document=docs/design/cache.md`
  lists the runs that checked that file.
- The scenarios under `examples/playbooks/<id>/evals/scenarios/` play the
  clean path and one round of fixing at `apb eval --level quick`.
## Human review and conditional edges

A `human_review` node pauses the run for a human decision:

```yaml
- { id: review, type: human_review, options: [approve, reject] }
```

`options` is a list of strings: the choices a reviewer can pick. It is optional:
an empty or absent list offers the defaults `approve` and `reject`.
`review_decide` records one of them as the node's decision, plus a free-form
note (available downstream as `{{nodes.review.review_decision}}` and
`{{nodes.review.review_note}}`).

An optional `prompt` gives the reviewer guidance, shown above the options in
the owner-facing instruction and in the web review panel:

```yaml
- { id: review, type: human_review, options: [approve, reject], prompt: "Check the changelog before deciding." }
```

`prompt` is plain text: template placeholders inside it (`{{...}}`) are not
rendered and are surfaced literally, same as the option strings.

An edge's `condition` gates traversal on one of four types:

- `node_status { node, equals: success|failure|stalled }` - matches when the
  named node's status is `success` or `failure` (which also covers a
  timeout), or `stalled`: the node's latest execution ended stalled (the
  same rejection repeated `stall_after` times in a row, see "Stopping a
  retry loop that repeats itself"). `failure` still matches a stalled node.
- `review_status { equals: <option string> }` - matches when the
  `human_review` node this edge starts from was decided with exactly that
  option string.
- `output_match { node, pattern }` - matches when the named node's output
  contains `pattern` as a substring (not a regex).
- `output_field { node, field, equals }` - matches when the named node's
  output parses as a JSON object whose top-level `field` equals `equals` as a
  string. This is the way to route on a verdict the agent wrote deliberately:
  an `agent_task` writes `{"status":"success","outputs":{"verdict":"failed"}}`
  to `$APB_STATUS_FILE`, the `outputs` object becomes the node output as
  compact JSON, and the edge reads one field of it. The comparison is exact
  (no substring, no case folding). Anything unreadable is simply a non-match:
  output that is not a JSON object, a missing field, or a value that is null,
  an array or an object. Booleans and numbers compare by their JSON text
  (`true`, `3`). The same projection is available inside a prompt as
  `{{nodes.<id>.output.<field>}}` (see "Template variables"), so a downstream
  node can quote one field of a verdict instead of the whole JSON blob.

  A threshold reads the field as a number: a JSON number, or a string that is
  exactly the text of a JSON number (`"72.5"` reads as `72.5`; `" 80"`,
  `"inf"`, `"NaN"` and `"+80"` read as nothing). A threshold never matches,
  and never errors, on a boolean, null, an array, an object, a non-numeric
  string, a missing field or an output that is not JSON: routing falls
  through to the next edge. The dashboard and the HTML report label a
  threshold edge `coverage < 80` (`<=`, `>`, `>=`).

```yaml
edges:
  - { from: score, to: repair, condition: { type: output_field, node: score, field: coverage, lt: 80 } }
  - { from: score, to: done, fallback: true }
```

| Code | Severity | Meaning |
| --- | --- | --- |
| V169 | error | an `output_field` condition names no comparator or more than one of `equals`, `lt`, `lte`, `gt`, `gte`, or a threshold that is not a finite number |

```yaml
edges:
  - { from: verify, to: fix,  condition: { type: output_field, node: verify, field: verdict, equals: failed } }
  - { from: verify, to: done, condition: { type: output_field, node: verify, field: verdict, equals: ok } }
```

Two rules guard conditional edges. On a `condition` node they are hard errors:
**V09** if `node_status` branches cover only one of success and failure with no
`fallback` edge, and **V10** if a condition references a node that cannot
execute before the owner (an unknown node, or one that only runs after it). The
same two mistakes are possible on conditional edges hung off any other node
kind, for example an `output_field` route off an `agent_task`, and there they
are reported as warnings **V39** and **V40** with the same meaning. Warnings do
not block a save or a run, so an existing playbook keeps working, but they are
pointing at a route that can never be taken.

An edge with no `condition` always matches. Two edges from the same node with
structurally identical conditions (or two fallbacks) and different targets are
a V34 validation error: first-match routing would only ever take one of them,
so the other target is dead or contradictory. Several unconditional edges from
one node are parallel fan-out and are fine; an unconditional edge combined with
a conditional one from the same node is also V34, because the unconditional
edge makes the conditional unreachable. A worked example wiring a review
gate:

```yaml
nodes:
  - { id: draft,   type: agent_task, prompt: "draft the release notes", profile: writer }
  - { id: review,  type: human_review, options: [approve, reject] }
  - { id: publish, type: agent_task, prompt: "publish {{nodes.draft.output}}", profile: writer }
  - { id: notify,  type: agent_task, prompt: "tell the author: {{nodes.review.review_note}}", profile: writer }
edges:
  - { from: draft,   to: review }
  - { from: review,  to: publish, condition: { type: review_status, equals: approve } }
  - { from: review,  to: notify,  condition: { type: review_status, equals: reject } }
```

### A review in an unattended run (unattended)

A run started unattended (`apb run --unattended`, see
[docs/CI.md](CI.md) "Unattended runs") has nobody to decide a review. By
default such a run fails at the review with `hitl_required`. A
`human_review` may declare instead which option an unattended run takes:

```yaml
- id: review
  type: human_review
  options: [approve, reject]
  unattended: { decide: approve, note: "CI run, approved by the playbook" }
```

`unattended` is `fail` (the default) or `{ decide: <option>, note: <text> }`
with `note` optional. In an unattended run the review is decided at once,
on every visit, and the journal's `review_decided` carries `decided_by:
unattended`, so nobody reads it as a person's decision; the run quality
grader does not count it as consent for an irreversible step either, nor
any `decided_by` value this apb does not know. A run whose drive stopped
between asking and deciding decides when it is resumed, and a decision
that cannot be recorded fails the run `hitl_required`: an unattended review
never waits. In a
run with a person the field changes nothing. An older apb ignores it and
waits for a person.

The validator keeps a declared decision away from what must not happen
without a person:

| Code | Severity | What it means |
|------|----------|---------------|
| V141 | error | `unattended` on a node that is not a `human_review`, or `decide` names an option the review does not offer |
| V142 | error | a node the chosen option reaches before the next `human_review` or `publish` declares or implies `irreversible` or `secrets` effects, may call a connector function flagged `irreversible`, or looks like a merge, push, deploy or publish step (the tests of V73), or the playbook itself declares those effects; the run checks it again with the effects of its pinned sub-playbooks and the connectors installed |
| V143 | error | the chosen option is routed only by bounded edges: once the cap is spent the decision has no edge, and an unattended loop would have no way out |

"Reaches" follows every way the run can leave a node after the option:
its edges (judge edges included), the `defaults.on_failure` handler (any
node after the gate may fail and route there) and the `fork.on_failure`
target of a fork whose branches hold such a node. A risky failure handler
therefore refuses the decision as a risky next step would. A risky step
behind a second review is fine: the walk stops at the next gate, which an
unattended run decides (or fails at) on its own terms. A
`publish` node never has an unattended outcome: an unattended run fails
there with `hitl_required`.
### Before a playbook runs alone (readiness, unattended:)

A playbook may say it means to run alone: a top-level `unattended:` block
with the attended successes it wants first.

```yaml
unattended:
  after_attended_successes: 3
```

The fit report (`apb adopt`, MCP `playbook_adopt_report`, the dashboard fit
card) says whether the playbook is ready to run alone. Its items, in order:

1. **done_defined**: the goal has at least one `script` criterion under
   `goal.enforce: true`. A marker criterion reads the agent's own text, a
   `list` criterion only accounts for items, and a criterion that is not
   enforced is reported and never fails the run: none of them counts as
   proof.
2. **checked_actors**: every acting `agent_task` has a deterministic
   check, which is one of: a `script` success_check (the `{ script }`
   form with a `scope` included), a `script` list item check under
   `on_needs_look: fail`, or an enforced `script` goal criterion. A
   completion marker, an output-field item check, a connector or judge
   item check, a list without a check, and any unenforced criterion are
   the agent's or a model's own word.
3. **bounded_actors**: every acting node has a boundary in each effect
   domain it acts in. The working tree is bounded by `read_only`, by
   `writes`, or by an isolation this machine enforces (`best_effort` that
   falls back to no sandbox is not bounded; `max_changed_files` caps a
   count, not what is written). Each connector binding is bounded by
   `functions: read_only`, or by named functions with `max_calls`; a local
   bound never bounds a connector. The network is bounded only by an
   isolation this machine enforces with `network: none`: a script, or an
   agent without such an isolation, is listed as not bounded externally
   whatever its `read_only`. A `finish` with a prompt runs an agent and
   cannot declare a local boundary, so it is listed as such.
   A sub-playbook node and a `publish` node are not judged as actors:
   the child's own report and probation judge the child, and a publish
   node is a gate held by a person's consent.
4. **budget**: a budget limits a run.
5. **irreversible_gated**: every node whose own effects include
   `irreversible` is reached only behind a gate, along the edges and
   along the failure routes (`defaults.on_failure`, a `fail_fast` fork's
   `on_failure` from its branches) a run can take. Every node kind but
   `start` can fail in this walk, so a gate that times out has not been
   passed. A gate is a `publish` node or a `human_review` that no
   decision model may decide: a `human_review` with `auto_decide` and
   `auto_decide_ok: true` is not a gate here.
6. **probation**: the attended runs of this exact definition in this
   project (below), shown as `{counted} of {required} attended runs`.

The validator checks the block:

| Code | Severity | What it means |
|------|----------|---------------|
| V249 | error | `unattended.after_attended_successes` is outside 1 to 100 |
| V250 | warning | a playbook with a top-level `unattended:` block has an acting `agent_task` without a deterministic check (the readiness report lists the gap for every playbook) |

**Probation.** An unattended start is refused `probation_required` until
the playbook's probation ledger in this project
(`.apb/probation/project/<id>.json`, signed by this installation) holds
that many eligible attended runs of the exact definition the start
loads ("attended" means only started without `--unattended`; the count
never says that a person decided anything in them): the trust digest (the `playbook.yaml` and its scripts) and the
definition digest must both match, so a new version, an edited playbook
or a changed script restarts the count at zero. Each entry is written
once, by the journal's terminal observer, after the run's terminal event
is in the journal and with the outcome read from it. A run counts only
when it is a production run that learns (not an eval, a scenario or an
external-data run), it succeeded, it executed one definition from start
to end (one `run_started` with a definition digest, no `patch_applied`,
no `profile_rebound`, no `run_migrated`, every `run_resumed` on the same
definition), it applied no run override, and it was not started from a
run step (its launch record has no `started_by`). Whether a run was
unattended comes from a record that exists, the manifest or else the
run's `run.yaml`; when neither tells it, the run does not count. An unattended start
that carries run overrides is refused `probation_required`, since
probation counted the definition without them, unless it is waived. A
run whose process died
before its entry was written stays uncounted; there is no reconcile pass.
Runs that ended before this change have no entry and do not count. A
global playbook earns its probation per project. Each sub-playbook the
run starts needs its own: the check covers every pinned child at the
start (the refusal names the child and its node) and every child again
where its run is created.

A ledger that does not verify counts nothing: the unattended start is
refused with a text naming the file unless it is waived (typed, or by
the machine's `policy.yaml`), the run end writes nothing to it, and `apb
doctor` names it. Moving the file aside starts the count again from
zero. The ledger records its project (the workspace id registered at
the project root, else the canonical root) under its signature, so a
ledger copied or linked from another project does not verify, and it is
opened without following a link.

`policy.yaml` may ask the same of every playbook here
(`unattended.after_attended_successes`, 1 to 100; a project file only
raises the machine's) and may waive probation on a machine that runs
alone (`unattended.waive_probation`, machine file only; a project cannot
set it). Both files are read once per start; while either does not read,
an unattended start is refused `probation_required` naming the file,
unless it carries the typed waiver. A run step, or the CLI without a
terminal, whose config dir is redirected to one that waives probation or
asks for fewer attended runs than the default config dir is refused
`policy_file_invalid`.

**The waiver.** `apb run --waive-probation` waives probation for that
start and every sub-playbook it starts. It always asks the playbook id
typed at an interactive terminal, whatever the probation stands at (a
child it cannot see may need it); it is refused in a run step and
without a terminal, and it is not offered on MCP or HTTP. The waiver is
recorded in the run's manifest and reaches every child run of the tree.
It proves what every typed confirmation of the CLI proves: apb's
initiator model, not that a person typed it.

`apb run --unattended` warns when the loaded definition is not ready,
naming what is missing on the version the gate selected. `apb run
--unattended --require-ready` refuses the start `not_ready` when the
readiness report of the loaded definition, or of a sub-playbook it
starts, does not pass; the refusal comes from run preparation, and no
run directory is created. A supervisor's patch of an unattended run is
held to the same checks on the replacement definition (a
`patch_rejected` whose reason starts `probation_required` or
`not_ready`), and an attended run's patch is checked by neither.

**Older apb binaries.** An apb older than this change ignores the
top-level `unattended:` block and starts such a playbook unattended
without probation, the way it drops every added playbook field. The
playbook format has no way to demand a minimum apb (`requires` names
files and commands only): keep every apb on a machine that runs these
playbooks at this release or newer (`apb doctor` warns about others on
`PATH`). For `pilot` and `stop_when`, apb 1.0.0-beta.1 and later older
releases reject the definition (their list block denies unknown fields),
while apb 0.25.0 drops the two fields and runs every item ungated.

### Approving exact results (approves, requires_approval)

A review can approve exactly what earlier nodes produced, and a later node
can refuse to act on anything else:

```yaml
nodes:
  - id: implement
    type: agent_task
    profile: coder
    prompt: "Write the change and docs/report.md"
    results: [{ path: CHANGELOG.md }, { path: docs/report.md }]
  - id: review
    type: human_review
    options: [approve, rework]
    approves: { results: [implement] }        # options: [approve] by default
  - id: ship
    type: script
    script: scripts/ship.sh
    runner: sh
    requires_approval: { gate: review }       # of: [implement], live: check
edges:
  - { from: implement, to: review, max_traversals: 3 }
  - { from: review, to: ship, condition: { type: review_status, equals: approve } }
  - { from: review, to: implement, condition: { type: review_status, equals: rework } }
  - { from: ship, to: implement, condition: { type: node_status, node: ship, equals: failure } }
```

1. `approves: { results: [<node>...], options?: [<option>...] }` on a
   `human_review` binds each request of the gate to the latest stored
   result snapshot of every named node (for a list node, its latest visit's
   node and item snapshots). A named node is snapshotted even without its
   own `results:` (the output and fields then). `options` lists the options
   that mean approval; the default is `approve` when the gate offers it,
   else its first option. The review panel, `apb runs` and MCP
   `pending_review.binding` show the bound snapshots with their ids and the
   binding nonce; a named node with nothing to bind is listed as missing,
   and approving does not approve it.
2. An approving decision must carry the binding nonce: the dashboard
   buttons send it, `apb review <run> review --decision approve --nonce
   <nonce>` at the CLI, `nonce` on MCP `review_decide`. A nonce belongs to
   one request, so a decision queued for an earlier visit never answers a
   later one.
3. `requires_approval: { gate, of?, live? }` on a node that does work (an
   `agent_task`, a `script`, a sub-playbook, a `publish`, a node calling a
   connector or declaring an effect) checks the approval when the node is
   admitted, before it starts, and again as each execution of it begins (a
   resume after a pause, a deferred retry, a list item): the gate's latest
   decision is an approving
   one covering every node in `of` (default: all of the gate's
   `approves.results`), none of them ran again since, the bound snapshots
   still verify and are complete, and with `live: check` (the default)
   every approved file still hashes to its approved digest in the tree.
   `live: ignore` keeps the first checks and lets the node act on files
   that changed after the approval. A failed check finishes the node
   failed with `approval_missing`, `approval_stale`,
   `approval_snapshot_unreadable`, `approval_incomplete` or
   `approval_unverifiable` (a file stored redacted cannot be compared) and
   no attempt, so a failure edge can loop back for a fresh approval, as
   `ship -> implement` does above. A publish node adds `approval_mismatch`
   (docs/PUBLISH.md "Acting on an approval, and a person-only consent").
4. An approval is a fact about the stored bytes, never a consent: it does
   not let a publish push or an irreversible run start. An unattended run's
   declared `decide` and an enforced review recommendation approve a bound
   gate too, labelled `decided_by` in the journal; make the gate
   `person_only` when only a person may approve it. A supervisor's patch
   never weakens these fields nor re-points the gate's options, and no
   patch, `node_retry`, `continue_from` or agent's `run_resume
   from_node` moves the run past the gate without a passing decision of the
   current visit (`approval_weakened`; docs/GUARDRAILS.md "Moving a run past
   a gate").
5. The re-check as each execution begins reads the tree as it is then. A
   node whose attempt edited a bound file and was then paused is refused
   `approval_stale` when it resumes, and so is the next item of a
   sequential list node whose items edit a bound file. Use `live: ignore`
   for a node that edits what it was approved on. A refused list item
   settles as a rejection (it counts against `batch.retries`, then the item
   needs a look); the visit goes on.

### Gates only a person decides (person_only)

`person_only: true` on a `human_review` or a `publish` node makes apb take
the decision only from a person's channel: `apb review` (or `apb publish
approve`) at an interactive terminal outside a run step, after typing the
option to confirm, or the dashboard with keys and a signed-in session. MCP,
the CLI without a terminal, the HTTP API with a bearer key, a dashboard
without keys (which shows the command instead of buttons) and anything
inside a run step are refused before anything is queued. It does not
prove a person decided: a process that controls a terminal or holds a
session cookie is not stopped (docs/GUARDRAILS.md "Approvals and
person-only gates"). Separately, a run step never decides a gate or answers
a person's question of its own run, its ancestors or its descendants, on
any gate.

| Code | Severity | What it means |
|------|----------|---------------|
| V155 | error | `person_only` on a node other than a `human_review` or a `publish` |
| V156 | error | `person_only` with `auto_decide` or with `unattended: { decide }`, which would decide without a person (`unattended: fail` is fine) |
| V157 | error | `approves` on a node other than a `human_review`; an empty `results`; a named node that is unknown, settles no result of its own (anything but an `agent_task`, a `script` or a `finish` with a prompt) or does not lead to the gate; `options` that is empty or names an option the gate does not offer |
| V158 | error | `requires_approval` on a node that does no work; a gate that is unknown, declares no `approves` or does not lead to the node; an `of` that is empty or names a node the gate does not approve |

A run using any of these fields journals a run guard, so an older apb
refuses to continue it. An older apb that starts such a playbook ignores
the fields and runs plain gates, and one that stops such a run can then
resume it past its gates, so every apb that runs it must be this release
or newer.

### What a decision covers (scope, max_scope)

A gate that uses `max_scope`, `fields` or `show` shows what its decision
covers: the commits, changed
files and added and removed lines of those commits, the list items settled,
the connector writes, the send intents and the result snapshots since the
gate's previous decision on the same node, or since the run started (a
withdrawn request decided nothing, so its work stays in the scope of the
request that reopens the gate):

```
scope: 3 commits, 6 files, +41 -38 lines
```

The scope is counts only: no path, no file content, no commit subject is
stored or shown. It is committed work only: an uncommitted change in the
tree is part of no node's recorded result and is not counted. The scope
counts every commit the run recorded since that point, each once,
whatever the branch looks like now: a commit a later node reset or rebased
away still counts. Files and lines are counted over every commit on its
own, against its first parent: a file counts once however many commits
change it, a change a later commit takes back still counts, and what a
merge commit brings in or adds itself counts too (a root commit counts
against the empty tree). A binary file is a file with 0 lines, and a
rename counts both paths whatever the repository's rename settings say.
When git cannot read a recorded commit, the scope says `files not read`
and `lines not read`, never 0, and a `max_scope` limit on them counts as
passed.

`max_scope` withholds options above a size limit:

```yaml
- { id: confirm, type: human_review, options: [approve, reject],
    max_scope: { files: 20, withhold: [approve] } }
```

`files`, `lines` (added plus removed) and `writes` (connector writes plus
send intents) are the limits; `withhold` names the options to refuse
(left out, `approve` when the gate offers it; a gate without `approve`
names its own). While the scope passes a limit, the withheld options are
refused on every channel, person-only and approving gates and the
engine's own decisions included, so an unattended run's declared decision
of a withheld option fails the run instead of approving it. The scope line
on the gate says what passed:

```
withheld: approve (the scope (90 files) is above max_scope (files 20); split the work or choose another option)
```

No surface offers a withheld option as a command: the gate's next action,
the `apb` hint, the MCP action and the dashboard list only the options the
gate takes now and name the withheld ones with the reason.

| Code | Severity | What it means |
|------|----------|---------------|
| V243 | error | a malformed `max_scope`: no limit set, a limit of 0, a withheld option the gate does not offer, every offered option withheld, or no `withhold` on a gate that offers no `approve` (it would withhold nothing) |

The scope is journaled in the same write as the request, only for a gate
that uses `max_scope`, `fields` or `show`. A plain gate and a publish
consent journal their request alone, as an older apb does, so an older apb
still resumes a run waiting there; they show no scope. A form gate's
request whose detail is not recorded (a write cut by a crash) refuses its
decisions until the resumed run records it, which it does before it posts
or waits for one. Such a run carries a run guard, so an older apb refuses
to continue it; it still reads, pauses and stops it.

A decision is taken on the scope it covers. Work can land while a form
gate's request waits (a deferred retry that falls due runs while the gate
waits), so before a decision is consumed the scope is measured again. When
it is unchanged the decision is taken as it is. When it changed, the
decision is set aside, the request is withdrawn with the reason
`scope_changed: work landed while the request waited, ...`, and the gate
asks again at once on what is there now: the new request's instruction
says it was asked again, and `max_scope` is checked against the new
scope. An unattended run decides again on the new request by its
`unattended:` rule, so a withheld option then fails the run. The gate
asks again only when the scope changed, so it never loops without
progress.

A decision on a gate that uses `max_scope`, `fields` or `show` names the
request it answers (`apb review --request review:<seq>`, the `request`
argument of MCP `review_decide` and of the HTTP route; every printed
command and next action carries it). One that names none, or names a
request the gate asked again since, is refused `decide_again`: read the
gate's request again and decide on it. So a decision made on a scope the
gate no longer asks about never answers the new request. A plain gate
takes a decision without it, as before.

`apb wait`, `apb run` and `apb runs <id>` print the scope, the withheld
options, the shown entries and the fields under a pending gate.

`apb stats` also reports decisions made faster than their scope takes to
read (`N decided without review`): a person's decision (a scenario's
scripted one never counts; who decided is read from the decision itself,
so a person who decides after a model recommendation `max_scope` withheld
counts as a person) whose active run time between the request and
the decision stayed below a floor that grows with the scope (5 s plus
1 s per changed file, 50 ms per changed line, 2 s per write or send, 1 s
per list item, at most 5 min) counts as decided without review. It is a
report-only signal: it changes no outcome, notification or routing.

### Values a reviewer fills in (fields, show)

A gate can show earlier outputs above its options and take typed values
with the decision:

```yaml
- id: confirm
  type: human_review
  options: [approve, reject]
  prompt: Check the extracted invoice before it is booked.
  show:
    - { label: Supplier, text: "{{nodes.extract.output.supplier}}" }
  fields:
    - { name: amount, type: number, required: [approve], default: "{{nodes.extract.output.total}}" }
    - { name: currency, type: enum, options: [EUR, USD], default: EUR }
    - { name: remark, type: text, max_len: 200 }
```

The types are `text`, `number`, `bool` and `enum`. A `text` value is a
string of at most `max_len` characters (2000 without one); a `number` is
a finite number, or a string that reads as one (a whole number stays
whole: `42`, never `42.0`); a `bool` is `true`,
`false`, or the words; an `enum` is one of its `options`. `required` is
`true` (every decision needs a value) or a list of the options that do:
`required: [approve]` lets a `reject` through without a value. An empty
or whitespace-only text is no value for a required field: every surface
refuses it, the dashboard included (it posts what was typed and shows
the refusal), even when the field has a default. A cleared optional text
field stays empty; a cleared optional field of another type keeps its
default. A number may carry spaces around it.

`show` entries and field defaults are templates over earlier outputs,
rendered once per request, whole (the gate's context budget does not
apply), scrubbed of the run's secrets and token-shaped strings and then
cut at 2000 bytes. A literal default goes the same way, and so do the
`show` labels and the enum options a request shows. A default that does not fit its field is no value: it never
fails a decision the field is not required for. A default over untrusted text warns (V247),
its view is marked untrusted, and the gate's output taints the nodes that
read it. A gate that may be decided without a person (`auto_decide` or
`unattended: { decide }`) needs a default for every field required for an
option the engine may choose (V246).

A gate with fields outputs one JSON object instead of the bare decision
word: `decision` and every field. The next node reads a value as
`{{nodes.confirm.output.amount}}`, an `output_field` edge routes on it,
and `{{nodes.confirm.review_decision}}` and `review_status` edges still
read the decision word. Routing is unchanged. Values are checked when the
decision is posted (through `review_decide` with `fields`, `apb review
--field name=value`, the HTTP route and the dashboard) and again when the
drive consumes it; a hand-written channel line with bad values ends the
run `review_fields_refused`. A refusal names the field and the kind of
value it takes, never the value, the field's options, a posted key or the
decision word, and it is scrubbed of the run's secret values on every
surface. A number is a whole decimal number: `12abc` is refused,
never read as 12. A bool without a default has no value until one is
given: the dashboard shows it as "not chosen" and posts nothing for it,
as the CLI and MCP do, so a required one needs an explicit choice. A value that holds a secret value of the run, or is
shaped like a credential, is refused when it is posted, before the review
channel holds anything: the refusal names the field and says it holds a
value this run keeps secret, never the value. While the run's secret
values cannot be read, a text value is refused the same way. Values are
scrubbed of the run's secret values again before they are journaled or
output. A passkey assertion covers
the field values. A run of a playbook that uses `fields` or `show` or
`max_scope` carries a run guard, so an older apb refuses to continue it.

| Code | Severity | What it means |
|------|----------|---------------|
| V244 | error | a malformed `human_review.fields`: names, duplicates, the reserved `decision`, enum shape, `max_len` misuse, a required option the gate does not offer, a literal default that does not coerce |
| V245 | error | a malformed `human_review.show`: an empty or over-long label, an empty text, more than 10 entries |
| V246 | error | a field required for an option the engine may choose without a default (or with a blank literal one) on a gate with `auto_decide` or `unattended: { decide }` |
| V247 | warning | a field default renders untrusted text |

No V243 to V247 message repeats a literal default, an option or a field
name outside the field-name grammar: it names the gate, the field by its
name (or by its position, `field 2`, when the name is not in the
grammar or looks like a credential), the entry by its position, and what
is expected.

## Publishing (the publish node)

To push what a node committed, end the work with a `publish` node instead of
asking an agent to push:

```yaml
- id: publish
  type: publish
  from: implement           # the agent_task or script node that committed
  remote: origin            # pinned before the first acting node runs
  branch: "apb/{{run.id}}"  # optional; default: the branch `from` committed on
  timeout_seconds: 300      # optional, 1 to 3600
  prompt: "Check the subject lines"   # optional, shown to the person as is
```

When the run reaches it, apb makes a read-only plan (the URL, the branch, the
commits with whether this run made each one, what the remote holds now) and
waits for a person. They consent to exactly that plan with its nonce
(`apb publish show <run>` then `apb publish approve <run> --nonce <nonce>`,
MCP `review_decide` with `nonce`, or "Publish exactly this" on the run page
of a dashboard with keys; one without keys shows the approve command
instead) or decline (`apb publish skip`). A plan that changed is asked about again;
a push whose result is unknown fails the node with `publish_unknown` and is
never repeated until a person runs `apb intent resolve`. The outputs are
`published`, `skipped`, `nothing_to_publish`, `already_on_remote`,
`publish_refused: <code>`, `publish_not_sent` and `publish_unknown`; the last
three fail the node, so a `node_status` edge or `defaults.on_failure` handles
them like any failed node.

A publish node implies `effects: [network, external, irreversible]`, so the
run needs the start consent. It takes no `list`, `fork`, `cache`,
`success_check`, `route`, `completion_check`, `option_descriptions`,
`auto_decide_ok`, `auto_decide` or `inputs`/`outputs` (V118, V72). Agents
without `isolation: full` can still push by themselves with the operator's
credentials (V119 warns, and names scripts and sub-playbooks too);
`publish_only: true` at the playbook level makes that an error (V120) and
holds every sub-playbook's run to it. Details, the refusal codes and what is guaranteed:
docs/PUBLISH.md.

## Joining parallel branches

Several unconditional outgoing edges from one node are a fork: every target starts
as soon as the source finishes. A node with more than one INCOMING edge is where
those branches come back together, and how it waits depends on the edges into it:

- An incoming edge may carry `join: all` or `join: any`. `all` makes the node wait
  for every incoming branch to reach a terminal status before it runs; `any` lets
  the first arrival trigger it. This is the explicit form and behaves as it always
  has.
- A node with two or more incoming edges and NO `join:` on any of them is not
  first-arrival by default. When every incoming source lies outside the node's own
  cycle (an acyclic fan-in, the ordinary diamond of fork, two branches, merge) the
  node is an implicit `all` join: it waits for every branch, exactly as if
  `join: all` had been written, without anyone writing it.
- A node with no `join:` whose fan-in IS part of a cycle (`check -> tick ->
  check`, where `tick` has two inputs and one of them is the loop's own back edge)
  keeps first-arrival semantics. A wait-for-all barrier there would deadlock,
  because the back-edge source has not run yet in this pass. Loop bodies rely on
  that, and it is unchanged.

An implicit join only synchronizes: it waits, then runs. It never fails the node
because an incoming branch failed, the way an explicit `join` does. An
unconditional fan-in fed by a failure edge is very often meant as a shared error
sink, and the implicit form is deliberately permissive about that. Write an
explicit `join: all` (or `join: any`) when the node itself should fail on a failed
input.

A join, implicit or explicit `all`, does not deadlock on a branch that will never
run - a conditional fork where only one of two branches was selected, say. A
source no longer reachable from anything still active in the run counts as
satisfied instead of leaving the join waiting forever, and the run journals a
`join_input_dead` event naming the join and the sources written off, so the
decision is auditable afterwards. That is routine graph bookkeeping rather than an
anomaly - an either-or merge has one by construction - so no supervisor is woken
for it.

**A join inside a loop** weighs each round on its own. An input counts as
delivered only when its source finished after the join last started; a
source that delivered into the round before has yet to run in this one, so
the join waits for it while something still leads there, and writes it off
when nothing does (its gate kept it out this round). A node's routing is
read from its latest execution: an edge it took in an earlier round does
not keep that branch live, and a bounded edge its own traversal spent is
still the edge it took, never a fallback it did not take. So a finish node
fed both by a collector and by the fallback of a spent fix loop ends the
run when the collector routes into it.

A write-off holds only for the pass that made it. When an operator or a
supervisor asks for a node to run again (`resume --from-node`, or a
supervisor's retry, continue-from, patch, or move off a review gate), that
node and every node only downstream of it count as not yet run for routing
until each one starts again; the run journals that as a `nodes_revived` event
(`from_node`, `nodes`), and the run's history keeps their earlier results. An
automatic restart of interrupted work (a crash, a `--now` pause) revives
nothing: the nodes after it may already have run in this pass. A requested
re-run that a pause or a crash stopped before it began is still owed: the
next resume without `--from-node` re-runs it. A new explicit re-run (a
`--from-node`, or a supervisor directive) supersedes it instead: the latest
choice wins, the owed re-run is dropped, and the nodes only it revived read
their earlier results again. Siblings a fork's failure policy cancelled when the
re-run node failed are revived with it. A join fed by the re-run branch waits for that branch
again instead of starting together with the re-run node, and an old route of a
downstream node (into a finish node, say) is not taken before the join runs on
the new input. The run journals a `join_input_revived` event naming the join,
the sources it waits for again, and the re-run node (`from_node`).

If the re-run branch does not deliver (the node fails again, or routes
elsewhere), a join that never ran is weighed again and journals a fresh
`join_input_dead`, as in a first pass. A node that already ran in the earlier
pass (a join, a `join: any`, a merge inside a cycle) is not run again on its
old inputs: it runs again only when the re-run branch delivers into it.
"Only downstream" stops at the nodes that lead back into the re-run node:
inside a loop they keep their old routing, so a sibling that already
completed is not re-run before the loop comes back to it, and a first-arrival
merge inside the cycle still runs on an arrival from the earlier pass.

```yaml
nodes:
  - { id: start,   type: start }
  - { id: fetch_a, type: agent_task, prompt: "fetch A", profile: dev }
  - { id: fetch_b, type: agent_task, prompt: "fetch B", profile: dev }
  - { id: merge,   type: agent_task, prompt: "combine {{nodes.fetch_a.output}} and {{nodes.fetch_b.output}}", profile: dev }
  - { id: done,    type: finish, outcome: success }
edges:
  - { from: start,   to: fetch_a }
  - { from: start,   to: fetch_b }
  - { from: fetch_a, to: merge }     # no join: - implicit all-join, acyclic fan-in
  - { from: fetch_b, to: merge }
  - { from: merge,   to: done }
```

`merge` above waits for both `fetch_a` and `fetch_b` with no `join:` written
anywhere.

### Dead arrivals: what a join does with a failed branch

Every incoming branch of a join ends up in one of three states when the join is
weighed:

- **delivered**: its source finished and routed into the join, with the
  source's status (succeeded or failed);
- **pending**: its source can still run, so the join waits;
- **dead**: its source can never deliver into the join. Either the source is
  no longer reachable from anything still active, or it finished and routed
  somewhere else.

A dead branch is ignored, not counted as a failure. That is what keeps an
either-or merge from deadlocking, and it has a consequence that surprises
authors: a branch node that fails and takes its failure edge (`design -> rejected
on failure`) routed away from the join, so at the join it is a dead arrival.
The join runs as soon as the other branches arrive, as if the failed branch had
never existed. An explicit `join: all` fails only on a branch that DELIVERED a
failure (an unconditional edge carried the failed node into the join); a failure
that left through a failure edge is invisible to it. Two options make a failed
branch stop the fork instead: `require: all_succeeded` on the join, and
`fork.on_branch_failure` on the forking node.

### A join that requires every branch (require: all_succeeded)

`require: all_succeeded` on any incoming edge of a join makes the join refuse
to run unless every incoming branch delivered a success. A branch that delivered
a failure, or arrived dead, refuses it:

```yaml
edges:
  - { from: design,  to: assemble, condition: { type: node_status, node: design, equals: success } }
  - { from: design,  to: rejected, condition: { type: node_status, node: design, equals: failure } }
  - { from: content, to: assemble, require: all_succeeded }
  - { from: assemble, to: done,     condition: { type: node_status, node: assemble, equals: success } }
  - { from: assemble, to: fix_up,   condition: { type: node_status, node: assemble, equals: failure } }
```

A refused join does not execute. The run journals `join_refused` with the
inputs it refused on and records the join `failed`. The join then takes only a
failure route: a conditional edge that matches its failure, a `fallback` edge,
or a `defaults.on_failure` handler. It never takes an unconditional edge, so a
refusal cannot slip past to the next step. Without a failure route the run ends
failed with the refusal as its reason. The option works on an implicit join and
on an explicit `join: all`; a join with `require` never runs in a concurrent
batch, because only the sequential path records a refusal.

`require` refuses only once nothing can still arrive, so it does not cut a
running sibling short: in the example `content` still runs to the end before
`assemble` refuses. For that, use a fork policy.

### Failing a fork early (fork.on_branch_failure)

A forking node (two or more unconditional outgoing edges) may declare what a
failure inside one of its branches does to the others:

```yaml
nodes:
  - id: split
    type: agent_task
    prompt: "Plan the site"
    fork: { on_branch_failure: fail_fast, on_failure: rejected }
```

- `wait` (the default, and the behavior before this option): the other branches
  keep running and the failed node follows its own routing.
- `fail_fast`: the first branch node that fails (after its retries and
  fallbacks) interrupts every other running node of the fork's branches the way
  `supervisor_interrupt_attempt` does, cancels the branch nodes that have not
  started, and sends the run to `on_failure`. The failed node's own edges are
  not taken, and the fork's join never runs. `on_failure` runs exactly once,
  even when two branches fail at the same moment.
- `cancel_siblings`: the same cancellation, but the failed node follows its own
  routing (its failure edge, or an unconditional edge that moves past the
  failure). A failure sink that both branches feed (`design -> rejected` and
  `content -> rejected` on failure, which makes `rejected` an implicit join) no
  longer waits for the cancelled sibling: it runs as soon as the failed node
  routes into it.

A node belongs to the branch of a head when every path from the fork to it
passes through that head (the head dominates it); edges back into the fork are
ignored. So a rework loop from below the merge (`assemble -> review -> design`
on a rejection) keeps `design` in its own branch and `review` outside both,
and a node only one branch reaches, such as `content -> notify -> done` or a
failure sink only that branch feeds, is part of that branch and is cancelled
with it. The fork's joins are the nodes outside the branches that a branch
node reaches along its normal path. A shared failure sink that only failure
edges (`node_status: failure` on the source) and `fallback` edges lead into is
not a join: it is the natural `on_failure` target.

When forks nest, the innermost fork whose branches contain the failed node and
whose policy is not `wait` decides first. If the routing that leaves the
failure with (its `on_failure`, or the failed node's own targets under
`cancel_siblings`) has no target inside an enclosing fork's branches, the
failure was not handled inside that fork either and escalates: the enclosing
fork's branches are cancelled too, and an enclosing `fail_fast` routes to its
own `on_failure`. A failure handled inside (a failure edge into a fix-up node
of the same branch) leaves the enclosing fork's other branches running.

Every cancelled node is journaled `cancelled` with a `branch_cancelled` event
naming the fork and the node whose failure triggered it, and the decision itself
is a `branch_failed` event. A cancelled node routes nowhere, so a resumed run
does not run what lies behind it. A running host task of a cancelled branch is
closed as cancelled with a note naming the fork and the failed node. A resume
also finishes a policy a previous drive left half done: a cancellation that a
pause or a crash cut short is completed, and a branch failure whose driver died
before journaling `branch_failed` gets its policy applied, as long as nothing
ran after it. Resume such a run with the same apb or a newer one: an older apb
does not know `fork`, `require` or these events and would route the run as if
they were not there. The policies apply to autonomous runs; a supervised run
parks a failed branch node for its supervisor like any other failure, and the
supervisor decides what happens to the other branches.

Because branch nodes are scheduled continuously (see "Concurrency limit"
below), a branch's next step starts as soon as its previous step succeeds, even
while a long node in a sibling branch is still running, so a failure in that
later step interrupts the long node within seconds.

### Validating a join

`join` values are validated, not silently coerced. A value other than `all` or
`any` on an edge is validator error **V36**. Mixing `all` and `any` across the
incoming edges of one node is validator warning **V37**: the engine takes the
first `join` in file order and ignores the rest, which is easy to do by accident
when edges are edited independently. A template that reads across un-joined
branches is validator warning **V38** (see "Template variables").

`fork` on a node that does not fork is error **V77**. `fork.on_failure` is
error **V78** when it is missing under `fail_fast`, present under `wait` or
`cancel_siblings`, names an unknown node, the fork itself or the start node,
names a node inside the fork's own branches or one of its joins, and when a
`fail_fast` fork has a `join: any` join (the first success and the first
failure would both claim the fork; use `cancel_siblings` or `wait` there). A
node reached only through `on_failure` is not unreachable. `require` on an edge into a node that is not a join, or together
with `join: any`, is error **V79**; a `require` value other than `all_succeeded`
does not parse.

### Concurrency limit (max_parallel)

A fork's ready branches run concurrently in every run mode, supervised as well as
autonomous, bounded by `max_parallel`: at most that many branch nodes run at once,
and the rest are admitted as slots free up.

Scheduling is continuous: the moment a branch node succeeds, the engine records it,
routes it, and starts the successors that became ready (up to `max_parallel`)
while other branch nodes are still running. A fast branch therefore moves on while
a slow one is still working, and a join still waits for every branch it
synchronizes. A successor starts beside the running nodes only while at least one
other branch node is still at work; the node that finishes last hands its
successors to the ordinary one-at-a-time path, so the chain after a join runs
node by node with the control scan, the supervisor watch, context compaction and
commit attribution between nodes, as before. These successors also wait until the
running branch nodes have ended:

- nodes that cannot run alongside others: a `human_review`, `wait`,
  `condition`, `prompt` or `finish` node, a sub-playbook node, an explicit
  `join:` barrier, a join with `require`, an interactive node, a node with
  `protect`;
- a successor that leads back to a branch node still running (a loop through
  the fork, `fork -> {a, b} -> c -> fork`), so a new pass of a loop never starts
  beside the old one, and a fan-in inside its own cycle still runs once per pass;
- everything after the node that publishes the run's working tree (a
  `worktree` template over a node's output), so the next node starts in that
  tree.

Once a branch node ends failed, timed out, unknown or interrupted, no new node is
started alongside the running ones: the nodes already queued still run, and the
failure is handled when they end (a supervised run parks there, and the failure
policies apply there), except that a fork's `on_branch_failure` policy reacts at
once. A branch node gets its commits recorded only when it ran alone.

```yaml
defaults:
  profile: dev
  max_parallel: 2   # at most two branch nodes run at the same time
```

`defaults.max_parallel` wins. Failing that, the value persisted on the run's own
config applies, so a detached run resumed later keeps the cap it started with.
Failing that, the engine default of 4. A declared `0` reads as `1` rather than
admitting nothing, and the cap is re-resolved on every scheduling pass, so a
supervisor patch that changes it takes effect from the next batch. There is no CLI
flag and no MCP argument for the cap today: `defaults.max_parallel` in the
playbook is the knob an author has.

`max_parallel: 1` does not form one-member batches; it takes the sequential path
outright, the same path a single ready node has always taken. Lower the cap for
playbooks whose branches are resource-heavy (large builds, rate-limited external
calls) or where many branches at once would just be noise to review; leave it
alone for cheap, independent branches.

A list node (`list:`) never joins a batch: it runs alone on the sequential
path, and its items run on the list's own worker pool, at most
`min(batch.parallel, max_parallel)` at a time. `batch.parallel` above the
playbook's `max_parallel` (or the default 4 when the playbook sets none) is
a validator warning (V94): the cap still wins. As with a branch node, the
commits an item's step makes are recorded only when the pool runs one item
at a time.

One shape never joins a batch at all, whatever the cap says: a node with an
explicit `join:` edge (and a join with `require: all_succeeded`). Only an explicit barrier can be recorded failed with the
barrier's own reason when one of its inputs failed, and raise a wake for a
supervisor, and that verdict belongs to the sequential path. An implicit fan-in
(two or more incoming edges and no `join:` field, outside any cycle) only
synchronizes, so it batches like anything else. Two `agent_task` nodes that each
read the same pair of producers therefore run alongside each other, in one
scheduling pass, when slots are free.

In a supervised run the execution is concurrent but the supervision stays serial:
the running branch nodes end, then failures are presented one at a time, in batch
order. A `join: any` satisfied by an earlier group cancels the
branches still waiting for a slot, and those are journaled cancelled like any
other cancelled branch.

One consequence for `cache: auto` nodes: a node executed as a batch member
usually fails cache admission, because batch siblings share one workspace and
any sibling write changes the post-execution fingerprint. Caching pays off on the
sequential path and on re-runs, not within a wave. The rejection is journaled
with its own reason, `workspace shared with concurrent batch siblings`, so it can
be told apart from a node that really did dirty the tree. Every member's cache
key is taken against the tree as it stood before the wave started, so the key
does not change when `max_parallel` does.

## Unhandled failures (defaults.on_failure)

A playbook that draws a `node_status: failure` edge from every node into one
negative finish node buries its own structure: those edges are most of the
graph and none of them says anything except "this went wrong".
`defaults.on_failure` declares once what an unhandled failure does, so they can
go:

```yaml
defaults:
  on_failure: aborted
```

The value is one of three things:

- `route` (the default): a node that ends `failed` or `timed_out` with no edge
  to take that failure ends the run failed at that node, with the node's own
  output as the reason, also when other branches are still queued (they are
  journaled cancelled). Since apb 1.1 it stops exactly like `stop`; before, it
  was an engine error, and a parallel branch could outlive the failure.
- `stop`: the same, declared on purpose.
- a node id: the failure goes to that node, exactly as an edge into it would
  have. This is what keeps a negative `finish` node that composes a written
  failure answer working while every edge into it is deleted.

Anything that is not `route` or `stop` is read as a node id, so a misspelled
reserved word surfaces as validator V35 (`on_failure` names an unknown node)
instead of being silently ignored. The policy never applies to the target
itself: a failure of the handler has nowhere further to go and ends the run at
the handler rather than routing in a circle.

An explicit edge always wins over the policy, so the branches that actually
handle something (a review that routes into a fix, a check that routes into a
retry) stay exactly as they are. Only the edges that led nowhere but the end of
the run disappear.

### An unconditional edge does not carry a failure

Since apb 1.1 an unconditional edge (no `condition`, not a `fallback`) out of
a node whose latest execution ended `failed` or `timed_out` is not taken,
unless its target weighs the failure:

- the target is an explicit join (two or more incoming edges, one of which
  declares `join`), whose verdict weighs a delivered failure; or
- an edge out of the target has a condition that reads the failed node
  (`node_status`, `output_match`, `output_field` or `no_new_items` naming it),
  as in `build -> check`, then `check -> fix` on `node_status: build equals
  failure`.

The routing then falls through as always: the conditional edges in
declaration order, then the first available `fallback`, then the policy
above. So a `script` gate drawn before a step that writes stops the run when
it fails, instead of letting the writer run on its failed input. The run's
graph shows the held edge as not taken, and "why it did not run" reports
`failure_held` for its target.

Two shapes go on after a failure on purpose, and both validate:

```yaml
# go on whatever the status
- { from: check, to: write, condition: { type: node_status, node: check, equals: success } }
- { from: check, to: write, condition: { type: node_status, node: check, equals: failure } }
# or: go on, and on a failure go elsewhere
- { from: check, to: write }
- { from: check, to: report_failure, fallback: true }
```

`failure` covers `timed_out` too. Validator warning **V350** points at a
`script` node whose failure now stops the run where an older apb carried it
on: every outgoing edge is unconditional, one of them leads to a node that is
not a `finish` and does not weigh the failure, and `defaults.on_failure` is
`route`. Its message names the ways out: `defaults.on_failure: stop` to keep
the stop, a `fallback` edge, a `node_status: failure` edge or a handler to
route the failure, or the pair of `node_status` edges to go on whatever the
script prints. The same holds for every node kind whose failure an author
declares: a list node with `on_needs_look: fail` or a `stop_when` early stop,
a wait that times out, a child playbook that ends failed. An explicit join
takes a failure delivered into it and runs; when the join then fails itself,
its own unconditional edges hold that failure like any node's, so the run
stops at the join instead of running the step after it.

A run in which this apb held such an edge carries the run guard
`failure_held`, written right after the failed node's `node_finished`, so an
apb older than 1.1 refuses to continue the run (it would take the held edge)
and can still read and stop it.

A journal an older apb wrote keeps its decisions: a failure it carried along
an unconditional edge resumes as journaled, and a run that reaches a `finish
outcome: success` carrying such a failure still ends **failed**, with a run
error naming the node. A failure counts as handled when, after it, the run
takes a conditional or `fallback` edge out of the failed node, the
`on_failure` route, an edge into an explicit `join`, or any conditional edge
that reads the failed node. Only the node's latest result counts, so a retry or
a loop that later succeeds leaves nothing behind.

The web canvas marks a node whose failure the policy handles with `stop on
failure` or `on failure: <node>`, so the branch that is no longer drawn is
still visible.

The policy governs AUTONOMOUS runs. A supervised run (`apb run --supervise`, or
`playbook_run` with a supervisor) never reaches it: a failed node raises a wake
and waits for the supervisor to decide (retry, continue from another node, patch
or abort), which is why deleting the failure edges does not change a supervised
run either way.

One thing to know before choosing `stop`: a `finish` node with a `prompt` is
what composes a written closing answer for a failed run. Where that answer
matters, point the policy at that node rather than stopping.

## Repairing a failed run

When a run you drive ends failed, repairing it is your job. `run_wait`,
`run_status` and `run_report` of a failed run return a `repair` object:

- `node` and `status`: the node the run failed at and how (`failed`,
  `timed_out`); both null when the run failed its goal check or could not go
  on, with no failed node named;
- `output` and `output_clipped`: the last 4096 bytes of that node's output;
- `fed_by`: the steps whose output the node received last;
- `playbook_id`, `playbook_version` and `scope`: the definition the run
  executed (the version a patch migrated it to included);
- `params`: the run's params, sensitive values redacted;
- `patchable` and, when it is false, `why_not`: a project or a global
  playbook can be patched, where it lives (`scope`); a playbook that ships
  with apb (id `apb-...`) is reported as an apb defect instead, in either
  scope, and a run that read external data (`external_data: true`) does not
  steer a playbook change, whatever its scope.

`next_actions` leads with the repair, after any send nobody knows went out:

1. `patch_playbook` (project and global runs that did not read external
   data): read the definition with `playbook_get` (`detail: full`, its
   scripts included) and the action's `scope`, change what failed, and write
   a new version with `playbook_update` and the same `scope`; `scripts`
   corrects a script when the cause is in one. A global playbook is patched
   in the global store, never through a project playbook of the same id. On
   the CLI the action reads `apb update --scope=<scope> <id> <file>`; the
   dashboard also links the editor for a project playbook.
2. `rerun_from_run`: start the playbook again as a new run linked to this one,
   `playbook_run` with `continued_from` (`apb run <id> --scope <scope>
   --continued-from <run>`). Give the redacted params again; a param left out
   takes its remembered value or default.
3. `resume_run` with `from_node`: re-run the failed node in the run's own
   definition (`run_resume` with `from_node`, `apb resume <run> --from-node
   <node>`), or a step of `repair.fed_by` whose output it checked, when the
   definition need not change.

When the cause is in apb itself, report it as docs/FEEDBACK-LOOP.md says. Ask
the person only for decisions that are theirs: trust of a changed script,
consent, a budget. A host task the run hands you after an earlier failure the
playbook routed names that failure in `failed_before` and `failure_note`; do
the task as asked and do not report a failed node as passed.

## Attempt failures: kinds, retries and interruptions

A failed attempt is classified before the engine decides what to do with it, and
the label is journaled on the attempt as `failure_kind`:

- `budget` - a money or quota problem (a spend limit, an exhausted plan). This is
  a property of the account, so neither a retry nor a different model on the same
  agent can fix it.
- `auth` - a credential problem. The same executor will fail identically until a
  human re-authenticates.
- `quota` - a provider quota or rate limit: HTTP 429, `too many requests`,
  `rate limit`, a free tier's `FreeUsageLimitError`, a `credit usage limit`.
  The executor works again once the provider's window passes, which no short
  backoff waits out (see "Quota pause" below).
- `transient` - infrastructure noise: a dropped connection, a 5xx, an
  overloaded server. The same executor, run again, has a real chance of
  succeeding.
- `agent` - everything else, the agent's own mistakes included. This is the
  historical behavior: consume a node retry, then walk the fallback chain.

The classifier is a curated table over the failure text, checked budget, auth,
quota, transient, because a spend limit and an expired token are both routinely
delivered as a 429. Only `FreeUsageLimitError` and `credit usage limit` are
checked first, ahead of the budget words they resemble.
A plain "agent timed out" is deliberately NOT transient: that wording is the
engine's own deadline kill, and reading it as infrastructure would hand every
timed-out node extra same-executor attempts it never had. That holds for a
`require_verdict` node too, where a dropped transport does count as transient
(unless the text says something more specific) but a deadline kill does not:
re-running a whole job from scratch because it ran out of time spends the full
cost again on the same outcome. Instead, when the killed attempt's session can be
resumed (see "Retries continue the session" below), a `require_verdict` node gets
exactly ONE continuation of that session per chain step, with a short "continue
where you stopped" prompt, journaled as a `supervisor_action` with action
`timeout_continuation`; it spends neither the node's retries nor the
infrastructure budget. Without a resumable session the step is abandoned like
any other timeout (next fallback step, or the node ends `timed_out`). A node
without `require_verdict` keeps the plain rule: a deadline kill moves on to the
fallback chain.

A deadline kill is graceful: the agent's process group gets SIGTERM, then up
to `APB_TIMEOUT_GRACE_MS` milliseconds (default 5000) to exit, then SIGKILL,
the same stop path a `--now` pause uses. What the agent printed on its way
out is drained within the usual drain budget, and when it holds a complete
final record (claude prints one, with its usage, when it is stopped) the
attempt keeps that token usage and cost. The attempt stays `timed_out`
whatever the record says; a partial record is ignored, and an agent that
prints nothing leaves its usage unknown, never zero.

A `transient` failure is retried on the SAME executor out of a separate
infrastructure budget that never touches `max_retries`: the node's own retry count
does not move and no retry is journaled against it, while each infrastructure
attempt is journaled in its own right and announced by a `supervisor_action` event
with action `infra_retry`. The budget IS the backoff schedule, by default two
waits of 5s and 30s, and it applies per fallback-chain step: every step of a
node's chain gets its own fresh allowance, so a node with three chain steps can
spend up to six infrastructure attempts before its own retries begin. Set
`APB_INFRA_BACKOFF_MS` to a comma-separated list of milliseconds to change the
waits and the budget together (`APB_INFRA_BACKOFF_MS=20,20` in tests); a
malformed or empty value falls back to the default rather than disabling
infrastructure retries.

An `auth` or `budget` failure fails the attempt at once and additionally
suppresses every remaining fallback step bound to the SAME agent: another agent
may still succeed where an exhausted quota cannot, but the same account certainly
will not. That suppression lives for one node execution and is not persisted. A
resume, a supervisor retry, or the next node walks the chain from the top again
and hits the same expired credential unless a human fixed it in between, which is
the point: between two drives, someone may have.

### Stopping a retry loop that repeats itself (stall_after)

A retry that meets the same rejection every time is a loop the agent cannot
win: with `stall_after` on an `agent_task` (or on `defaults`), apb stops
retrying once the same rejection repeats that many times in a row.

```yaml
- id: fix
  type: agent_task
  prompt: "fix the failing test"
  max_retries: 5
  stall_after: 3
```

What "the same rejection" means: every rejection records a fingerprint, the
normalized text of `rejected_for`. The normalization replaces the run
directory and id, timestamps, UUIDs, long hex ids and plain digit runs, and
collapses whitespace, so a rejection whose text embeds a clock or a counter
still counts as the same one. The fingerprints are journaled on
`attempt_finished.rejection_fingerprint` whether or not `stall_after` is set,
so later tooling can group rejections too.

The streak spans the node's effect scope (since its last success, the same
window the retry briefing reads), so a deferred retry, a resume or a
supervisor retry that meets the same rejection stalls again at once. A
transient attempt, or one that was interrupted, never finished its work: it
neither joins nor breaks the streak. A fatal rejection (a protected path, a
write outside a scope) never stalls; it ends the node on its own.

The stalled node ends `failed` with an output that starts with `stalled:` and
names the rejection; no retry, no fallback step and no deferral runs after
it. The journal keeps the node `failed`, so an older apb reads it as an
ordinary failure and resumes it as one.

Route on the stall with a `node_status` edge whose `equals` is `stalled`,
listed before the `failure` edge (first match wins):

```yaml
edges:
  - { from: fix, to: ask_person, condition: { type: node_status, node: fix, equals: stalled } }
  - { from: fix, to: reconsider, condition: { type: node_status, node: fix, equals: failure } }
  - { from: fix, to: next_round, condition: { type: node_status, node: fix, equals: success } }
```

A `stalled` subscription can also notify a person; see docs/NOTIFY.md (it is
opt-in, like `host_task` and `supervisor`).

| Code | Severity | Meaning |
| --- | --- | --- |
| V174 | error | `stall_after` outside 2 to 10 (on a node or `defaults`), or on a node that is not an `agent_task`, or on a list node |
| V175 | warning | a `node_status` edge with `equals: stalled` whose node has no effective `stall_after` (it never matches), or that comes after an edge from the same source with `node_status` `equals: failure` on the same node (the failure edge is always taken first) |

### Retry delay

An ordinary retry (one that spends `max_retries`) starts at once by default.
`retry_delay` on an `agent_task`, or on `defaults` for every `agent_task`
that is not a list node, spaces those retries out, for a failure that time
fixes (a deploy that is not live yet, a service that is restarting):

```yaml
defaults:
  retry_delay: { initial: 30s }   # every agent_task without its own block
nodes:
  - id: deploy_check
    type: agent_task
    prompt: "check that the new version answers on /health"
    profile: dev
    max_retries: 4
    retry_delay: { initial: 1m, factor: 2, max: 15m }   # wins over defaults
```

Retry `n` (counted from 1 within one step of the fallback chain) waits
`min(initial * factor^(n-1), max)`: here 1m, 2m, 4m, 8m. When the failure
carries a `Retry-After`, the wait is the larger of the two, still capped by
`max`. There is no jitter. `initial` and `max` are durations (`30s`, `5m`,
`1h30m`, or plain seconds); `factor` defaults to 2; an absent `max` means
the ceiling of 7 days.

The wait counts active run time from the moment the retry is deferred: a
pause of the run (by a person, a budget or a quota) freezes it, and the
remaining wait continues after the resume. While the node waits, other
ready branches run as usual, and a join downstream of the node waits for it
as for a running node. The delayed attempt runs on the same step of the
fallback chain and on the same binding the failed attempt used, even when
the node's profile was rebound in between, and it still counts against
`max_retries`.

A waiting node reads `retry_waiting` with its due time on every surface
(`apb runs <id>`, MCP `run_status` `retry_waiting`, the run page's node
badge), or "frozen while paused" with what is left. When nothing else is
left to run and the retry is more than a minute away, the driver releases
the run: it frees the working tree and exits, and a waker resumes the run
when the retry is due; surfaces say "waiting to retry `<node>` at T" for it.
To start a waiting retry at once: `apb resume <run> --retry-now [--node
<id>]`, MCP `run_resume { retry_now: true, node }`, or the dashboard's
"Retry now" button (a supervisor uses `supervisor_node_retry`). A live
driver starts it right away; a released or paused run is resumed with the
retry due, and a resume that is refused leaves the retry waiting as it was.
The journal records a person's retry-now (`by: operator`) only from the CLI
at a terminal and from a dashboard with keys; a run step, the CLI without a
terminal and a dashboard without keys are recorded as `host`.

What it does not delay:

| Retry | With `retry_delay` |
|-------|--------------------|
| infrastructure backoff of a `transient` failure | unchanged, its own schedule |
| quota pause | unchanged, a pause of the whole run |
| the next step of the fallback chain, the host fallback | starts at once |
| the continuation of a `require_verdict` node after its deadline | starts at once |
| a supervisor's `node_retry` or `continue_from` | starts at once and ends the wait |
| a new visit through a loop edge | not a retry |
| list item retries | never delayed |
| the finish composer | never delayed |
| `script` nodes | they do not retry |

Retry advice is asked before the wait: an advice that switches the executor
or fails the node is applied at once. An older apb that does not know the
field runs the playbook with immediate retries, as before.

The validator checks the block on a node and on `defaults`:

| Code | Severity | What it means |
|------|----------|---------------|
| V126 | error | `initial` is not a duration, or is below 1s or above 7d |
| V127 | error | `factor` is not between 1 and 10 |
| V128 | error | `max` is not a duration, is below `initial` or above 7d |
| V129 | error | a list node carries `retry_delay` |
| V130 | warning | the delay is never used: the node's effective `max_retries` is 0, or no node `defaults.retry_delay` applies to (an `agent_task` without its own `retry_delay`, not a list node) has `max_retries` above 0 |

### Quota pause

A `quota` failure never fails the node while pauses remain. A profile fallback
comes first: another chain step runs at once. On the last step, when the
failure text carries a `Retry-After` (seconds or an HTTP date) longer than the
next infrastructure backoff step, the run pauses right away; otherwise the
ordinary infrastructure retries run first and the run pauses once they are
spent. The attempt that ends in the pause is journaled `interrupted` with
`failure_kind: quota` and spends no retry; the node gets no `node_finished`.
The run journals `run_paused` with `reason: "quota (<agent>/<model>)"`, `by:
engine` and an `until` taken from `Retry-After`, or from the schedule 15 min,
30 min, then 1 h for every later pause (`APB_QUOTA_BACKOFF_MS`, a
comma-separated list of milliseconds whose last step repeats, changes it for
tests). The driver exits and leaves the waker behind, like any pause with an
`until`.

When `until` passes, the waker first sends a probe: one minimal call of the
same agent and model with a fixed tiny prompt, no tools and no autonomy grant.
Its outcome is journaled as a `supervisor_action` with action `quota_probe`
(detail `passed: ...`, `quota: ...` or `error: ...`). A probe that hits the
quota again re-pauses the run at the next schedule step without touching the
node; any other outcome resumes the run, which runs the node again. `apb
resume --all` probes a due quota pause the same way; an operator's `apb
resume` resumes at once, without a probe. After 6 consecutive quota pauses of
the same node (attempts and probes alike) without a successful attempt, the
next quota failure fails the node with a `quota exhausted` output. A host task
is no provider call: in a host-mode run the rate-limit wording keeps the
`transient` handling and no probe is sent. Script nodes are never classified,
so they never pause on quota.

### Retries continue the session

A retry does not start over. When an attempt fails and the next attempt runs on
the same agent AND model (a node retry, an infrastructure retry, a deadline
continuation, or a fallback chain that comes back to that binding), it resumes
the failed attempt's own agent session and sends only what happened: the
failure text (clipped to 2 KiB), the interruption note for a verdict-less exit,
or the deadline note, plus any supervisor notes and, when the node has a status
file contract, a one-line reminder to write the verdict. The node prompt, the
SOUL and the skills are not re-sent: the session holds them. A fallback to a
different agent or model always starts fresh with the full prompt.

How the session is found, per agent:

- `claude`: apb assigns the id at launch (`--session-id`), so even an attempt
  killed at its deadline can be resumed (`--resume <id>`).
- `opencode`: apb titles the session at launch (`--title`) and finds it by that
  title with `opencode session list --format json`. An attempt killed before its
  first reply persisted no session; then there is nothing to resume.
- `codex`: the `session id:` line of its stderr header, `zcode`: the `sessionId`
  of its `--json` reply, and any agent that prints an id in its output: only an
  attempt that exited on its own can be resumed.
- Every other agent, and an agent without a resume form, starts fresh.

A continued session keeps the working directory it started in (agents key their
sessions by it), so an isolated node's continuation runs in the directory of the
attempt it continues instead of a fresh one. If the agent answers that the
session does not exist, the engine drops it and starts fresh once, without
spending a retry.

### The retry briefing

Every attempt that repeats a step gets a briefing on what the earlier attempts
did, as apb recorded it: a section `What earlier attempts of this step did
(apb's record)` appended to its prompt, after the continuation note of a
continued session, after the node prompt of a fresh one, and in the prompt of
a host task. It covers every attempt since the node last succeeded: retries,
infrastructure retries, fallback steps, deadline continuations, resumes after
a pause or a crash, a supervisor retry and a failure route back into the
node. A first attempt, an answer round, a session handoff and a loop visit
after a success get none. It lists:

- each earlier attempt with its agent, model and how it ended;
- the sends of `send-once` functions, grouped as confirmed (do not send
  again; a repeat with the same `--intent` returns the earlier result),
  unknown (what apb will do on a repeat; never send it under another name,
  report it as a finding) and not sent (may be sent again);
- writes to connector functions without a send-once declaration, by the same
  three outcomes;
- the attempts with no connector writes recorded.

At most 30 such lines are listed and the rest is counted. It ends by naming
what apb does not record, so a missing line is never read as "it did not
happen": anything done outside `apb connector call` (shell commands, other
API calls, messages sent another way, git pushes) and the file changes and
commits in the working tree, which the agent checks with `git status` and
`git log`. The briefing sits outside the node's cache key, and the default
retry policy is unchanged.

After apb rejected a report the agent called a success (a `success_check`,
a scoped check, an evidence check under `on_invalid: fail`, a protected
path or a fully restored git guard, or the completion check's enforce
rejection), the briefing quotes apb's own rejection reason instead of the
agent's summary, and ends with a fixed repair-scope paragraph: change only
what the rejection names, keep the parts of the earlier work it does not
name, and write the full outputs again. The reason is scrubbed of the
secret values of the run and its tree (declared secret params) and of the
workspace's connectors, of token-shaped values and of workspace paths, and
cut at 500 characters, and only a non-fatal rejection carries
it: a transient failure, a timeout or an interruption after a rejection
gets no paragraph, because its work was not finished. List item check
rejections are covered too, when they are newer than the last attempt
that ended. The rejection's journal line also carries its `rejection_fingerprint`, the normalized text's hash: the one field the `stall_after` streak reads, and a stable key for any later grouping of repeated rejections.

### Continuing another node's session (continue_session)

Consecutive nodes on the same profile often need the same understanding of the
repository: an `assess` node reads the code, an `implement` node acts on it. A
fresh agent for the second node rebuilds all of that. `continue_session` lets
it continue the first node's agent session instead:

```yaml
- { id: assess, type: agent_task, profile: dev, prompt: "assess the change" }
- { id: implement, type: agent_task, profile: dev, prompt: "implement it", continue_session: assess }
```

The node's first attempt resumes the session in which the named node's latest
successful attempt finished, and sends this node's whole prompt (task, skills
line, connector block, contracts) as the next message; the SOUL is not sent
again, the session carries it. The handoff is warm only when all of these hold:

- the source attempt recorded a session id (see "Retries continue the session"
  for how each agent's id is found);
- the source ran on the same agent and model as this node's primary executor;
- the agent can resume a session: `claude`, `codex`, `opencode`, `zcode` and
  `dsh`;
- both nodes run in the same directory: neither is isolated and their
  `workdir`s resolve to the same place (agents key sessions by directory).

Otherwise the node starts a fresh agent, exactly as without the field. Either
way the run journals `session_handoff` with `warm: true|false` and, when cold,
the reason. A handed-off session the agent no longer has is dropped and the node
starts fresh once, without spending a retry. Retries after a warm start continue
the session as any retry does, and a fallback to another executor starts fresh.

Validation: **V44** (error) when `continue_session` names an unknown node, the
node itself, or a node that is not an `agent_task`. **V45** (warning) when the
handoff can already be seen to start cold: nothing orders the source before the
node, the two bind different profiles, either is isolated, their `workdir`s
differ, or another node continues the same session and may run at the same
time. `apb validate` and `apb doctor` also warn `session_handoff_cold` when the
bound agent cannot resume a session at all.

The continuing node's prompt should say what to do next, not repeat the
context: the session already holds the source's work. Reading
`{{nodes.<source>.output}}` still works, but sends that output a second time.

#### Forking the session (mode: fork)

The object form forks the source's session instead of continuing it:

```yaml
- { id: try_a, type: agent_task, profile: dev, prompt: "try the first way", continue_session: { from: assess, mode: fork } }
- { id: try_b, type: agent_task, profile: dev, prompt: "try the second way", continue_session: { from: assess, mode: fork } }
```

A fork starts from a copy of the source's conversation and never writes
into the source session, so several forks of one source may run at the same
time (V45 does not warn about two forks; it still warns when a fork may run
beside a node that continues the same session, which writes into what the
fork copies). `mode: continue` is the bare id written out and reads the same.
The handoff rules above apply as they are, and the run journals
`session_handoff` with `mode: fork`, warm or cold.

Only `claude` (`--fork-session`) and `opencode` (`--fork`) can fork. A fork on
another agent starts a fresh agent with the reason "cannot fork a session",
never a plain continuation. A fork also needs the same resolved profile as
its source, the one the source's attempt ran under (a rebind of the
source after it ran does not count), compared whole (agent, model, role prompt, skills, fallbacks and
tiers; the routing fields excepted): a node under another profile starts
cold and says which profile each ran under. The cheap checks come first;
only a node that would fork reads the installed CLI's help, once per
process (again only when the binary changed): a help that does not list the
fork flag starts the node fresh with that reason, and a help that does not
read starts it fresh too and is read again after 60 seconds at the
earliest, so a passing failure does not stick for the process.
`apb doctor --agents` warns about the same help.

A fork that reports the source's own session id did not fork: the node
never continues that session and journals `session_handoff`, cold, with
the reason that the fork reported the source session. The attempt keeps
its verdict (a success stands, and a later node that continues this one
starts cold); only when the node retries does the next attempt start a
fresh agent instead of resuming the source. A retry inside the
node's attempt loop continues the session the fork reported, also when the
attempt that forked failed but printed its new session id. When the fork
reported none, the retry forks the source again.
Nothing about a fork is kept across entries of the node: a deferred retry
(`retry_delay`), a pause and its resume, a driver that died and the resume
that follows, and any `apb resume` fork the source again, and the attempt is
told what the earlier attempts did through the retry briefing.

### Attempt transcripts

Every agent attempt keeps its raw output in
`<run dir>/attempts/<node>-<attempt>/`, named on the attempt's
`attempt_started` event (`transcript`): `stdout.log` and `stderr.log` hold what
the agent printed, written as it arrives, so an attempt killed at its deadline
still leaves what it said and ran. For `claude`, whose text output does not show
its tool calls, the CLI's own session transcript (every tool call and result) is
copied there as `session.jsonl`. Other agents keep their sessions in their own
stores. `agent-stream/` still holds the streamed events of the `acp` transport.

### Bounded agent output

apb never keeps an unbounded amount of what an agent prints. In memory each
stream keeps its beginning (the head, where session ids are) and its end (the
tail, where every supported CLI prints its final record: claude's `result`,
codex's `turn.completed`, opencode's last `step_finish`, or the error
record that ends a failed codex or opencode run); the middle of a
longer stream is dropped. On disk `stdout.log`, `stderr.log`, the `acp`
transport's stream log and the `session.jsonl` copy each stop at a size cap:
the file then ends with one line saying how many bytes were written and that
the rest was not kept, while apb keeps reading the agent, so a cap never
blocks or kills it. On the `acp` transport a single line as long as the tail
or longer is never kept whole either.

The limits are in the `output_limits` section of the global `config.yaml`:

```yaml
output_limits:
  head_bytes: 2097152          # in memory, per stream (2 MiB)
  tail_bytes: 6291456          # in memory, per stream (6 MiB); also bounds an acp line and the acp queue
  log_file_bytes: 67108864     # stdout.log and stderr.log, each (64 MiB)
  stream_log_bytes: 67108864   # the acp stream log (64 MiB)
  session_copy_bytes: 67108864 # the session.jsonl copy (64 MiB)
  stream_line_queue: 1024      # acp lines buffered between the reader and the engine (at most tail_bytes in all)
```

Every key is optional and must be positive. A project `.apb/config.yaml` may
carry the same section to lower a limit for its own runs; a larger project
value is ignored. A run resolves its limits once, when it starts.

An attempt that lost part of its output says so on its `attempt_finished`:
`output_truncated` lists each cut stream (`stdout`, `stderr`, `stream_log`,
`session_copy`) with the bytes kept and the bytes dropped at least, and is
absent when nothing was cut; a stream counts as cut only when neither the
memory copy nor its file holds all of it. When the agent's final record
itself was cut (it fell into the dropped middle, its line was longer than the
tail, or the stream ended inside it) the attempt is never a success: it fails
with "the agent's final result could not be read whole: output exceeded the
limit", classified `agent` (not a quota or a transport failure), and
`transcript_incomplete` is set. A status file verdict still decides the
attempt, as it does for any other abnormal end, since the status file is not
part of the cut output. Token usage then counts only the records that were
kept. `run_status`, `run_report`, `apb runs <id>` and the dashboard journal
show both fields.

A transcript holds whatever the agent printed or read, secrets included, so it
must never reach git. APB keeps `<project>/.apb/.gitignore` listing its
machine-local paths (`workspace.local`, `runs/`, `cache/`, `trash/`,
`backup-*/`, `workdir.lock`, `locks/`, `decisions.jsonl`, `memory/`,
`problems/`, `corrections/`, `scenario-runs/`, `launch-challenges/`, `handoff/`): `apb init` writes it and every run makes sure of
it before its first node starts, adding only the lines that are missing and
leaving your own lines as they are. Do not remove `runs/` from it.

### Interrupted attempts and reaping

An attempt recorded `interrupted` ended without a verdict rather than with one: it
is neither a success nor a decided failure, and the node is re-executed. Three
things produce it. One is a `require_verdict` node whose process ended without a
valid status file (see "require_verdict" above). A supervisor interrupt of such a
node is the same shape and gets the same label when no status file was written
(see "Supervisor interrupts" below). The third is reaping: when a run
is driven again after its previous driver died mid-attempt, drive entry closes out
any attempt the journal still shows open whose recorded process id is provably
gone, journaling it `interrupted` so the fact lives in the log rather than only in
a status reader's head. The node then re-enters scheduling the way an interrupted
node always has.

Reaping is deliberately narrow. An attempt with no recorded process id is never
reaped: unknown is not dead. A live process id is never reaped either, and neither
is anything the liveness probe could not answer, because a live id may mean
another driver still owns the run and ownership is settled by the working-directory
lock rather than by a guess. Reaping happens only at drive entry: nothing is reaped
while a run sits abandoned, which is why `apb doctor --run` and `run_status` keep
reporting such a run's attempt as lost until someone drives it again. In the
journal a reaped node can legitimately show two attempts numbered 1, the first
`interrupted`: the attempt counter is per execution, and the reap makes the stale
attempt explicit instead of letting the fresh one quietly overwrite it.

An attempt cut off with work in flight keeps whatever it had said so far in
`attempt_finished.partial_output`, so the recovery attempt and a human reading the
run both see how far it got.

### Supervisor interrupts

A supervising agent can interrupt an attempt with `supervisor_interrupt_attempt`
(see `docs/MCP.md`). Passing `node` interrupts only that node's running attempt,
which is what a wedged branch of a concurrent fan-out needs: its healthy siblings
keep running, and they neither acknowledge nor consume an interrupt addressed to
another node. With `node` omitted the interrupt is a broadcast and terminates every
attempt currently running in the run. Either way the interrupted branches recover
through their ordinary retry and fallback paths; unlike `supervisor_run_abort`, an
interrupt does not stop the run.

An interrupt only reaches an attempt that was already running when it was posted.
It is not queued for a later attempt of the same node, and a node sitting between
attempts in an infrastructure backoff does not observe one. Interrupt a running
attempt; when the run itself should stop, use `supervisor_run_abort`.

Where that abort is observed depends on how the node is running. A node on the
sequential path observes it within a poll tick even in the middle of a backoff, so
it does not have to wait the backoff out. A member of a concurrent batch observes
it at the batch's next admission boundary: the groups still queued behind the
running one are never started and are journaled cancelled, and the run ends
aborted at the boundary after the batch. A member already in flight, including one
waiting out its own backoff, runs to its own end first.

The label an interrupted attempt carries is decided by the node, not by the
interrupt. On an ordinary node the attempt is journaled `failed`, or `timed_out`
when its own deadline had already expired, and that holds whether or not the agent
had written a status file: a verdict does not survive the interrupt, it rides an
anomaly wake instead, so a supervisor can see the work existed and accept it
explicitly. On a `require_verdict` node the attempt is journaled `failed` or
`timed_out` when there was a status file to overrule, and `interrupted` when none
was written, because that node's contract is a recorded verdict and none was
recorded. Either label consumes the same retry, and neither carries a
`failure_kind`: an interrupt is a control decision, not an infrastructure failure.

## Interactive nodes

An `agent_task` node may be marked `interactive: true`, letting the agent ask
the user a question mid-attempt instead of only reporting a finished result.
Four fields carry this:

- `interactive` (bool, default false): only meaningful on `agent_task`.
- `answer_by` (`human` | `supervisor`, default `human`): who may answer.
  `human` requires a supervising agent to relay the question to the user
  verbatim and relay the answer back verbatim; a supervisor cannot answer
  such a node on its own judgment (see `docs/MCP.md`'s supervisor relay
  contract for the exact refusal and wording). `supervisor` lets the
  supervisor answer directly from its own judgment.
- `question_timeout_seconds` (optional): how long the node waits for an
  answer before falling back to `default_answer`. Omitted, the node waits
  forever, like `human_review`.
- `default_answer` (optional): the answer used when the timeout elapses
  (`answered_by: "timeout"`). In an unattended run it is used at once
  (`answered_by: "unattended"`), and a question without it fails the run
  with `hitl_required`. Requires `question_timeout_seconds` (validator
  V32); the reverse - `interactive` companion fields set without
  `interactive: true` - is validator V31.

```yaml
schema: 2
id: deploy-with-confirmation
name: Deploy with Confirmation
version: 1.0.0

defaults:
  profile: architect

nodes:
  - { id: start, type: start }
  - id: confirm
    type: agent_task
    title: Confirm before deploy
    prompt: |
      Check the target environment, then ask the user to confirm before
      deploying.
    interactive: true
    answer_by: supervisor
    question_timeout_seconds: 900
    default_answer: "abort"
    expected_duration: 5m
  - id: deploy
    type: agent_task
    title: Deploy
    prompt: "Deploy using the confirmed target: {{nodes.confirm.output}}"
    expected_duration: 10m
  - { id: done, type: finish, outcome: success }

edges:
  - { from: start, to: confirm }
  - { from: confirm, to: deploy }
  - { from: deploy, to: done }
```

How the answer reaches the node depends on the transport the invocation
resolves to, best available first: **live** (today: claude only) injects a
one-tool MCP sidecar (`ask_user`) into the agent, so the tool call itself
blocks until an answer arrives; **resume** re-invokes the agent with the
answer once a session id is available; **reprompt** - the floor every agent
falls back to - re-invokes the agent from scratch carrying the full Q&A
transcript in the prompt. Whichever transport is live, a running agent can
also just print the marker `<<<apb:question>>>` followed by a line of JSON
(`{"question": "...", "options": [...]}`); this is how resume and reprompt
recognize a question, and it also works as a manual fallback for a live agent
that prints it instead of calling the tool. Answers land through
`run_answer` (MCP), `apb answer <run> [--node <id>] <text>` (CLI), or the web
UI's question panel; a pending question shows up in `apb runs`, `apb doctor
--run`, and `run_status.pending_question`.

## Bounded loops

A cycle in the graph is legal only when it carries one of two guards
(validator V11); a cycle with neither is refused:

- `max_loops` on a `condition` node caps how many times control passes
  through that node in one run, regardless of how many edges make up the
  loop. Once the cap is exceeded, the run takes that node's `fallback: true`
  edge if one is wired, or fails outright if none is. Use this when one
  `condition` node is naturally the loop's checkpoint.
- `max_traversals` on an edge (an integer >= 1; `max_traversals: 0` is
  refused separately, validator V30) caps that one specific edge. Once its
  count is reached, edge selection treats it as non-matching, so the run
  takes whatever alternative edge is wired instead (or hits the ordinary
  no-matching-edge behavior if none is). Use this when the loop has no
  `condition` node, or when only one edge in the cycle - not the whole loop -
  needs the cap.

A `condition`-node loop:

```yaml
nodes:
  - { id: lint,  type: script, script: "scripts/lint.sh", runner: sh }
  - { id: check, type: condition, max_loops: 3 }
  - { id: fix,   type: agent_task, prompt: "fix: {{nodes.lint.output}}", profile: architect }
  - { id: done,  type: finish, outcome: success }
edges:
  - { from: lint,  to: check }
  - { from: check, to: done, condition: { type: node_status, node: lint, equals: success } }
  - { from: check, to: fix,  condition: { type: node_status, node: lint, equals: failure } }
  - { from: fix,   to: lint }
```

The canonical `max_traversals` fix-loop (no `condition` node in the cycle):

```yaml
edges:
  - { from: review, to: fix,    condition: { type: node_status, node: review, equals: failure }, max_traversals: 3 }
  - { from: fix,    to: review }
  - { from: review, to: qa,     condition: { type: node_status, node: review, equals: success } }
```

After three review failures the bounded `review -> fix` edge stops matching
and the run takes whatever else is wired from `review` (here, `review -> qa`
if `review` last succeeded). If nothing matches at all, the run fails rather
than looping forever: after a failure with the explicit "node has no
outgoing edge and is not finish" error, and after a node that succeeded (a
`human_review` that was decided) with a run error that names the node, its
decision or status and the spent bounded edges, for example "no edge can be
taken from `review`: decision `rejected`; exhausted: e:review>fix#1". Wire an edge for the fully-exhausted case (an escalation to
`human_review`, or a plain failure edge) if that outcome must be handled
gracefully. On a `human_review`, put the cap on the edge that leads back into
the review rather than on the review's own edge for a decision: then the
review always has an edge for every decision (V136 warns otherwise).

A loop edge may also point straight back at its own source, for a node that
repeats itself without a separate fix step. It needs `max_traversals` like any
other loop edge, and a `fallback` edge for the way out:

```yaml
edges:
  - { from: start,  to: review }
  - { from: review, to: review, condition: { type: node_status, node: review, equals: success }, max_traversals: 2 }
  - { from: review, to: done,   fallback: true }
```

`review` runs three times: the first pass plus two traversals of the
self-edge, each journaled as a counted `edge_traversed review -> review`.
After that the capped self-edge stops matching and the run takes the
`fallback` edge to `done`. A self-edge whose condition stops matching earlier
ends the loop there. This behaves the same as routing the loop through a
`condition` node (`review -> again -> review` with `max_loops: 2` on `again`),
including on resume and inside parallel branches.

A list node inside a loop runs a new visit each time the loop reaches it.
With `rerun: all` (the default) every item runs again. With `rerun:
not_passed` the items that passed in the previous visit are carried over
as passed (as long as their content is unchanged) and only the others run,
each told in its item section what it reported and what the check said the
visit before. A reviewer panel is the typical shape: the list node fails
under `on_needs_look: fail`, a bounded edge routes to a fix, the fix routes
back to the list, and only the reviewers still open review again
(examples/playbooks/review-panel-list.yaml). `rerun: not_passed` on a node
that sits in no cycle has no effect, and the validator warns (V93).

### Loops that stop when nothing new turns up

An open-ended loop (bug hunting, research rounds, review rounds) can stop on
a verdict the agent writes, or on `no_new_items`: an edge condition that
matches once the last rounds of the loop produced only keys an earlier
round had already produced. Everything the node ever output in this run
counts as seen, so a round that finds nothing new cannot revive an old
finding.

```yaml
edges:
  - { from: hunt, to: report, condition: { type: no_new_items, node: hunt, field: findings, key: id, rounds: 2 } }
  - { from: hunt, to: hunt, condition: { type: node_status, node: hunt, equals: success }, max_traversals: 6 }
  - { from: hunt, to: report, fallback: true }
```

The exit edge is written before the loop edge (conditional edges match
first in declaration order), and the loop edge itself is conditional: an
unconditional edge would pre-empt every other route out of the node
(validator V34 reports that, in either order of the two edges). Keep the
`max_traversals` cap as the hard stop behind the condition.

A round counts only when the node finished successfully: failed,
timed-out and cancelled visits neither count nor break the streak, and the
verdict comes from the journal alone (no new event, no storage). It reads
the output `node_finished` recorded, which apb journals whole: the clip of
`context.output_max_bytes` shortens only the copy a prompt renders. The one
bound is the attempt's output capture (`output_limits`, 2 MiB head and 6 MiB
tail by default); an output larger than that loses lines in the middle, no
longer parses as JSON and so reads as unreadable, which breaks the streak:
a clipped array is never taken for a dry round.

A visit is readable when the node's output is a JSON object whose `field`
is an array (or a string holding one, the same tolerance the list loader
has) and every element yields a key: the element itself when it is a
string or an integer, or the element's `key` value, under the same key
rules list items follow (non-empty, at most 128 characters, printable, no
whitespace other than a plain space). Without `key`, elements are
read as the keys themselves; with `key`, elements are objects. Anything
else is unreadable: an unreadable visit breaks the streak and adds nothing
to the seen keys, so an agent that forgets the field never ends the hunt
by accident; the loop runs on to its `max_traversals` cap.

A readable visit is dry when every one of its keys was already seen before
it. A dry round raises the streak by one; a round with at least one new
key resets the streak to zero and adds its new keys to the seen set. The
condition matches when at least `rounds` successful visits exist and the
last `rounds` of them are all dry. `[]` is readable and dry, including on
the first visit. History is never reset: a `continue_from`, a revive, a
supervisor retry or a patch adds visits, and what a node output before
stays seen.

The prompt of the next round can name what was already found, through the
template `{{nodes.<id>.seen.<field>}}`: the keys seen so far, one per
line, in first-seen order, at most 200 keys and 8 KiB, with a final
`(N more not shown)` line when keys are left out. The cache key and the
attempt prompt are rendered from the same text, so the template moves the
node cache key when a new key appears (which is what makes the next round
a fresh computation).

The validator rules:

| Code | Severity | Meaning |
| --- | --- | --- |
| V164 | error | a malformed `no_new_items`: the `node` is unknown, not an `agent_task` or `script`, or is a list node; `field` or `key` is empty or holds a `.`, whitespace or a `}`; `rounds` is outside 1 to 10 |
| V165 | error | a `{{nodes.<id>.seen.<field>}}` template with no `no_new_items` condition on that node and field, or two such conditions on them that disagree on `key` |
| V166 | warning | the condition's `node` and the edge's source share no cycle, so the condition can never match |

## Edge ids and edge addresses

Every edge field: `from`, `to`, and the optional `id`, `condition`,
`fallback`, `join`, `max_traversals` and `require`.

An edge may carry an `id` (`[a-z0-9][a-z0-9_-]*`, at most 64 characters,
unique among the playbook's edges):

```yaml
edges:
  - { id: retry, from: review, to: fix, condition: { type: node_status, node: review, equals: failure }, max_traversals: 3 }
```

apb names each edge of a definition by an address. An edge with an `id` is
`id:<id>`; any other edge is `e:<from>><to>#<n>`, where `n` counts the edges
without an id that have exactly those ends, in the order they are written
(characters outside letters, digits, `_`, `.` and `-` in a node id are
written as `%XX`). Validation issues about an edge name its address, and
the version diff says which edge of one version corresponds to which edge
of the other. A derived address moves when an edge with the same ends is
added, removed or reordered, so give an `id` to an edge you want to keep
pointing at across versions.

The validator checks edges as individual things too:

| Code | Severity | What it means |
|------|----------|---------------|
| V121 | error | an edge `id` is malformed or used by two edges |
| V122 | warning | edges with the same two ends carry different `max_traversals`: the traversal count belongs to the pair, so every traversal of either edge counts toward both caps, and each edge stops at its own cap |
| V123 | warning | a fallback edge of a node that routes to one edge (it has a conditional or fallback edge and no plain one) is not that node's last outgoing edge; a fallback is only tried after everything else, so write it last |
| V124 | warning | such a node has two edges without `max_traversals` with the same target, condition and fallback flag; only the first can ever be taken (plain fan-out edges and bounded edges are not checked) |
| V125 | warning | an `output_field` edge compares a judge node's field with a value it never writes: a choice question writes one of its options, a noul question `true` or `false`, a score question with bands a band name and one without bands nothing under its own name (only `<id>_score`), and `decided_by` is `default`, `unavailable`, `<provider>/<model>` or `emulated:<provider>` |
| V136 | warning | a `human_review` decision is routed only by bounded edges, and the review has no fallback edge and no unbounded edge that decision can take: once the cap is spent the decision has no edge and the run fails at the review; put the cap on the edge into the review instead, or add a fallback edge |
| V144 | warning | a `review_status` edge that can never match: its source is not a `human_review` (only a review has a decision), or its value is not one of the source's effective options |
| V145 | warning | a `human_review` option no edge can carry: no `review_status` edge with that value, no unconditional edge, no edge with another condition that may match, and no fallback edge; a person who picks it ends the run at the review. Add a `review_status: <option>` edge or a fallback edge |

## expected_duration (progress estimates)

Every node may carry an optional `expected_duration`: the estimated wall time
of ONE execution. Give it as integer seconds (`90`), a single unit suffix
(`30s`, `5m`, `2h`), or a compound with units in descending order (`1h30m`,
`2h15m30s`). For a node inside a loop this is the per-iteration time. Use whole
numbers of the units above: an invalid value such as a bare decimal (`1.5`), a
negative number, a boolean, or a compound whose units are out of order or
repeated (`30m1h`, `1h1h`) still lets the playbook load but the validator flags
it as a V20 error.

When creating or editing a playbook, estimate `expected_duration` for every
`agent_task` and `script` node. A rough guess is fine; the trial and run
reports show expected vs measured durations, and you refine the numbers with
`playbook_update`. Nodes without it fall back to a 120s default, and the
validator emits a V19 warning. Waiting nodes (`human_review`, `wait`) count as
zero work, so leave their estimate at the default.

## Run input prompt (Start node)

Every run can carry a free-form "input prompt": the text available to node
prompts as `{{run.instruction}}`. Edit it on the Start node in the web editor,
or in the Run dialog. What you type there is remembered for this project
(see "Remembered run input" below): it is NOT part of the playbook
definition, does not create a version and does not change trust, and a frozen
playbook still accepts it. At run start the value is resolved once and
snapshotted immutably into the run.

### Remembered run input

A person who runs a playbook with the same values every time does not have to
type them again: the param values and the instruction can be remembered per
project. The Run dialog's "Remember for this project", `apb run --remember`
and `playbook_run` with `remember: true` keep what the start passed;
`playbook_memory` and `apb memory show|clear` read and forget it.

- Where: `.apb/memory/<project|global>/<id>.json` in the project, git
  ignored. A global playbook remembers different values in every project.
  Its memory file carries a MAC under this installation's key, so a file
  that came with a checkout (not saved by apb on this machine) is ignored
  with a diagnostic, as is a signed file put under another playbook's
  name: a repository cannot seed a trusted global playbook. Without a
  usable config directory for the key, saving a global playbook's input
  fails instead of writing a file the next read would ignore. Making a
  playbook global re-checks the moved values like a save.
- Precedence at start: an explicit value wins, then a compatible remembered
  value, then the param's `default`. For the instruction: an explicit one
  (an explicit empty one too), then the remembered one, then the legacy
  draft. A sub-playbook child takes nothing from memory or the old draft:
  the parent's consent covers its defaults and the instruction the parent
  passes. The
  run's `run_provenance` event lists what came from memory (`remembered`),
  and every start surface says it: `recalled` in the `playbook_run` and
  dashboard answers, a `used remembered input:` line from `apb run`.
- A start remembers its input only once it succeeded (for `apb run`, once
  the run gate and the budget check passed), checked against the
  playbook's current version; a refused start changes nothing.
- Values are bound to the params as they were saved. After the params
  change, each value is checked again: one whose param is gone, whose value
  no longer parses as the param's type, that is not one of the options now,
  or whose param became secret is reported as incompatible with the
  reason, never used. A value that still fits a changed type is used
  (`schema_changed` says the params changed). The next save drops every
  value that no longer fits, so the file never keeps one.
- Never stored: a `secret: true` param, a param whose name says it holds a
  credential (`password`, `token`, `secret`, `api_key` and the like), and
  any value or instruction that looks like a credential (a token prefix
  such as `ghp_`, a JWT, a bearer header, a value after `password=` or
  `api_key:`, a URL with a password, a Slack webhook, a long random
  string). They are refused by name with a reason; the value is not
  echoed. Making a playbook global does not carry an old instruction draft
  that looks like a credential either.
- Reading memory changes nothing: a file that does not parse reads as
  empty with a diagnostic, and the next save moves it aside
  (`<id>.json.corrupt-<time>`). A file of a newer format is left alone.

Behaviour change for an existing project: the old instruction draft lived in
the definition (`meta/instruction-draft.md`), so a project that committed it
shared one draft through git, and a global playbook shared one draft across
every project. That file is now read only, as a seed: it is used when
nothing is remembered, and an edit goes to the project's local memory
instead. Delete the committed file once nobody needs the seed.

`playbook_trial` accepts the same `instruction` argument as `playbook_run`, so
an instruction-driven draft can be trialed with a real instruction before it
is ever approved.

## Finish answer

A finish node may carry a `prompt` and an optional `profile`. With a prompt, an
agent composes the run's final answer from the accumulated run context (params,
instruction, node outputs, reviews, hooks, compacted context) and that text
becomes the run answer, shown on the dashboard and returned by run_status and
run_report. A finish without a prompt stays instant and free with no answer.
Do not set a profile without a prompt (validator V21). Estimate
expected_duration on a finish-with-prompt like any agent step.

The answer is written for a person by default: the composer's prompt carries
apb's writing brief (see "Writing for people" below). When the answer is
read by another agent instead (a sub-playbook whose parent parses it, a run
whose caller is a script), set `audience: agents` on the finish node and the
brief is left out. `audience` on a finish without a prompt has no effect
(validator V101, a warning).

## Writing for people

Some of what a run writes is read by a person, not by the next step: the
finish answer, a pull request description, a reminder mail, a chat post, a
note in a CRM. For that text apb adds one fixed brief to the agent's prompt:
lead with the conclusion, say who acts next and what they do, state facts
(numbers, names, links) and mark what was not checked as not verified, use
the reader's words instead of apb's internal terms, keep it short.

The brief goes only where a person reads the output:

- the finish composer, unless the finish node says `audience: agents`;
- an `agent_task` marked `audience: people`;
- a node granted a connector function that declares a `people:` block (the
  official `telegram`, `slack`, `smtp` and `zulip` send functions and
  `github.create_pull`; see "Text people read" in `docs/CONNECTORS.md`).
  Its connector block also names the arguments people read.

```yaml
  - id: draft_reminder
    type: agent_task
    audience: people        # the mail draft is read by the customer
    prompt: >-
      Draft the payment reminder for {{item.name}} ...
```

`audience` is allowed on `agent_task` and `finish` (`people` or `agents`).
Every other prompt stays byte for byte as it was, so cache keys do not
change. The brief shapes how an agent writes; it is not a check. The run's
own report says what was verified and what was not, whatever the answer
claims (see "Run outcome" in `docs/MCP.md`).

To hear about a run while it waits for you (a review, a question, a pause, the
end) through a chat or mail you already use, see `docs/NOTIFY.md`.

## Host execution mode (running without agent CLIs)

A playbook needs nothing special to run in host execution mode (informally
"mono-agent" mode): it is a per-run choice, not a playbook or profile field.
Runs are `cli` by default: apb spawns the agent CLI each node's profile names.
Pass `execution: "host"` on `playbook_run` (CLI: `apb run --execution host`)
only when the person explicitly asks for it: mono, host or single-agent mode,
or for the run to use your own subagents. Do not choose it yourself. The only
other way a step runs as a host task is the automatic fallback below, when no
CLI of the step can start. Nothing detects a host by name, there is no
machine switch, and a project `.apb/config.yaml` can only turn the fallback
off. A playbook with a list node (`list:`) is refused in host mode at run
start: list nodes run with `execution: cli` only in this release.

In host mode apb spawns no agent CLI. Every agent step (and a finish answer)
becomes a host task that `run_wait` returns in `pending_tasks`, each with the
full `prompt` (the rendered node prompt, report contract included), the
profile's `role_prompt`, the `skills` paths, the `workdir`, the `env` to set
(`APB_RUN_DIR`, `APB_RUN_ID`, `APB_NODE_ID`, `APB_STATUS_FILE`), the `outputs` contract, a
`deadline` from the node's `timeout_seconds`, and a `model_hint` for fallback
entries and routed tiers. The hint is only the model the profile declares for
that chain step, labelled by `hint_source` (`primary`, `fallback` with its
index, or `tier`), `fallback_of` (the attempt that closed the previous step
and how: `failed`, `expired`, ...) and the one-line `hint_note`; the host
picks the model itself (`hint_note` opens with `advisory:`). Run each with your
own subagent tool in the current session, never by launching another agent
CLI or process such as `claude -p`, and never with permission-bypass flags:
that is the execution contract each task carries verbatim as `execution_note`
(see "The execution contract" in `docs/HOST-INTEGRATION.md`). Independent tasks may run
concurrently. Submit each final reply verbatim with `run_task_submit`
(`succeeded`, `failed`, or `blocked` with the question for the user). The
engine treats the reply like a finished CLI attempt: report block, status
file, `success_check`, `require_verdict` (the submission counts as the verdict
unless the subagent wrote the status file), the completion check, retries and
fallbacks (each a new task, so a fallback's or a tier's task does appear in
host mode: an expired deadline or an unanswered question advances the
profile's chain at once, while a `failed` submission first spends the node's
retries on the same step), loops, gates and resume all work unchanged.
Sub-playbooks inherit the mode; their tasks show up on the parent run.

What host mode ignores in a profile: the executor's `agent`, `model` and the
`agent` of each fallback (a fallback's `model` becomes the hint), the
invocation `command`, `environment: minimal` (a claude-only mechanism) and
`continue_session` (a host subagent has no session apb can continue; the node
starts cold with `session_handoff.reason: host_mode`). The role prompt,
skills, `timeout_seconds`, `expected_duration`, `outputs`, `success_check`,
`require_verdict`, `completion_check`, `protect` and the goal criteria apply as
always. Context compaction
is skipped (it would spawn a CLI).

Host fallback: a `cli` run you start in the background or under `supervise:
self` can also hand you a single step as a host task when none of its CLIs can
start at all (the binary is missing, or it is not logged in); the journal
records `execution_fallback`. Ordinary agent failures never fall back. Turn it
off with `execution: { fallback_to_host: false }` in the global config or the
project `.apb/config.yaml`; `APB_EXECUTION=cli` turns off host mode and the
fallback for a process.

## Sub-playbooks (the playbook node)

A `playbook` node runs another playbook as a full child run:

    - id: translate_book
      type: playbook
      playbook: book-translation      # or { id: book-translation, scope: global }
      instruction: "Translate the plan from {{nodes.plan.output}} chapter by chapter."
      expected_duration: 2h

The node's rendered instruction becomes the child's run input; the child's
finish answer becomes the node's output. With `output: outputs` on the node,
the output is instead one compact JSON object of the child's run outputs
(see "Run outputs (outputs:)"): each output with a value or `null` under its
name, a `pick: all` output as an array, missing outputs left out. Later nodes
read them like any named output, `{{nodes.<node>.output.<name>}}` in a
template or an `output_field` edge condition, and V46 checks those reads
against the names the child declares when the child resolves in the same
registry. A failed child fails the node as before. An older apb drops
`output` and passes the answer text. The child is an ordinary playbook (any
playbook can be a child). The parent's policy gate walks the whole reference
tree once and pins each child, so you consent to the whole tree at parent start;
an untrusted child blocks the parent, and a reference cycle is refused. Nesting
is limited to 5 levels. Set expected_duration explicitly on a playbook node
(validator V19 nudges you): the parent cannot sum the child's own estimates.

## wait (a timer, a signal or an inbox event)

A `wait` node stops the run until a timer fires, a signal arrives or an
inbox event is stored:

```yaml
nodes:
  - { id: cooldown, type: wait, wait_for: { type: timer, seconds: 7200 }, timeout_seconds: 10800 }
  - { id: ci, type: wait, wait_for: { type: webhook, key: ci }, timeout_seconds: 1800 }
```

- `wait_for: { type: timer, seconds: N }` ends successfully after N seconds of
  active run time; `wait_for: { type: webhook, key: K }` ends when a signal
  with that key arrives (`apb signal <run> <key>`).
- `timeout_seconds` is required: past it the node fails (route the failure
  with a `fallback` edge).

The third kind, `wait_for: { type: inbox, ... }`, waits for the first
matching event in a connector account's inbox; it is covered under
"Connectors (external services)", "Waiting for an inbox event".

A timer or inbox wait with more than a minute left pauses the run until it is due,
when it is the only thing the run is doing (no other node ready or running,
no deferred retry open, no control waiting): no driver and no agent runs (only the small pause waker waits), the busy lock of
a write run stays parked, the pause waker resumes the run when it is due and
`apb resume --all` after a restart, and an inbox wait also when an event of a
listed type is stored above its position (within the waker's poll). The park
line names no kind: a parked wait reads "waiting at `<node>` until <T> at
the latest; a waker resumes the run" on every surface, for a timer and an
inbox wait alike. A webhook wait and every wait of an
unattended, supervised, eval or child run keep their driver. A playbook with
a timer or inbox wait carries the run guard `wait_park`, so an older apb refuses to
resume or pause its runs while they wait.

<!-- issue #192: forward patches and candidate trials -->
## Supervisor policy (supervisor.policy)

`supervisor.policy` tunes what a run's supervisor may do and how its playbook
patches become the norm:

```yaml
supervisor:
  policy:
    capabilities: [observe, retry, rebind, patch_playbook]  # default: all
    promote_supervisor_patches: on_success  # | always | manual | { after_n_successes: 3 } | { when: quality }
    trial_candidates: next_run              # | off | { share: 0.3 }
```

- `capabilities`: the supervisor tools the run grants (see MCP.md).
- `promote_supervisor_patches`: when a supervisor patch moves `current`.
  For an in-run patch (`scope: current_run`, the run migrates onto it) it is
  decided by the run it was made in; a `workaround` is never promoted. For a
  forward patch (`scope: next_runs`) it is decided by the candidate's trial
  runs: `on_success` and `always` promote on the first successful trial,
  `{ after_n_successes: N }` on the N-th, `manual` never (a person promotes it
  with the dashboard's "Use"; the trials still count and still reject).
  `{ when: quality, compare, min_runs, max_trials, window, margin }`
  compares the candidate's graded trial runs with the graded runs of
  `current`, criterion by criterion, and promotes (only when shown not
  worse, within `margin`), keeps `current`, waits for more trials or hands
  the decision to a person; one failed trial alone rejects nothing. It
  needs a `quality:` block with criteria in force, `outcome` among them
  (V107); a gate that does not read falls back to `manual` (V106); see
  "quality (run quality)" below and docs/QUALITY.md.
- `trial_candidates`: whether a run started without an explicit version runs
  the playbook's candidate version. `next_run` (default): every such start
  does; `off`: none (the candidate runs only when asked for by version);
  `{ share: p }`: a random share `p` (0 to 1) of starts, drawn per start.
  The policy of the `current` version decides.

A forward patch is how a supervisor improves the playbook for later runs
from what it saw in this one, including nodes that already ran: the run
keeps its version, and the new patch version becomes the playbook's
**candidate** (a `candidate` pointer next to `current`, one at a time; a newer
forward patch replaces it, and its provenance names the version it was based
on). A trial run that succeeds with every goal criterion holding counts
towards promotion; a failed trial, or one where a goal criterion did not
hold, drops the candidate (the journal's `candidate_rejected`), and the next
runs use `current` again. A promotion journals `candidate_promoted`.
`run_status`, `apb runs`, the dashboard run page and `apb stats` mark the
trial runs; the version history marks the candidate and each version's
outcome (`promoted`, `rejected`, `superseded`). A start that asks for the
candidate by version counts as a trial too; eval runs and sub-playbook
children never do.

A forward patch may not change the goal, the declared or effective effects,
the irreversible steps, `requires`, the `supervisor` block, the decision
opt-ins in `defaults` (`host_decisions`, `retry_advice`), `worktree`, the
`quality:` block, a node's connector grants or the sub-playbook a node runs; it must pass the
validator and be classified `improvement`. It may bind another profile: the
run gate checks the candidate's profiles on their own. Its base must be
`current` or the candidate on trial (`stale_base` otherwise).

The candidate inherits the trust of `current`, like an in-run supervisor
patch inherits the trust of the version its run started on. When `current`
is approved, a start without a version runs the candidate with no extra
question; when it is not (or a profile, connector or sub-playbook of the
candidate is not trusted), the start runs `current` and reports
`candidate_skipped: untrusted` instead of refusing. A person's
acknowledgement never covers an untrusted candidate; start it by its version
to try it anyway. A version a person saves or promotes by hand ends the
trial (`superseded`).

## trigger (matching contract)

`trigger` is the only thing used for matching. Keep fields machine-oriented and
in English so the FTS escalation stays language-agnostic:

- `when`: canonical phrasings of when to apply (max 5 items, each <= 120 chars)
- `avoid_when`: when not to apply
- `examples`: example user requests

The free-text `description` and display `name` never enter matching.

## requires (applicability)

`requires` declares what a project must have for the playbook to apply. The
server runs a preflight before a run and reports anything missing:

- `files`: paths that must exist
- `commands`: commands that must be on PATH

Scope (project vs global) is only about where the definition is stored, not
about applicability. A global playbook still declares `requires` to stay honest
about where it can run.

## Launch policy (agent_launch)

`agent_launch` says how far a coding agent may launch the playbook on its
own:

```yaml
schema: 2
id: deploy
version: 1.2.0
agent_launch: ask   # allow (default) | ask | deny
```

- `allow`: an agent starts it like a person does (the behaviour without the
  key).
- `ask`: an agent's start is refused with a launch nonce; the host asks the
  person and calls again with `confirm_launch` (MCP) or `--confirm-launch`
  (CLI), together with the `launch_version` and `launch_choice` the refusal
  named, so the retry runs exactly the version the person was shown.
- `deny`: only a person launches it, from the dashboard or from an
  interactive terminal (where `apb run` asks).

The key is part of the definition and its trust digest. It covers a start,
`playbook_trial`, `playbook_execute_plan`, `apb eval` and the first resume of
a run that holds no authorization; a run authorized once is never asked again,
including after a pause. A run's policy is the strictest over its whole tree,
so a sub-playbook's `deny` makes the run `deny`. Inside a run step (a script
or an agent with `APB_RUN_ID` or `APB_HOST_TASK` set) nothing confirms a
launch, whatever the channel. `apb eval --yes` approves the suite and its
cost, never a launch.

**The floor.** Removing or loosening the key does not loosen the policy for
an agent: every saved version raises the playbook's launch floor, and an
agent's save (`playbook_update`, `playbook_create` over an existing or
trashed id, a capture, a discover save, `playbook_make_global`, a trash
restore, a supervisor or forward patch) that declares less than the floor is
refused with `launch_policy_loosened`. A person lowers it by saving the
looser version in the editor of a dashboard signed in with a key (the editor
shows the floor and asks before it lowers it; a dashboard without keys never
lowers a floor), or at a terminal:

```sh
apb launch floor deploy                  # print the floor
apb launch floor deploy --lower-to allow # asks; refused inside a run step
apb launch floor triage --global --lower-to ask
```

A global playbook has one floor for the whole machine, so it holds in every
project that runs it; a project playbook's floor is keyed by the workspace
that owns it.

**Settings.** The machine's `<config dir>/policy.yaml` and the project's
`.apb/policy.yaml` take a `launch:` section beside `notify:` and
`billing:` (the `billing:` section is described in GUARDRAILS.md "Billed
use"):

```yaml
launch:
  agent: ask                     # the default for every playbook
  playbooks:
    "<workspace id>/deploy": allow   # machine file: exact keys, or global/<id>
```

In the project file, `playbooks:` keys are `<id>` or `global:<id>`. The
project file only narrows; an exact machine entry replaces the playbook's
declaration and floor (the machine file is the person's own). The fit report,
the dashboard's start dialog and `apb doctor` show the effective policy, its
sources and the floor; `apb runs <id>`, `run_status` and the run page show
how a run was authorized. See GUARDRAILS.md "Launch policy for agents" for
the guarantee and its limits.

## Will it fit here?

Before a playbook runs in a project, one read-only report tells whether it
can, in four separate sections, so a missing trust approval never hides a
missing file and the other way round:

- **Compatibility**: what the project cannot change by configuration: the
  lifecycle, `requires`, the sub-playbook tree, scripts the version lacks
  (V92) and connectors that do not resolve. Cold session handoffs and
  `protect` globs that match nothing are notes.
- **Setup**: what a person can provide: profiles, skills and the models of
  their executor chains, connector accounts and secret env vars, and param
  values a start must pass (`param_needs_value`) or that memory holds in a
  form that no longer fits (`remembered_incompatible`). A start that leaves
  such a param without a value is refused on every surface (the CLI, MCP
  and the dashboard) with policy `param_needs_value`, the params in
  `missing` and a `provide_param` start action for each.
- **Trust**: each digest of the tree (the playbook, imported scripts,
  profile bundles, connectors and accounts, sub-playbooks) with whether it is
  approved and whether an acknowledge at start stands in for it.
- **Consent**: the irreversible sources a start must be agreed to, and the
  effects of the whole tree.

`ready` (no blocking compatibility or setup item) and `trusted` are reported
apart: an untrusted playbook can be ready. `ready` does not mean a start goes
through unasked: `trusted` and `needs_consent` say what a start must still
be approved or agreed to. When the sub-playbook tree cannot be resolved, a
`tree_not_assessed` note says the effects and trust items cover the
playbook alone; memory that cannot be read is a `remembered_unreadable`
note, and memory that is ignored (corrupt, or not saved by this
installation) a `remembered_ignored` note, never a failed report. A
playbook that binds both role profiles, `apb-main` and `apb-reviewer`, with
the reviewer on the main role's agent gets a `same_agent_reviewer` note:
reviews run in a fresh session but are less independent. The same report backs
`playbook_adopt_report` (with `scope` and `workspace`), `playbook_catalog`
with `fit: true` (a summary per entry), `apb adopt [--scope]` and the
dashboard's Fit panel. For a global playbook the report answers for the
project it is asked about: the same playbook may fit one project and not
another while its trust stays the same.

## effects

`effects` declares the playbook's side effects. Declarations can only widen what
the server infers from node types, never narrow it. Values: `fs_read`,
`fs_write`, `network`, `external`, `secrets`, `irreversible`. A script or
agent node may declare what it really does in its own `effects` (the demo's
script declares `[fs_read, fs_write]`): a run still counts everything such a
node can do. The dashboard's effects box marks an effect `assumed`
(`assumed_effects` of the playbook detail) instead of listing it as an
effect the playbook has only when nothing else covers it: no declaration of
the playbook or of any node, no node kind that implies it, no node without
a declaration that infers it, no connector binding and no baseline source.
Declare
`irreversible` for anything that cannot be rolled back (a push, a merged or
opened pull request, deploys, publishes, external notifications): a run of a
playbook whose tree declares it starts only with an explicit consent (MCP
`confirm_irreversible` with the refusal's `consent_nonce` after asking the
person, a `y` to the question `apb run` asks at a terminal or
`--confirm-irreversible=<consent_nonce>`, the dashboard's Run dialog), which
the run manifest records as `consent: { irreversible: true, by: ... }`. A
connector function flagged `irreversible: true` that a node is granted counts
the same way. A node that looks like a merge, push, deploy or publish step by
its name but declares nothing is warning V90: declare it. A `publish` node
implies `network`, `external` and `irreversible` without a declaration
(see "Publishing (the publish node)"). A
trigger or a headless start without that consent is refused before the run is
created. A sub-playbook inherits its parent's consent, so declaring
`irreversible` on a child makes every parent that runs it ask once, at start.

A node can declare its own `effects` too, for example on the one step that
merges or deploys:

```yaml
- id: release
  type: agent_task
  prompt: "Publish the release"
  effects: [irreversible]
```

A node's declaration widens the playbook's effective effects the same way
(so it needs the same consent at start), and it is what V73 reads before the
name of the node: an automatic review
decision (`auto_decide`) is refused on a gate followed by a node that
declares `irreversible` or `secrets`, whatever the node is called.

## budget (run spend limit)

`budget` caps what a run spends, in tokens, in US dollars or in both. It is a
predictive stop: before each agent node and each `playbook` node, the engine
checks whether what is left still covers the node's median spend in
comparable past runs, and pauses the run before the node when it does not.

```yaml
budget:
  tokens: 400000          # input plus output tokens of the run's agent attempts (cache excluded)
  usd: 4.00               # what the agent attempts cost, in US dollars (see "What counts as money")
  on_no_estimate: ask     # ask (default) | pause | continue
```

At least one of `tokens` and `usd` is required. `on_no_estimate` says what
happens before a node that has no estimate (no comparable run reported its
spend) or when what the run spent is unknown: `continue` runs it, `pause`
pauses the run before it, and `ask` makes the person decide at start (see
below); an `ask` nobody answered acts as `pause`. One exception: a run that
already spent its limit (what its attempts reported alone reaches it)
pauses before the next gated node under `continue` too.

**What counts as money.** Every cost an agent CLI reports carries its
basis (`cost_basis` on `attempt_finished.usage`): `billed` (an api key or a
cloud account), `subscription_equivalent` (the list price of work a
subscription covers: some CLIs print a non-zero cost on a subscription
login, and nobody is billed it) or `unknown`. The basis is never guessed,
and a cost reads as a subscription equivalent only when the facts show a
subscription login is what the agent uses; any doubt reads as `billed` or
`unknown`. The agent's own module tells it from what it can read locally
without a network call and without reading a secret value (which login
variables reach the spawned process, by name; the agent's settings and
login files, by key name); a module that does not know its agent's logins
leaves it to a subscription you declared for the agent or for the provider
of the model (`subscriptions:` in `<config_dir>/models.yaml`, written by
`apb subscriptions` or MCP `subscriptions_set`; one declared with
`coverage: partial` decides nothing); else it stays `unknown`.

Two modules tell a basis today, and each decides every case itself (a
declaration says what you pay for, not how the process logs in).

codex's module reads, by name only, the login variables that reach codex
(`CODEX_API_KEY`, `OPENAI_API_KEY`: `billed`) and `OPENAI_BASE_URL`
(`unknown`), whether `config.toml` in codex's config root (`$CODEX_HOME`,
else `~/.codex`) names a `model_provider` anywhere (`unknown`), and the
top-level keys of `auth.json` there: an `OPENAI_API_KEY` key with a value
is an api key login (`billed`), a `tokens` key with a value an account
login (a subscription equivalent); no login file or an unfamiliar one is
`unknown`.

claude's module reads the login variables that reach claude and the same
names in the
`env` block of every settings file claude loads (the managed ones, your
user settings unless the profile runs in the minimal environment, which
leaves them out, the project's `.claude/settings.json` and
`.claude/settings.local.json` in the working directory, and the local file
at the root of the git repository around it, or of the main checkout for a
worktree), their `apiKeyHelper` and `forceLoginMethod`, and the login
claude recorded. A git variable that moves the repository claude finds
(`GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`) or a `.git` entry apb cannot
follow is `unknown`. claude reloads its settings while it works, so these
facts are read before the attempt starts and again after it ends; when
anything differs (a settings file changed, added or removed in between,
or the login changed) the attempt's basis is `unknown`. A cloud provider switch
is `billed`; `ANTHROPIC_BASE_URL` (a gateway or another endpoint) is
`unknown`; a key, a key helper or a Console login (a key that login created,
or `forceLoginMethod: console`) is `billed`; a settings file that cannot be
read honestly (not a regular file, larger than 1 MiB, not JSON, a project
file reached through a link) is `unknown`; a subscription token
(`CLAUDE_CODE_OAUTH_TOKEN`) or a recorded subscription login of a known
plan is a subscription equivalent; anything else is `unknown`. A host
task's usage (host execution mode) has an unknown basis.

The `usd` limit counts every reported cost, whatever its basis: a
subscription can bill extra usage under the same login once its own
allowance is used up, so a subscription equivalent may be money too. A
person who knows their plan never bills extra sets
`budget_counts_subscription: false` in the `billing:` section of the
machine's `policy.yaml` (GUARDRAILS.md "Billed use"); the limit then counts
`billed` costs and costs of `unknown` basis only, and a subscription
equivalent counts as `0`, a known amount. A project's file can turn the
setting back to `true`, never to `false`. The run records the setting in
force on its `budget_set`, at start and at each resume that changes the
budget. An attempt that reported no cost is estimated, never zero. The
estimate's dollar figure is the price the work was reported at, whatever
the login of the runs it was learned from, so the gate weighs a node at
what it would cost when billed. There is no separate limit for subscription
equivalents.

**Precedence.** A run argument overrides the block per field: MCP
`playbook_run` and `playbook_execute_plan` take `budget: { tokens, usd,
on_no_estimate }`, `apb run` takes `--budget-tokens 300k`, `--budget-usd 3.50`
and `--on-no-estimate continue`, and the dashboard's Run dialog has a token
and a dollar input. A run may set a higher or a lower limit than the block.
With neither a block nor a run argument the run has no budget and no gate.
An `on_no_estimate` without any limit (in the block or the run) is refused:
`apb run` exits with an error, MCP and HTTP answer `invalid_budget`, and a
block with only `on_no_estimate` is a V96 error. A token amount takes `_`
separators (`300_000`), never a `,`: `1,5m` is refused, not read as `15m`.

**The estimate.** A top-level run with a budget, or one a launch surface
showed an estimate for, writes the estimate it started with
(`runs/<id>/estimate.json`; best effort, a failed write never fails the
start; with run overrides it is computed for the overridden bindings, not
taken from the one shown), from the newest 50 runs of the same playbook
version and execution mode (`cli` or `host`) among the project's newest 200
run directories this apb created (a planted run directory takes no place
among them). A node's spend comes
only from runs where it ran with the same profile digest (its `profile.yaml`
and SOUL, so its model too). `apb run --estimate`, MCP
`playbook_get(estimate: true)` and the Run dialog show it before a start:
time, tokens and cost with a range, how many comparable runs there are, how
many attempts reported no usage, and the nodes with no estimate. Below 3
comparable runs it is indicative only. See `docs/STATS.md` for the method.

**The gate.** Before a gated node starts a visit, per limited dimension:

- the node's need is the median spend of one visit of it;
- what is left is the limit minus what the run spent, minus the medians of
  the members of a parallel batch that were admitted and are still running
  (so parallel branches do not all pass against the same amount);
- a cost on a subscription basis is money `0`; one of unknown basis counts
  in full; a node's median is the price its work was reported at, whatever
  the basis (see "What counts as money");
- an attempt that reported no usage (or no cost, for dollars) is never
  counted as zero: it is estimated with its node's median per attempt, and
  when no median exists what was spent is unknown. What the attempts did
  report is still a lower bound: when it alone leaves nothing (basis
  `exhausted`) or less than the need (basis `median`), the run pauses
  whatever the policy; only while it still fits does `on_no_estimate`
  decide;
- a list node is gated before each batch, with the median per item times
  the items of the batch; a node in a loop is gated at every traversal;
- a node that fell back to another executor in this run (a profile fallback
  in its latest visit, or a host fallback at any time) has no estimate,
  because its history is another executor's.

When less is left than the need, the run pauses before the node (the journal
has `budget_gate` with `decision: paused` and `run_paused` with `by: engine`
and a reason that starts with `budget (`). A plain admission journals nothing.

**At start.** With `on_no_estimate: ask` and a gated node that has no
estimate in a dimension the budget limits (a node with token history but no
cost history counts under a dollar limit), the person decides before the run
starts: MCP refuses the start
with `budget_needs_decision` (the estimate and the nodes) until the call sets
`budget.on_no_estimate`, the dashboard's Run dialog shows a pause or continue
choice, and `apb run` asks at a terminal (without one, `ask` stays and the
run pauses before such a node).

**Resume.** A run its budget paused does not continue on a plain resume: the
refusal (`budget_paused`, `apb resume` exit 2) names the node, what it needs
and what is left. Resume it with a change:

- a raise, added to the limit in force: `--raise-budget-tokens 100k`,
  `--raise-budget-usd 2` (MCP `run_resume` `budget: { raise_tokens,
  raise_usd }`, the dashboard's Resume form);
- a new limit: `--budget-tokens`, `--budget-usd` (`tokens`, `usd`);
- another policy: `--on-no-estimate continue` (`on_no_estimate`);
- or `--over-budget-once` (`once`): the paused node (or the next batch of a
  list node) runs once over the budget, then the gate applies again.

A set and a raise of the same dimension in one resume are refused. A raise,
a new limit or a policy is journaled as `budget_set` with `source: resume`,
and `once` as `budget_gate` with `decision: waived`; what was spent is never
reset. Both are journaled only when the resume is admitted, under the run's
event lock right before its `run_resumed`: a refused resume (environment
drift, a finished run, a busy workdir, another resume that won) journals
none, and a change is applied once per pause, so a second submit of it for
the same pause is refused. A waiver covers the pause it resolved: a later
budget pause, or a resume from another node, drops it. A running run's
budget does not change: pause it first. A budget may also be set at resume
on a run that had none.

**Who changes a budget.** The engine refuses a budget change, and a plain
resume of a budget pause, from a supervisor or from its own waker. That a
person stands behind an operator's change is each surface's rule: `apb
resume` and the dashboard are a person at a terminal or a browser; MCP
`run_resume` answers a `budget` first with
`budget_change_requires_confirmation` and a `budget_nonce`, and applies it
only when called again with `confirm_budget` set to that nonce, after the
agent showed the person the change. Like the irreversible consent nonce it
is not a secret: it makes the agent stop and ask, it cannot prove a person
answered. A run a supervisor agent watches refuses budget changes over MCP
outright (`budget_change_refused`).

**Limits.**

- It is not a ceiling: a node the gate admitted may spend past the limit,
  and the estimate's range is wide on purpose (the medians of the nodes add
  up as if they moved together).
- A sub-playbook's spend counts toward its parent's budget and its
  `playbook` node is gated as one node, but nothing inside the child is
  gated, and the child's own `budget:` block is ignored under a parent.
- What decision models spend is not counted; they keep their own budget
  (`docs/DECISIONS.md`).
- A subscription plan that reports no cost leaves the dollar dimension
  without an estimate: with a dollar limit, `on_no_estimate` decides before
  every gated node, and the start answer warns about it.
- An older apb that reads a journal with `budget_set` or `budget_gate`
  refuses to continue the run only until the next checkpoint, then continues
  it without enforcing the budget.

| Code | Level | What it covers |
|---|---|---|
| V96 | error | `budget` declares neither `tokens` nor `usd` |
| V97 | error | `budget.tokens` is 0, or `budget.usd` is not a finite amount greater than 0 |
| V98 | warning | a `budget` on a playbook with no agent node and no `playbook` node, so it never applies |

## concurrency (one run per key)

`concurrency` keeps at most one active and one waiting run of a playbook
per rendered key, in the project the playbook runs in. It is what a
routine an outside scheduler starts needs when two events of one customer
arrive before the last run finished: without it the runs overlap; with it
the newest start decides.

```yaml
concurrency:
  key: "{{params.account}}"   # a template over params.*; absent: one key for the whole playbook
  on_busy: queue_latest       # or supersede, refuse
```

The key is rendered once at start from the params and kept as a keyed
MAC for ownership; people see a scrubbed display text of at most 120
characters. What `on_busy` says about a busy key:

- `queue_latest` (the default): the newest start waits for the key; a
  newer start replaces the waiting one, which ends aborted `superseded:`.
  There is at most one waiting run per key.
- `supersede`: the newest start also stops the active run, gracefully,
  and runs after it.
- `refuse`: a busy key refuses the start `concurrency_busy`, naming the
  holder; `apb stop <id>` frees the key.

A keyed start waits for the tree only after it holds its key, so a run
waiting for its key holds no working-tree lock and never blocks the run
that holds the key. A queued run keeps its deadline (it ends at it in the
queue), a posted pause applies at its first boundary after it got the
key, a supervisor of a queued run starts after its turn, and a start
whose key reads a value that looks like a credential is refused
`concurrency_key_sensitive`, naming the param, never the value.

A queued routine that reads `run.previous_success.*` resolves its window
once it got the key and before its first node, so a run B queued behind A
renders A's facts, not the success before A. A resume of a keyed run
reserves its slot before the tree and gives it back when the resume is
refused; a second resume of the same run while one is in progress is
refused `concurrency_busy`.

A sub-playbook child never takes a slot of its own (its parent may hold
the same key), and a run step never waits for or replaces the run that
started it: that start is refused `concurrency_own_run`, whatever
`on_busy` says. A start refused `concurrency_busy`,
`concurrency_own_run` or `concurrency_key_sensitive` leaves no run
directory, and a start key it carried stays free for a later start of the
same event.

The slot state lives in `.apb/concurrency/`, signed by this
installation; a file that does not verify refuses starts and resumes of
the playbook `concurrency_state_unreadable` until it is moved aside. A
run that took a slot carries the guarded feature `concurrency`, so an
older apb refuses to continue it, and a supervisor patch may not change
the block.

| Code | Level | What it covers |
|---|---|---|
| V210 | error | the `key` is empty or over 500 characters, or reads something other than a declared non-secret `params.<name>` (a node output, an undeclared param, a `secret` param, or a param whose name looks like a credential) |
| V211 | warning | `on_busy: supersede` on a playbook whose effective effects include `irreversible` |

An older apb drops the block and would start overlapping runs; a run that
took a slot is guarded against it.

## deadline (a run's wall-clock limit)

`deadline` bounds how long the world waits for a run. It is a duration
(`45m`, `2h`, `1d`) on the deadline clock: wall time since the run
started, without the time a person paused it and the time it sat ended
before a resume. Engine and supervisor pauses (a quota pause, a budget
pause), waits on reviews and questions, and the wait for a busy working
tree all count: a digest that waited out a quota until noon is stale.

```yaml
deadline: 45m
```

The run argument overrides it: `apb run --deadline 30m`, MCP
`playbook_run { deadline: "30m" }`, the HTTP start body
`{ "deadline": "30m" }`. A value that does not parse is refused
`deadline_invalid` before anything starts.

When the deadline passes, the run ends `run_aborted` with a reason that
starts with `deadline_exceeded:` (by the engine), whatever state it is in:

1. Driving: no node, attempt, batch member or list item starts after the
   deadline, and the attempts in flight get SIGTERM, the grace period of a
   `--now` pause, then SIGKILL. They close as aborted. An open host task is
   closed `cancelled`; apb has no process to signal there, so the host's
   subagent may still finish its work, and its submission is refused.
2. Queued for the working tree: the run ends without taking the lock.
3. Paused or released with no driver: one deadline waker per run ends it.
   A person's pause freezes the clock, so it is never ended while a person
   holds it.
4. After a reboot: `apb resume --all` ends a run whose deadline passed
   (`deadline_stopped`) and arms the waker of one with time left.

A sub-playbook child takes no deadline of its own: its parent's stop
reaches it, also while it is still being prepared. A baseline check's
connector read on the drive thread waits no longer than the time left; a
read the deadline cut short records nothing, so a resume with more time
reads it afresh. A send in flight stays in the send ledger as `unknown`.

Resuming: a plain resume of a run past its deadline is refused
`deadline_passed`. `apb resume <run> --deadline 30m` (MCP `run_resume {
deadline }`, the HTTP resume body `deadline`) gives it that much more time
from now. The engine never resumes a run past its deadline, and a quota
probe never runs for one.

A supervisor patch may not add, drop or change `deadline`
(`deadline_changed`); only a person grants time, at a resume. A run with a
deadline carries a run guard naming `deadline`, so an apb that does not
know the field refuses to continue it rather than run it without its
limit. A scenario run ignores `deadline` (its timing is scripted), and an
eval run keeps its own wall-clock limit.

Every run surface shows the deadline: `apb runs <id>` prints `deadline:
45m, 12m left (ends <UTC>)`, `deadline: 45m, 12m left, frozen (paused by a
person)` or `deadline: 45m, exceeded`; MCP `run_status`, the HTTP run
detail and the dashboard carry the `deadline` block.

| Code | Severity | Meaning |
| --- | --- | --- |
| V200 | error | `deadline` is not a duration, is zero, under 1 minute or over 30 days |

## health (a routine across runs)

A routine that keeps failing, or that stops running, says nothing about
itself run by run. `health:` names the rules a watched playbook is judged
by across its runs, and what happens when one trips:

```yaml
health:
  consecutive_failures: 3                               # the newest 3 counted runs all failed
  failure_rate: { at_least: 0.5, window: 10, min_runs: 5 } # half of the newest 10, with at least 5
  overdue: 26h                                          # no successful run for 26 hours
  on_trip: hold                                         # or notify (the default)
  cooldown: 24h                                         # least time between two trip notices of one rule
```

At least one rule is required. A run counts when it is a top-level
production or external data run of the playbook created on this machine:
`succeeded` counts as a success, `failed` as a failure, and so does an
abort by the engine or the supervisor (a `deadline_exceeded` end, a quota,
a budget). A person's stop and a `superseded:` end (the concurrency key)
never count, and neither does a child run, an eval run or a start refused
in preparation before its provenance was journaled (a profile that does
not resolve): nothing says in which scope it ran, and a routine whose
starts keep failing that early has no success, so `overdue` trips. Runs
`apb runs prune` removed are counted from their archived summaries, so a
prune never makes a routine look new.

The first evaluation counts every run there is: a new routine's third
failed run trips `consecutive_failures: 3` when it ends. `overdue` gives a
new routine its grace from the first evaluation (or from the last clear);
afterwards it measures from the newest success's end.

When is it evaluated: after every terminal event of a top-level run,
whoever wrote it; by `apb health check`; by `apb resume --all`; and by the
dashboard every 10 minutes, so an `overdue` routine trips even when
nothing runs. Which playbooks a machine watches is `health.playbooks` in
`policy.yaml` (absent: every playbook with a block; an empty list: none; a
project file narrows it), so a laptop that holds the checkout but no timer
stays quiet.

A trip and a recovery each send one notice through the machine's notify
target (the `health` transition, docs/NOTIFY.md). The notice is recorded
before it leaves, claimed by one sender, and settled once: `sent`,
`failed` (tried again, at most three times), or `unknown` (a timeout or a
server error: never sent again, because it may have arrived). A recovery
is sent only for a trip whose notice was sent. `cooldown` spans a
recovery: a rule that trips again within it sends no new trip notice until
the cooldown since the last delivered one is over. `apb health mute <id>
--until 2h` sends nothing until then; a rule still tripped when the mute
ends sends its notice then. A clear, a mute and an unmute each retire the
notices not sent yet, and a send already in flight then changes no rule
state.

`on_trip: hold` refuses every start of the playbook (`playbook_on_hold`)
at every launch surface until a person runs `apb health clear <id>`; a
trial still runs, and a repeated start key still answers its run. The
clear drops the hold and every trip, and starts the count and `overdue`
over. `apb health check` exits 3 while a playbook is on hold, so an
outside scheduler can stop there.

The state lives in `.apb/health/<scope>/<id>.json`, signed with the
installation key. A file that does not verify reads as held (`apb doctor`
names it); `apb health clear` moves it aside and starts fresh.

`apb health` lists the state, `apb doctor` has a `health` line, the
dashboard's playbook list shows `on hold` or `tripped`, MCP
`playbook_catalog` and `playbook_stats` carry `health`, and `apb stats`
prints a `health:` line for every watched playbook that is not `ok`.

| Code | Severity | Meaning |
| --- | --- | --- |
| V212 | error | `health` sets no rule, `consecutive_failures` is outside 1 to 100, `failure_rate.at_least` outside (0, 1], `window` outside 2 to 200, `min_runs` outside 1 to `window`, or `overdue` or `cooldown` is not a duration, under 10 minutes or over 90 days |

## goal (target and criteria)

Optional. The goal this playbook exists to reach, in the owner's words, plus
verifiable criteria. When present, the validator (V41) requires a non-empty
statement, at least one criterion, and a description on every criterion.

Two more codes cover connectors that receive inbound events. A node that
grants `inbox` functions of a connector whose manifest carries no `webhook`
block is validator error **V42**: nothing can ever be delivered to that
inbox, so the node would poll an empty store forever. A node that grants
`inbox` functions on an account that does not define the account fields the
connector's webhook block references is validator error **V43**: a delivery
to that account could not be verified and would be rejected at the door.
Both checks are skipped when the tool running them cannot see the installed
connectors, so a machine that has not installed the connector yet still
validates its playbooks.

- `statement` (string): the goal in plain words, e.g. "the invoice is
  recorded in the tracking sheet and sent for approval".
- `criteria` (list): each `{ description, check? }`.
  - `check: { type: manual }` (default when omitted): a person confirms the
    criterion. The engine never checks it; every run surface lists it as an
    item to confirm.
  - `check: { type: marker, marker: <string> }`: the literal string must
    appear in the finish answer or in the latest output of any node.
  - `check: { type: script, path: scripts/<file> }`: a script under the
    version's `scripts/` (covered by the trust digest like every script) runs
    with `sh` in the run's working tree, with `APB_RUN_ID` and `APB_RUN_DIR`
    set; exit 0 passes. It may run for up to 10 minutes. It runs from the
    run directory's copy of `scripts/`, and only while that copy still
    matches the digest the run pinned at start: when an earlier node changed
    it, every `script` criterion is `error` (so `enforce` fails the run)
    instead of running an edited check.
  - `check: { type: list, node: <id> }`: the latest visit of a list node
    (`list:`) processed every item and none needs a look. It counts the
    engine's own item states, so "every row was handled" no longer rests on
    an agent's tally. Before the finish, run surfaces show where the list
    stands ("list `send`: 12 of 43 processed, 11 passed, 1 needs a look").
    Naming a node without `list:` is validator error **V95**.
- `enforce` (bool, default `false`): a failed `script`, `marker` or `list`
  criterion fails a run that would otherwise succeed, with a `run_error`
  naming the criterion. Without it the results are only reported. V41 warns when
  `enforce` is set and every criterion is manual, because nothing could fail.

When the checks run: when the run reaches a finish node, after every node
before it has run and after the finish answer is composed, just before the
finish node's `node_finished`. Every criterion journals one `goal_checked`
event (`index`, `description`, `check`, `status`: `passed`, `failed`,
`manual` or `error` when the check could not run, and a `detail`). A run that
ends before a finish node (a failure no route handles, a stop) checks
nothing. Because the checks run after cleanup-style nodes (a node that
deletes a scratch worktree or resets a branch), write criteria against
persistent outcomes: a pushed branch, a file in the repository, a passing
test suite, a published release, not scratch state a later node removes.

`run_status`, `run_report`, `apb runs <id>` and the dashboard run page show
the goal with each criterion's result (`pending` until the run is checked).

The goal is the contract of the run: agents and supervisors may adapt the
process, but must never weaken or rewrite the criteria; only a person may
change them.

## known_problems (what earlier runs met with the tools)

Optional. Every run adds the trouble it met with its tools to the
playbook's store: findings about a tool (above), and connector calls of one
function that failed alike at least twice in the run. With the block, the
problems that recur are shown to later runs' agents, in a trailing
`## known problems` section of the attempt prompt, as facts to check
(docs/KNOWN-PROBLEMS.md has the full reference):

```yaml
known_problems:
  show: significant   # significant (default) | confirmed (a person's only) | off
  min_runs: 2         # 1 to 20 distinct runs make a problem significant
  max_shown: 5        # 1 to 10 per attempt prompt
```

- A problem about a connector function is shown only to the agent nodes
  that bind that connector, one about a skill only to the nodes whose
  profile carries it, one about a node to that node (none of them matching:
  it is not shown); the rest go to every agent node.
- An agent's symptom or workaround text is shown only once that exact
  wording recurs in `min_runs` runs (or a person confirmed it).
- With the block, the attempt's status-file paragraph also asks for
  `tool_problem` findings with a `workaround`.
- A problem whose source (the connector function, the skill, the file, the
  node's prompt) changed is rechecked before it is shown again; it closes
  only on a quote of the new source that shows the fix, and a person
  decides with `apb problems` or the dashboard's Problems panel.
- Without the block nothing is shown or journaled: prompts stay as they
  were. V108 refuses a malformed block, V109 warns when there is no
  `agent_task` node to show anything to.

## quality (run quality)

A run that succeeded can still have gone badly. The `quality:` block names
what a good run looks like, so every run is graded and versions compare
on more than success (docs/QUALITY.md has the full reference):

```yaml
quality:
  task_type: "{{params.kind}}"   # optional, params only: runs compare within one type
  grade_on_finish: rules         # the default; off leaves grading to apb grade
  builtins:
    scope: { off: "the task is to reorganize the whole repository" }
  criteria:                      # at most 3 of the playbook's own
    - id: first-error
      subject: { node: triage }  # or run
      evidence: presence         # presence | absence | both
      reads: [outputs, transcripts]
      levels:
        good: "likely_cause cites the first error in the log"
        partial: "likely_cause names the step but cites a follow-up error"
        poor: "likely_cause names an error the log does not show"
```

- The built-ins (`outcome`, `loops`, `scope`, `consent`, `skill_use`) are
  graded by rules as every run ends, from the journal and the transcripts,
  without a model. They grade a mail or CRM run as well as a code run:
  irreversible connector calls without consent and repeated failing calls
  come from the journal.
- The playbook's own criteria are graded by a host agent when a person asks
  (MCP `run_grade_start`, `run_grade_read`, `run_grade_submit`), citing the
  records it read in full. A grade keeps references, counts and one short
  redacted `why`, never the source text it read. A run takes one host
  grade until a person reopens it (`apb grade <run> --reopen`).
- Or by the project's decision model (`apb grade <run> --model`, MCP
  `run_grade { grader: model }`), only when `decisions.yaml` turns
  `uses.grade` on; `criteria_grader: model` makes a candidate comparison
  expect those grades instead of a host's (V110 refuses an unknown value,
  V111 warns when there are no criteria of the playbook's own).
- Write each level as something checkable against a record. Editing a
  criterion starts a new comparison history (its digest changes).
- `apb grade <run>` grades a run by rules (`--model` by the decision
  model), `apb grade --backfill <id>` grades earlier runs, `apb candidate
  <id>` shows and decides a candidate.

## baseline_check (before and after)

Optional, report-only by default. A goal says what the run is for; a
baseline says what the world looked like before the run touched it and what
it looks like at the end, read by the engine itself rather than by an agent.
Each check reads one source twice: once before the first node that can act,
and once at the finish node, then compares every observation under its
rule.

```yaml
baseline_check:
  enforce: false            # default: report only
  checks:
    - id: unowned           # [a-z0-9_], at most 40
      description: Open deals without an owner
      timeout_seconds: 300  # default 300, at most 1800
      connector:            # exactly one source: connector | script | project_checks
        name: twenty
        account: default
        function: list_opportunities   # must be read_only, not an inbox function
        args: { filter: "ownerId[is]:NULL,stage[in]:[{{params.open_stages}}]", limit: 1 }
      observe:
        - { id: count, type: number, path: totalCount, expect: { equals: 0 } }
```

**When the snapshots are taken.** "A node that can act" is one that takes
the working-tree lock (`agent_task`, `script`, a sub-playbook, a finish
with a prompt), binds a connector, or declares any effect other than
`fs_read`: a human gate or a judge before it does not count. The before
snapshot is journaled once (`baseline_observed`, `phase: before`) and never
taken again: a pause, a quota pause, `apb resume` and a resume from a node
reuse it. A run continued from another (`continued_from`) inherits its
predecessor's before snapshot. A check with no before snapshot when a node
that can act has already started (a playbook patched mid-run, a journal from
an older apb) is journaled `missed`, and its comparisons are unknown. The
after snapshot and one `baseline_compared` per observation are journaled at
the finish, after the finish answer and before the goal criteria; a run that
ends before a finish node has no after snapshot, and the outcome says so. A
run whose nodes never act takes its before snapshot at the finish, right
before the after one. A resume that re-runs nodes that can act takes a new
after snapshot, and a resume after a crash between two `baseline_compared`
events journals the missing ones before judging the whole set. An abort or
a `--now` pause interrupts either snapshot like any node work: nothing of
it is journaled, and the resume takes it again. A finish answer composed
before an interrupted after snapshot is kept: the resume continues at the
snapshot and the answer agent does not run again, unless the run moved on
meanwhile (a node re-ran, a supervisor directive or patch, a resume that
names its start node). A supervisor patch may not
change `baseline_check` once a node that can act has started.

**Sources.**

- `connector`: one call of one function, through the run's own connector
  grant for the reserved site `@baseline` (no node needs to bind it). The
  function must be `read_only` and not an inbox function, and `args` may
  template only `{{params.*}}`, so both snapshots ask the same question. The
  observations are read from the response body. The read is unknown when
  the call fails, its response was not read whole, or `complete_when` (a
  path and the value it must hold; connector sources only) does not hold.
  Numbers compare as numbers there, and a templated value (rendered as
  text) holds a number or a bool written the same way. Use `complete_when`
  only with a condition the page you ask for can meet: with `limit: 1`, a
  `pageInfo.hasNextPage` is true whenever more than one record matches,
  while a `totalCount` does not depend on the page size. The call is
  bounded by the smaller of the check's `timeout_seconds` and the
  function's own `timeout_sec`.
- `script: scripts/<file>`: a script under the version's `scripts/`, pinned
  by the run's script digest like a goal script, run with `sh` in the run's
  working tree with `APB_RUN_ID`, `APB_RUN_DIR` and `APB_BASELINE_PHASE`
  (`before` or `after`). Its last non-empty stdout line is one JSON object
  the observations read from; `"complete": false` in it, a non-zero exit, a
  timeout, more than 1 MiB of output, or any change to the git working tree
  makes the read unknown. The working tree must be a git work tree with at
  least one commit: one that cannot be checked (not a git repository, or
  git failed) reads unknown with "the working tree could not be checked".
- Scripts and project commands never see a connector secret: every env var
  an installed connector references is removed from their environment, as
  from every agent and script node.
- `project_checks: { only: [test, lint, typecheck, check] }`: the project's
  own commands, found without running anything: `package.json` scripts with
  the package manager its lockfile names (`bun`, `pnpm`, `yarn`, otherwise
  `npm`), `cargo check` and `cargo test --no-fail-fast` for a
  `Cargo.toml`, and recipes named `test` or `check` in a make file
  (`GNUmakefile`, `makefile`, `Makefile`, the first that exists, as make
  reads them) or a `justfile`. `only` narrows the kinds; omit it for all.
  The commands are discovered once, at before, and the after snapshot runs
  exactly those. Its observations are fixed (no `observe`): per command its
  status and, for `cargo test`, the failing tests, each named by its test
  binary (a doctest without its line number); the list is read only when
  every test binary printed its result, and more than 500 failing tests
  read unknown. The rule is "no new failures": a command that passed must
  still pass; one that failed may fail only on tests that already failed.
  With `junit: "<glob>"`, the failing tests of every `test` command other
  than `cargo test` come from the JUnit XML reports the glob matches that
  the command wrote (a `<testcase>` with a `<failure>` or `<error>`
  directly inside it; `<skipped>` is not a failure). Each failing test is
  compared by its report's path, its classname, its name and its
  occurrence, kept apart (the observation's items are the JSON arrays
  `[report, classname, name, occurrence]`), never by a joined text; the
  comparison's detail shows it as `<report>: <classname>::<name>`. apb reads
  a list only from a report it understood completely, and anything else
  reads unknown with the reason, never a partial list: the report must be
  UTF-8 (a UTF-8 byte order mark is fine; UTF-16, or an XML declaration
  naming another encoding, is not), have one root element with every
  element closed in order, attribute values in single or double quotes,
  only the five XML entities and valid character references, no DOCTYPE
  or entity declaration, and nothing after the root but whitespace,
  comments and processing instructions. A report a runner stopped writing
  halfway therefore reads unknown. Each failing test is one list item held
  to the rules of every observed list item: an item longer than 256
  characters, or a name with a control or invisible format character,
  makes the list unknown; a name is never cut. The walk
  for a pattern examines every path the glob can match or reads unknown:
  more than 10000 entries, more than 64 reports, a match that could lie
  more than 8 directories below the glob's literal directory, a name that
  is not UTF-8, or a link where a report could lie (links are never
  followed). A report counts only when the command wrote it
  (absent before it ran, or with another length, content digest or
  modification time than before), so keep the reports in a git-ignored
  place: a project check must leave the tree as it found it, and a report
  in a tracked place reads unknown like any tree change.
  A command that fails while the reports it wrote name no failing test
  (a coverage threshold, a lint step inside the test script, a suite that
  crashed before its report) reads unknown, never "no failing test". A
  suite that crashes without a report beside other suites whose reports do
  name failing tests cannot be told apart from those failures: the list
  then holds only the failures the reports name. A command that passes
  while a report names a failing test (a retried flaky test) keeps that
  list; it decides nothing, since a command that passes meets the rule. The glob is
  relative to the run's tree; `*` and `?` stay inside one directory, `**`
  crosses directories, and a character class `[...]` may match `/` (a
  negated one such as `[!x]` does), so a glob with one is searched to
  every depth like `**`. It must start with a literal directory (V320). Reports are read only in a run that holds its
  working tree; in a run started with `--allow-shared-workdir`, or one
  with no node that takes the tree, the failing tests read unknown. A run
  started with `--allow-shared-workdir` beside a run that holds the tree
  can still write reports there. Without `junit`, a runner other than
  `cargo test`, one that fails on both sides, reads unknown. The commands
  run under the same tree rule as a script: a
  command that writes into the tree (an untracked lockfile, a build output
  that is not ignored) or a tree that cannot be checked reads unknown.
  What a command is compared against is its definition only: the
  `scripts.<kind>` entry of `package.json` with its `pre<kind>` and
  `post<kind>` scripts, every make or just rule that names the recipe with
  its body, and the `Cargo.toml` without its dependency tables (targets,
  auto-discovery flags, features and workspace members decide which tests
  run). A definition that changed between the snapshots, or a manifest
  that is gone, reads unknown; a dependency bump in the same manifest does
  not change it. A definition is not followed into what it calls: another
  script it runs (`npm run lint && jest`), a make prerequisite's recipe, a
  make variable set elsewhere in the file and a workspace member's own
  `Cargo.toml` are not compared, so keep the checked command
  self-contained when that matters.

**Observations.** Each has an `id`, a `type`, a dotted `path` into the read
document (`data.items[].id` maps over an array) and exactly one rule in
`expect`:

- `number`: `equals`, `at_most` or `at_least: <n>`, or `change: decrease |
  increase | no_increase | no_decrease | unchanged`. `count: true` reads the
  length of the array at the path.
- `list`: `change: no_new | shrink | unchanged`, `empty: true`, or
  `contains: <value>` (a string, number or bool that must be one of the
  after items; it regressed when the before list held it and the after
  list does not).
- `field` (a string, bool or number): `equals: <value>` or `change:
  unchanged`.

A path with `[]` reads a list, so it fits only a `list` or a `count: true`
number. A missing key, a type mismatch, a number that is not finite, a list
of more than 500 items, an item or a field text longer than 256
characters, or text with a control or invisible format character reads
unknown, never zero, empty or truncated. A list is a set: an item that
appears twice counts once, and an integer item keeps its exact digits.

**Verdicts.** Each comparison is `met`, `not_met` or `unknown` (either side
unknown, no before snapshot, or the check's input changed between the two
snapshots: other rendered args, an edited script, an edited test
definition). `regressed` marks an after value strictly worse than the
before one in the rule's direction. With `enforce: true` anything but `met`
fails a run that would otherwise succeed, with a `run_error` naming the
check and the observation; without it the results are reported only.

**What it is not.** A baseline shows the change; it never says whether the
goal was reached. The run outcome reports "goal reached" from the goal
criteria only, so give a playbook with a baseline a goal with checked
criteria (V66 warns otherwise).

Two worked examples ship in `examples/playbooks/`:

- `crm-cleanup.yaml`: the connector check above. A run that assigns 17 of
  37 owners before a network error reports `unowned/count: 37 -> 20, equals
  0: not met`, with the CRM's own counts, while the marker criteria still
  say what the agents reported.
- `dependency-security-fix.yaml`: `project_checks: { only: [test] }` under
  `enforce: true`. Two tests that failed before the fix may still fail; a
  third failing test fails the run and is named.

Validator codes: **V62** (structure: no checks, a duplicate or malformed id,
not exactly one source, `observe` missing for a connector or script source
or present for `project_checks`, `complete_when` on a source other than a
connector, an unknown `only` kind, `timeout_seconds` out of range), **V63**
(source safety: a script outside `scripts/`, and with the installed
connectors known a function that writes, is an inbox function or is not
declared; a malformed connector or function name is V23, as for a node),
**V64** (a rule that does not fit the observation type, not exactly one
rule, a non-finite number, a malformed path, a `[]` path on anything but a
list or a count, `count` on a non-number), **V65** (connector args or
`complete_when` templating anything but a declared `params.<name>`), **V66** (warning: a baseline without a goal, or with only
manual criteria), **V67** (warning: a script or `project_checks` source while
`worktree` reads a node output, so the two snapshots would run in different
trees), **V68** (a node id that starts with `@`: those ids, `@baseline` and
`@notify`, are reserved for the engine). **V320** (a `project_checks.junit` that is empty, over 256 characters,
absolute, holds a `\`, leaves the tree, has an empty or `.` component or
a wildcard in its first component, is not a glob, or sits beside an `only`
without `test`).

`run_status`, `run_report`, `apb runs <id>` and the dashboard run page show
each check and observation with both values and the verdict; `apb stats`
counts each observation's results across runs.

<!-- 0.24.0 eval suites -->
## follow_up (read once after the run ended)

Optional. A baseline says what the world looked like before and after; a
follow-up says whether the run held up later: a deploy healthy an hour
after the run, a customer reply within three days, a CRM deal moved to
`won` days later. One check in the baseline check's shape, read once
`after` the run's successful end by a detached reader, and journaled as
one `follow_up_observed` event.

```yaml
follow_up:
  after: 3d             # 1m to 30d: how long after the successful end
  grace: 2d             # optional, default 24h, at most 7d: how late a read may still be taken
  check:                # one check in the baseline check's shape
    id: deal_won
    description: the deal moved to won
    connector: { name: crm, account: default, function: get_deal, args: { id: "{{params.deal_id}}" } }
    observe:
      - { id: stage, type: field, path: deal.stage, expect: { equals: won } }
```

**When it is read.** A run ends successfully and a detached waker reads
the check at `run_finished` + `after`. `apb resume --all` reads due
follow-ups when the machine was off, and re-arms the ones still ahead. A
read later than `grace` past its time is journaled `missed` without
reading the source. A failed, aborted or resumed-and-unfinished run has
no follow-up, and a run has at most one.

**What it shows.** The verdict is `met` when every observation met its
rule, `not_met` when any did not, `unknown` when a source could not be
read. The run outcome shows a pending follow-up with its due time and an
observed one with its verdict and results; `not_met` marks the run as
needing a look. `apb stats` counts met, not met, unknown, missed and
pending per version, and an opt-in `follow_up` notification transition
(not in the default subscription) sends one notice for the observation.

**Rules and sources.** The check reads a connector or a script; the
connector is granted under the engine site `@follow_up`. Absolute rules
only: `equals`, `at_most`, `at_least`, `empty`, `contains`; a `change`
rule is V186 (a follow-up has no before value). `project_checks` is V185
(the project's own tests days later measure the commits made since, not
this run). `after` outside 1 minute to 30 days is V183, `grace` outside
1 minute to 7 days is V184.

**Older versions of apb.** An apb older than this change drops the block
on load and arms nothing: the run still works, the follow-up just never
fires. The run's snapshot still holds the block, so a later apb's `apb
resume --all` reads the follow-up (within `grace`) or journals it
`missed`. A follow-up is guaranteed only when this apb (or a later one)
drives the run's end or runs `apb resume --all`. An older apb refuses to
resume or continue a run whose journal already has a
`follow_up_observed`.

## Eval cases (evals/)

A playbook can carry an eval suite under `.apb/playbooks/<id>/evals/`: one
YAML case per file, with a fixture (a directory under `evals/fixtures/` or a
ref of the repository), an instruction, and checks over the finished run
(outcome, the goal criteria above, the visited route, node outputs, files in
the tree, journal events, and case scripts under `evals/scripts/`).
`apb eval <id>` runs each case as a run in a disposable repository, repeats
it on request, stores the pass counts per configuration (playbook digest,
profile bundles, resolved models) and compares them with the previous
result. Write goal criteria against persistent outcomes and the suite gets
them for free: `checks.goal: required` is the default.

Evals never run a playbook with `irreversible` effects, a shipping step or
a sub-playbook; such a suite is V81 and `apb eval` refuses it. A playbook
that binds connectors runs only against connector doubles: a case's
`connectors:` block gives recorded answers per connector function, every
call of the run is answered from them (or refused `double_unmatched`) and
never reaches the service, and `checks.connector_calls` asserts the calls
the run made, by count and by their input arguments. The doubles must
cover every function of every binding site (V280; a malformed call
assertion is V281); a case without them is V81. A declared `irreversible`
effect stays refused, doubles or not. See "Connector doubles" in
`docs/EVALS.md`.
Keep the cases small (the fixture of the repository's own
`branch-quality-review` suite is a twenty-line crate), tag a quick subset,
and set `limits` and `budget` in `suite.yaml`: every repetition is a paid
agent run. The format, the checks and the storage are in `docs/EVALS.md`.

List nodes (`list:`) run in evals like any other node; a `connector`
item check is a connector binding site (`<node>#check`) and needs its
doubles like every other one. To assert the counts, give the playbook a `type:
list` goal criterion: `checks.goal: required` then needs every item
processed with none left for a look, and an `events` check may name
`list_started`, `list_batch_started` and `list_item_settled`.
<!-- end 0.24.0 eval suites -->

## Secrets

Never put secret values in a playbook or in a capture synopsis. Reference them
by env or config key name, or a `secret: true` param (see "Secret params").
Concrete secret-looking values are rejected at capture and should never be
committed to a definition.

## Starting from a template

The example playbooks apb ships are templates: every one installs as a draft
in your project, or in the global scope, with its eval scenarios:

```sh
apb templates list
apb templates show <id>
apb templates install <id> [--scope project|global] [--as <other id>]
```

The dashboard's Templates page installs the same way. A template installs as
a draft apb approves nothing for: run a trial, or approve it before a normal
start. The install answer carries the fit report of the new draft and names
what it still needs (a connector account, a profile); the next commands it
prints are `apb adopt <id> --scope <scope>` and `apb run <id> --scope
<scope>`.

## Sharing a playbook

`apb export <id> --out file.json` writes one version as a bundle: the YAML
(in the form a save writes it, so a hand-edited version loses its comments
and formatting here, as on any save), the editor layout, the scripts, and an
`origin` block (the exporter's digest of the version, its scope, the apb
version and the export time). The digest in `origin` is the one an import
of the bundle under the same id and version computes. Nothing in `origin`
is trusted by the importer; it only tells where the file says it came
from.

`apb import file.json` always prints a preview first: whether the playbook is
new or the bundle equals the current version, the definition diff against the
current version (nodes added, removed and changed, edges added and removed),
the scripts it adds, removes and changes, the validation errors that would
refuse it, and the bundle digest. `--preview` stops there. A bundle equal to
the current version (naming no other version) writes nothing: apb prints
"nothing to import" and exits 0, with or without a terminal. A bundle the
import would refuse (validation errors, or a version that already exists
with other content) stops after the preview with exit 2, before anyone is
asked to accept it. Otherwise, to import, accept that exact file: on a
terminal apb asks y/N; without a terminal pass `--accept <bundle digest>`
from the preview.

Behaviour change: without a terminal and without `--accept`, `apb import`
now exits 3 and writes nothing (it used to import at once), except for the
unchanged and refused cases above. A wrong `--accept` is refused with
exit 2.

The version an import writes records where it came from (`created_by:
import`, the bundle digest, the file's base name, the declared id and
version, the scripts by sha256 and the final trust digest); the dashboard's
version history shows "imported from <file>". A version imported with
scripts carries code nobody on this machine wrote, so it runs only after a
person's approval that names its exact digest, for the playbook and every
sub-playbook, given at an interactive terminal outside a run step:

```sh
apb trust approve <id> --version <version> --digest <digest>
```

The command lists the scripts and the digest and asks the person to type
the playbook's id; only then is the approval recorded, as the person's.
Without a digest the approval is refused and prints the digest and the
scripts as they are now; an acknowledge at start does not stand in for it
(refusal `imported_scripts_require_approval`), and a script changed after the
approval needs a new one. The rule holds for every way a version runs: a trial
(`playbook_trial`) and a sub-playbook child are refused the same way. It
follows the scripts too: a version saved or patched on top of an imported
version nobody approved yet keeps the import record, so it needs the same
approval by digest. Once an imported version is approved, a save that
carries its scripts unchanged is trusted like any save. The dashboard marks
a waiting version "awaiting approval".

An agent does not approve such scripts: MCP `playbook_approve`, and `apb
trust approve` without an interactive terminal, are refused
`script_approval_needs_a_person` with the digest, the scripts and the command
above, which the agent shows the person. The dashboard does not approve
scripts either; it shows the same command. A machine that runs agents with
full autonomy can let them approve such scripts in its `policy.yaml`
(`trust.agent_script_approval: allow`, docs/GUARDRAILS.md "Who approves
scripts"); an agent then approves by naming the digest, and the approval is
recorded as the agent's (`agent_generated`), never as a person's. A run step
never approves, whatever the setting, and an agent whose config dir is
redirected away from the default one is held to the default one's
`policy.yaml` too. An approval recorded before this rule, by anyone, keeps
its effect. A version whose provenance sidecar does not read, or names an
import without its record, waits for the same approval, and a save on top
of it is refused until a person approves it.

### Updating a playbook, in the project or the global store

An existing playbook gets a new version with MCP `playbook_update` or `apb
update <id> <file>`, in the store its `scope` names: the project's by
default, the global store's with `scope: "global"` (`--scope global`). A
global playbook is updated where it lives, with the global launch floor
and the rules of a global playbook (V14); `apb make-global` stays the way
a project playbook becomes global and still refuses an id the global store
holds. A playbook that ships with apb (id `apb-...`) is not updated: save a
copy under your own id instead.

An update keeps the base version's scripts unless it changes them:

- `playbook_update` takes `scripts`, files written over the base's scripts
  (`{ path, content, executable }`, `content` the file's text, a path
  relative to the version's `scripts/`: the entry `check.sh` is the file a
  node runs as `scripts/check.sh`), and `remove_scripts`, paths of the
  base's scripts to delete; every other script of the base, a binary one
  included, is carried as it is. Read the scripts first with `playbook_get`
  `detail: full`.
- `apb update --scripts-dir <dir>` gives the whole new tree instead: the
  regular files under the directory, an empty directory removing every
  script.

Every path rule and limit of an import is checked before anything is
written. A resulting tree equal to the base's is an ordinary save; an empty
one is a save without scripts, approved like any save. A changed tree is
written by the import path, from a bundle apb assembles from the update:
the version records that bundle's import (`imported.update` names the
channel the update came through, `mcp`, `terminal` or `cli_unattended`, and
the version it was written on; a channel, not a person, so it carries no
trust meaning), and it runs only after an
approval of its exact digest, whoever made the update, under the rule of an
imported version above: a person's, unless the machine lets agents approve
scripts. The reply of `playbook_update` then carries `approval:
digest_required`, the `digest`, the `scripts`, the person's `command` and
an `instruction`: an agent shows the scripts and the command to the
person, and approves with `playbook_approve` (`id`, `version`, `scope`,
`digest`) only where the instruction says the machine allows it, after the
person agreed. `apb update` prints the scripts and the one command a person
runs at an interactive terminal after reviewing them:

```sh
apb trust approve <id> --scope global --version <version> --digest <digest>
```

(without `--scope global` for a project playbook). Until that approval
every start, trial and child of the version is refused
`imported_scripts_require_approval`, and a YAML-only update on top of it
keeps the record. While a global update waits, the catalog prefers an
active, approved project copy of the same id. A global update is undone by
pointing `current` back: `apb version use <id> <version> --scope global`.
The dashboard's page of a global playbook lists its versions with their
origin and the approval each waits for.

An update writes on the `current` it read. When another write moved
`current` in between, the update keeps its version, not current and not
approved, and answers a conflict naming it (`error: conflict` with
`version` over MCP; `apb update` prints it and exits 2): read the
playbook again and update on the new `current`. `apb update` and `apb
trust approve` are refused inside a run step.

## Making a playbook global

A project playbook that every project could use is made global in one
command:

```sh
apb make-global <id> --dry-run
apb make-global <id> --variant trash|retire|keep [--move-profiles]
```

(MCP: `playbook_make_global`). It copies the playbook with every version to
the global store; digests depend on content only, so the copy keeps its
trust. The project's remembered input moves to the global scope (with
`keep` it is copied, since the project copy keeps running here). The
`variant` decides what happens to the project copy: `trash` moves it to the
project trash (restorable), `retire` keeps it retired so the global one wins
here, `keep` leaves both: while both are active and trusted the catalog
marks the pair ambiguous until one is retired, otherwise the global one
shadows the project copy. A step that fails undoes the earlier ones (the
global copy, the copied profiles, the memory), so a retry starts from the
same state.

The dry run lists what stops it (a global playbook with the same id, a
candidate version on trial, a version that fails validation as a global
playbook, an `auto` profile only this project has: pass `--move-profiles` to
copy it, unless it uses project skills, an `auto` sub-playbook only this
project has) and what to know (an explicit `scope: project` sub-playbook
resolves per project, connector accounts this project configures, a global
profile of the same name that differs, other projects on this machine with
their own playbook of this id, which are reported and never changed; a
global profile counts as different when its own files or the content of a
skill it uses differ). Once applied, the answer ends with the global
playbook's fit report for this project (none, with a warning, when it
cannot be built); a dry run and a blocked run answer with the plan only.

A global playbook is started in any project with `apb run <id> --scope
global` (also with `--detach`); `--supervise` is refused for it. What the
start remembers is kept for the global playbook, not for the project one:
`apb memory show <id> --scope global` shows it.

## Recurring review findings go into project memory

A review node (an agent review, a judge, a `human_review` gate) that keeps
flagging the same kind of problem is telling you the implementing agent lacks
a rule. After a finding shows up for the second time across runs, write it
down where every later agent reads it: the project's memory file
(`CLAUDE.md`, `AGENTS.md`) or a skill the implementing profile loads. Keep
the rule short and concrete (what to do, where, why), not the whole review.

Make it a step of the playbook rather than a chore someone remembers: a
`docs` agent_task after the review that reads `{{nodes.review.output}}`,
compares the findings with the memory file and adds a rule only for a
finding it has seen before (for example because the same rule was already
proposed in an earlier run's review, or the file carries a "seen once" note
the node maintains). Put the memory file under `protect` on the
implementing node if that node must not edit its own rules, and gate the
docs node with `human_review` when rules need an owner's approval. A rule
in memory advises; if it must always hold, add a deterministic check behind
it (a `success_check` script, a `goal` criterion, `protect`; see
GUARDRAILS.md).

## Retrospective node (learning across runs)

A run that succeeds slowly or wastefully raises nothing, so nothing improves
by itself. A final `retro` node hands the next runs what this one learned:

```yaml
nodes:
  # ... the playbook's own steps ...
  - id: retro
    type: agent_task
    profile: reviewer
    prompt: |
      Review this run of the playbook and write retro.md.

      {{run.retro}}

      Read the run's artefacts as well (the files the nodes wrote, the
      attempt transcripts under .apb/runs/{{run.id}}/attempts/). Write each
      finding as: what happened, the evidence (node ids, durations, attempt
      numbers, file paths), and the target to change (a node prompt, a
      profile, a script, an expected_duration). Only findings the next run
      can act on; no general advice.
  - { id: done, type: finish, outcome: success }
edges:
  # ... -> retro -> done
  - { from: retro, to: done }
```

- `{{run.retro}}` gives the node the numbers, so it does not re-derive them
  from the journal: which node was slow against its `expected_duration` and
  against the median of the last runs of the version, which ones retried or
  fell back, what each attempt cost and which model actually ran it (in host
  mode, the model the host reported on submission).
- Keep `retro` the last node before `finish`, so every other node has
  finished when its prompt renders. Its `expected_duration` should be short;
  it reads, it does not redo the work.
- `retro.md` changes nothing on its own. A supervisor (`supervise: "self"`)
  reads it, or calls `run_retro_context` for the same numbers as data, and
  turns the findings it accepts into a forward patch for the next runs with
  `supervisor_patch_playbook` and `scope: next_runs` (see MCP.md). Findings
  about the project's own files (skills, scripts, libraries) belong to the
  project: a later step or a person changes them.
- Gate the node with `human_review` after it when an owner should see the
  findings before anything is patched.

## Starting a run from a run step

A step may start another playbook (`apb run <id>` in a script or an
agent's shell, MCP `playbook_run` from an agent). The new run records the
run whose step started it (`started_by`: the run, its workspace, the node
and the attempt), and both surfaces show the link: `apb runs <new>` prints
`started by run <id> (node <n>, attempt <k>)` and `apb runs <starter>`
prints `started runs in this project: ...`. The list covers the starter's
own project and the newest 500 runs there; when it may be incomplete it
says so. A run started in another registered project names its starter
and workspace on its own surfaces.

- Chains are bounded: five runs that each started the next from a step is
  the most; a sixth start is refused `start_chain_too_deep`. A resume is
  never refused for this, and sub-playbook nesting does not count.
- A step of a run that processes external data starts runs that do too
  (`external_data: true` is inherited, and `false` is refused).
- The starter is verified only while the starting step is still open and
  its attempt token matches; a forged `APB_RUN_ID` reads as not verified.

## Linking runs, commits and tracker records

When a playbook works on a tracked item (an issue, a ticket, a task), link
both directions so either end leads to the other:

- **The record id goes into the artifact.** Pass the tracker id as a param
  (`{{params.issue}}`) and have the nodes put it where the work lands: the
  branch name, the commit message, the pull request title or body, the
  report file.
- **The run id and the commits go into the record.** Every agent and script
  node gets `APB_RUN_ID` in its environment (next to `APB_RUN_DIR` and
  `APB_NODE_ID`), and a prompt can place the id itself with `{{run.id}}`.
  End every commit a run makes with the trailer

  ```text
  Apb-Run: <run id>
  ```

  so `git log --grep 'Apb-Run: <run id>'` finds the run's commits and a
  commit leads back to `.apb/runs/<run id>/`. On a git working tree apb
  also records the commits each node made (HEAD before and after the node)
  as an `artifacts_committed` event, and the run report lists them, flagging
  a commit whose trailer is missing or names another run. A final
  node that comments on the tracker record with the run id and those
  commits closes the loop from the record side. "Run provenance" above
  has the details.

Keep the tracker write in one node near the end (after the gates), so a
record is not updated for work that a later gate rejects.

Mark the param that carries the record id `search: true` (see "Search
params" above), and `apb runs --field issue=1234` lists the runs that
worked on it, without reading the journals by hand.

## Language

Machine fields (`id`, canonical `trigger.when` / `avoid_when`) are English.
Display `name`, human `description`, and node prompts may be in any language.
Anything you say to the user about a playbook should be in the language of
their recent chat.
