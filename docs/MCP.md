# APB as an MCP server

APB exposes its capabilities as an MCP server (Model Context Protocol) over stdio:

```
apb mcp
```

The server operates on the current project's root (the directory containing
`.apb/`). Any MCP client that supports the local stdio transport can connect
APB and call its tools: list and read playbooks, start runs, watch status,
resolve review gates.

## Tool surface

The public set is narrow and deliberate. Each tool carries safety annotations
(`readOnlyHint` / `destructiveHint`) that the client uses to build
confirmations.

Important: the annotations are hints (advisory metadata), not authorization
and not enforced control. The server does not enforce them. An MCP client
that ignores them can call a destructive tool, and it will run with the full
privileges of the local `apb` process: filesystem, git, keys. So only connect
APB to trusted clients, and rely on OS/process-level privilege restriction
(a separate user, a sandbox, minimally required access) rather than on the
annotations themselves.

Reads (read-only):

| Tool | What it does |
| --- | --- |
| `playbook_list` | List of the project's playbooks, or of the global store with `scope: "global"`; each entry carries its `scope` |
| `playbook_catalog` | Compact structural catalog (project + global scope): trigger, effects, trust, shadowing; `catalog_revision` for cheap repeat calls; optional `query` for opt-in advisory ranking; `fit: true` adds `fit` to every entry that is not shadowed: `ready`, `compatible`, `setup` (how many setup items), `trusted` and `needs_consent` for a run in this project (`fit_error` when no report could be made). The fit depends on the project, so it stays out of `catalog_revision`, and a call with `fit: true` is always answered in full, never `unchanged` |
| `projects_list` | User's workspace registry: id, name, path, state, and for a git linked worktree its parent project's `parent_workspace_id` |
| `playbook_howto` | Tier 2: authoring detail (pull only when creating/reworking) |
| `playbook_interview` | Tier 2: the interview guide for building a playbook from a user interview (pull only when the user describes a process to automate) |
| `setup_howto` | Tier 2: the installing agent's procedure (`docs/AGENT-SETUP.md`): doctor, setup plan, at most five questions to the user, adapting the defaults by forking them, apply by digest, verification, undo and what still needs the person (pull when installing or configuring apb for a user) |
| `setup_plan` | What `apb setup apply` would do on this machine, the same JSON as `apb setup plan --json`: `schema`, `digest`, `ready`, `refusal`, `actions` (each with `kind`, `target`, `detail`, `reversible`, `undo`, `params`), `warnings`, `manual` (host entries to add by hand, with the exact `snippet`), `needs_person`, `suggestions` (review helpers with `role`, `why`, `check`, `examples`, `found` (on PATH and answering its version check) and `required`, true when one is found here and its review step must run; never installed) and `observed` (agents, subscriptions, default playbooks and skills with their state, role profiles with `independence`, MCP hosts, sandbox, `trackers` for information only; with `project: true` this project's standing block). Writes nothing, so a run step may read it too; applying (refused inside a run step) is the CLI step `apb setup apply --plan <digest>`, never an MCP call |
| `playbook_get` | Playbook definition by id and (optional) version; an id without `scope` is the project's playbook, `scope: "global"` reads the global store, and the answer carries `scope`; `detail` selects `summary` (default: interface only, no node prompt bodies) or `full` (complete authoring payload, with `scripts`: each script of the version with `path`, `sha256`, `bytes`, `executable` and `content`, its text, for a UTF-8 file of at most 1 MiB, else `content_omitted` `binary` or `too_large`); `estimate: true` adds `estimate`, what a run of the version takes and spends, for a global id the estimate of a global start (see Run budget below); a global id carries no `candidate` |
| `playbook_validate` | Validate a playbook, list of issues, including a profile or a script a run would not find (V91, V92); `valid` is false only on an error, and V91 is a warning when only the global store could provide the profile; `scope: "global"` validates the global playbook with the rules of a global one (V14), and the answer carries `scope` |
| `playbook_trash_list` | The project's deleted playbooks, newest first: `name` (the restore handle), `id`, `deleted_at_ms`, `versions`, `current`, and `conflict` (a playbook with that id exists again) |
| `playbook_prepare_run` | Phase 1 of a cross-workspace run: preflight + a signed `plan_token` (executes nothing); the plan lists the parent's and every sub-playbook child's digest and trust, and `estimate` (see Run budget below) |
| `runs_list` | List of runs; `needs_look` (`reasons`: `regression`, `findings`, `warnings`, `unknown_sends`, `list_items`, with the `regressions`, `findings` and `warnings` counts, plus `unknown_sends` and `list_items` when not zero) marks a run with a baseline regression, notes its attempts reported, sends whose outcome is not known or list items that need a look, absent when none (see Run outcome below). Filters: `{ workspace?, playbook?, scope?, fields? }`, `scope` `project` or `global` (the run's `run_provenance.origin`, `project` without one), `fields` `name=value` terms over the params the run's own start definition marks `search: true` (equality, AND, at most 8; `text` compared without case after trimming, `enum` exactly, `int` as a number, `bool` as `true` or `false`). Without a filter the answer is the plain array, unchanged; with one it is `{ runs, not_indexed, withheld }`, each row with `scope` and `search` (`{ state: "indexed", fields: [{ name, state, value? }] }` or `{ state: "not_indexed" }`, a field `state` one of `value`, `too_long`, `withheld`, `absent`, `invalid`, its `value` only in `value`). `not_indexed` counts the runs the playbook and scope filters kept that have no search fields (left out of `runs` when `fields` are given); `withheld` the runs a term left out because that field is withheld or too long. A credential-shaped value, one over 200 characters or one the run redactor would change is never returned or matched. The fields are computed while listing, nothing is stored; HOWTO-authoring "Search params" |
| `run_status` | Current run status (nodes, outputs, `worktree`: the run's working tree, null for the project root). `usage`: token totals over the attempts whose agent CLI reported them (`attempts`, `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`, `cost_usd` only when a CLI reported a cost, whatever its basis, `cost_by_basis`: that sum split into `billed_usd`, `subscription_equivalent_usd` (the list price of work a subscription covers, not billed) and `unknown_basis_usd`, each only when present, `cost_text`: the split in plain words (`$0.0100 billed; $0.0125 subscription equivalent, not billed`), `cost_attempts`, `finished_attempts`: every attempt the run finished, with or without usage, `estimated`: set only for counts apb estimated itself, which none are yet), absent when none did. The numbers are recorded as each agent CLI reports them (apb only moves the cache reads a CLI counts inside its input into the cache fields), so they may not be comparable across agents. `decisions`: decision-model totals (`decisions`, `requests`, `replayed`, `errors`, `cost_usd`, `cost_estimated`, `p50_latency_ms`, `p95_latency_ms`, `by_use` with `requests`, `errors`, `applied`, `shadow_would_change` per use), absent when the run journaled no decision; each decision is a `decision_made` in `run_events` (see `docs/DECISIONS.md`). `unknown_events` and `unknown_events_note`: events of a type this apb does not know (a newer apb wrote them), skipped; absent when there are none. `goal`: the playbook's goal and its criteria results (`statement`, `enforce`, `checked`, `criteria` with `status` `passed`, `failed` or `manual`, and the `passed`/`failed`/`manual` counts), absent when the playbook declares no goal (a goal with a statement only has empty `criteria`); `commits`: per node, the commits it made on a git tree (`node`, `before`, `after`, `commits`, `omitted`), absent when no node committed. `publish`: per publish node, the pinned target and what became of it (`node`, `remote`, `url`, `pin_refusal`, `plan` as in `pending_review.publish`, `awaiting_consent`, `push`: the latest push with `intent`, `state` `pending`, `confirmed`, `not_sent` or `unknown`, the `after`, `branch`, `url`, `remote_before` and `plan_digest` of the plan it carried (possibly an earlier visit's than `plan`), `detail` and `effect_ref`, and `result`: the output the node last finished with), absent for a run without one (see `docs/PUBLISH.md`). `attempt_models`: per attempt, its execution identity (`node`, `item`, `attempt`, `executed_by` `cli`, `host` or `scenario`, `agent`, `requested_model`: the model apb passed to a CLI or the hint of a host attempt, never the model that ran, `reported`: what the host tasks reported, `{ kind: "one", model }`, `mixed`, `partial` or `none`, `host_tasks`, `expected`: the node profile's primary model, `mismatch`, and `step`: the chain position with `entered`, the reason the step before closed, absent when not recorded; see "The model actually used" in `docs/HOST-INTEGRATION.md`), absent before the first attempt; `model_mismatch`: how many attempts differ, absent when none; `hint_follow`: how often a host followed apb's model hints (`hinted`, `followed`, `not_followed`, `not_reported`), absent when no host attempt had one. `output_truncated`: per attempt that lost part of its output (`node`, `attempt`, `truncated` with `stream`, `kept_bytes`, `dropped_bytes_at_least` per cut stream, `transcript_incomplete`), absent when none did (see "Bounded agent output" in `docs/HOWTO-authoring.md`). `inbox_gaps`: per connector inbox read that found unread events retention had already dropped (`node`, `connector`, `account`, `from`, `through`, the inclusive range lost), absent when the run journaled no gap. `baseline`: the playbook's baseline check (`enforce`, per check `id`, `description`, `source`, `before_status`, `before_reason`, `inherited_from`, `after_status` and `observations` with `id`, `rule`, `before`, `after`, `change`, `verdict` `met`, `not_met`, `unknown` or `pending`, `regressed`, `detail`; the `met`, `not_met`, `unknown` and `regressions` counts), absent when the playbook declares none. `notes`: the findings and warnings the attempts reported (`findings` with `node`, `attempt`, `kind`, `location`, `evidence`, `why_not_fixed`; `warnings` with `node`, `attempt`, `subject`, `reason`; `dropped`: malformed entries left out), each kept once per node with its latest attempt, absent when none. `branch_failures`: what a fork's `on_branch_failure` policy did and which `require: all_succeeded` joins refused (`seq`, `kind` `branch_failed`, `branch_cancelled` or `join_refused`, `node`, `detail`), absent when nothing did. `lists`: per list node (`list:`) that started a visit, its counts and at most 50 of its items that need a look, with `items_truncated` when more do (see List nodes below), absent for a run without a list. `run_outputs`: the run outputs the playbook declares, projected from the journal (`final`, `definition` `stored` or `current`, and `outputs` with `name`, `pick`, `state` `value`, `null` or `missing`, `value`, `reason`, `source` naming the node execution and the settlement seq, `values` for `pick: all`, `items` for an `item_field`), absent when the playbook declares none; `run_report` carries it too, and `run_wait` once the run finished (see "Run outputs" in `docs/HOWTO-authoring.md`). `read_only`: per checked attempt of a `read_only` node, its tier (`enforced`: the sandbox bound the tree read-only; `detected`: apb compared the tree after the attempt; `detected_partial`: a limit stopped that comparison short, `partial` names it, so a change past it goes unseen), `entries` and `bytes` the comparison covered, and `violated` when the node changed the tree (`changes` with `path` and `change`, names only and never content, `truncated` for the paths left out, `evidence` the run-relative evidence file); a read-only script gets a row for its one run, clean or not; absent for a run without one (see "Read-only nodes" in `docs/HOWTO-authoring.md`). `unattended`: `true` for a run started unattended (see Unattended runs below), absent otherwise. `limits`: what the run recorded at start about the profiles it resolved (`code`, `detail`; today `same_agent_reviewer`, a reviewer on the main role's agent), absent when none; a later profile rebind does not update it. `pending_tasks` and `execution`: see Host execution mode below. `estimate` and `budget`: see Run budget below. `notify`: see Notifications below. `grades`: the latest grade of each grader (the rules grader first), criterion by level, absent for a run nobody graded (see Run quality below). `known_problems`: what the run showed its agents (`shown`: `id`, `scope`, `symptom`, `workaround`, `nodes`, `basis`) and what it hid (`hidden`: `id`, `reason`), absent for a run whose playbook shows nothing (see Known problems below). `next_actions`, `primary` and `stop`: see Next actions below. `deadline`: the run's deadline (`total_ms`, `elapsed_ms`, `remaining_ms`, `source` `playbook`, `run` or `resume`, `frozen` while a person paused it or it ended, `ends_at` while it runs), absent without one; `run_deadline` beside `next_actions`: when the deadline ends the run (`at` with `at_ms` and `assured`, or `frozen` with `remaining_ms`). `start_key`: the first 12 characters of the MAC of the start key the run was started with (never the key), absent without one. `started_by`: the run step this run was started from (`run_id`, `workspace_id`, `node`, `attempt`, `host_task`, `verified`, `chain`), absent otherwise; `started_runs` (`run_id`, `playbook`, `scope`, `node`, `attempt`): the runs a step of this run started in this project, newest first, at most 50, with `started_runs_truncated: true` when the project holds more runs than the newest 500 the scan reads |
| `run_wait` | Block server-side until a run finishes, needs input or stops, or `timeout_ms` ends; compact answer with `reason`, `next` (the reason of the primary next action), `instruction` (how to act on it, when it says more) and `next_actions` (see Next actions below). A run that ended failed carries `repair` (the failed node, its status and output tail, `fed_by`, the playbook and its scope, the run's params redacted, `patchable` and `why_not`) and `instruction` is the driver's duty to repair it (see "When the run ends failed" in `docs/HOST-INTEGRATION.md`); `run_status` and `run_report` carry `repair` too. Use it instead of polling `run_status`. In host execution mode it also returns `pending_tasks` (see below); `inline_prompt: false` drops each task's inline `prompt` and `role_prompt` (default `true`) for a host whose subagents read `prompt_path` and `role_path`. A run its budget paused carries `budget` and an `instruction` that says to ask the person (see Run budget below). At a publish gate `instruction` says to relay `pending_review.publish` (the exact plan) to the person and to pass its nonce to `review_decide` only after they saw it |
| `run_events` | Run events, optionally from a given seq. An attempt under a profile's `process_env: allowlist` journals `agent_env_applied` (`node`, `attempt`, `agent`, `kept`, `withheld`: the variable names it did not get, sorted, at most 200, `withheld_more`, `absent`: the profile's own `allow` names the operator does not set, `item` for a list item); names only, never values; an attempt whose agent reported tools or MCP servers that differ from what apb handed it (stream transport only) journals `tool_exposure_mismatch` (`node`, `attempt`, `agent`, `missing_tools`, `missing_servers`, `unexpected_servers`, `item`) |
| `run_report` | Short run summary; carries `usage`, `output_truncated`, `decisions`, `goal`, `commits`, `publish`, `inbox_gaps`, `baseline`, `notes` and `unknown_events` like `run_status`, `lists` with the items of every list node, at most 500 per list (see List nodes below), and `outcome`: the human outcome of the run (see Run outcome below), and `notify` (see Notifications below), `route`: what the journal proves about every node and edge of the definitions the run executed (taken, not taken or not established, never a count for not established), judge answers and why each node did not run with its class (`observed`, `inferred`, `unknown`), redacted before anything is clipped and withheld as a string when the run's secrets cannot be resolved, and `next_actions`, `primary` and `stop` like `run_status`. A leftover `format` answers `unknown_format` pointing to `run_report_html` |
| `run_report_html` | Writes the run report as one self-contained page to `runs/<id>/report.html` (replacing the one there) and answers only `{ run_id, path, bytes }`, never the page; give the person the path. Not read-only, so a host asks before it writes; not offered to a supervisor session |
| `run_retro_context` | The retrospective numbers of a run for whoever improves its playbook: `{ run_id, compare_last? }`. Per node (in the order the nodes first started): `duration_ms` (finished executions summed), `expected_s` and `over_expected` (the declared `expected_duration`), `executions`, `reentries`, `retries`, `fallbacks`, `fallback_reasons` (why each chain transition happened, by close reason, `not_recorded` for one an older apb journaled without a reason; docs/STATS.md "Executor report"), `tokens` and `cost_usd` (as the agents or the host reported them), `models` (the models the attempts actually ran on), `host_wait_ms`, `profile` (the manifest binding), `baseline_median_ms`, and `attempts`: per attempt `model` with `model_source` (`cli`: the model apb started the CLI with; `host`: every host task of the attempt reported that same model; `mixed`: they reported different ones; `partial`: some task reported none; `unreported`: no task reported one; only `cli` and `host` name a model, never inferred), `declared_model` (the profile's model or fallback hint a host may ignore), `status`, `duration_ms`, `failure_kind`, `verdict` (the status file: `success`, `failure` or `invalid`), `tokens`, `cost_usd` with its `cost_basis` (`billed`, `subscription_equivalent` or `unknown`), `host_tasks` and `host_wait_ms` (from `host_task_requested` to the host's `host_task_submitted`). Per run: `outcome` (absent while live; the report is as of the last journal line), `execution`, `duration_ms`, `tokens`, `cost_usd`, `cost_by_basis` (per node too, as in `run_status`), `goal` (as in `run_status`) and `baseline`: the last `compare_last` (default 10, at most 100, 0 for none) finished runs of the same playbook version that apb created on this machine (`run_ids` newest first, `success`, `median_duration_ms`, `duration_delta_ms`, `median_tokens`, `median_cost_usd`), absent when there is none; and `interventions`, the run's figures as `playbook_stats` counts them per version (`reviews`, `questions`, `automatic`, `operator`, `supervisor_node`, `supervisor_run`, `engine`, `actor_unknown`, `other`, `total` and `automatic_total`, a total absent when an older apb did not record who decided). A prompt gets the same report as text through `{{run.retro}}` (HOWTO-authoring, "Retrospective node") |
| `run_scenario_capture` | Preview of a finished run captured as a scenario (`{ run_id, name, nodes? }`; `nodes` narrows the asserted `expect.status` and `expect.visits`; see `docs/EVALS.md` "Capturing a run as a scenario"): answers the YAML, its digest, the warnings and the count of texts the run's scrubber changed. Preview only: it writes nothing and never saves. Show the YAML to the person; they save it with `apb scenario capture` or on the dashboard, bound to the digest of the preview they saw (a save is a person's act on the CLI or the dashboard, never MCP). Refused from a run step |
| `playbook_corrections` | Lists a playbook's corrections ledger: entries by status, the leading wording, the runs and the draft. Never put a draft into a playbook on your own; a person applies it and marks the version that carries the fix |
| `correction_decide` | Dismiss or reopen one correction entry, on the person's explicit word only. Marking a fix is a statement about a version and is the CLI's and the dashboard's. Refused from a run step, like the read |
| `playbook_stats` | Cross-run metrics of this workspace's runs per playbook version and node, the report `apb stats --json` prints and `GET /api/stats` answers: `{ playbook?, since?, compare?, workspace? }` (`since` a date `2026-09-20` or a duration `30d`; `compare` needs `playbook`, a refusal otherwise). Each version carries `interventions` over its finished runs (absent without one): `total`, `per_run_median`, `per_run_mean`, `without_any`, `automatic_total`, `categories` (`review` over gate visits, `question` over questions asked, `automatic` over decisions asked, `operator` over runs, `supervisor_node` over node executions, `supervisor_run` over runs, each with its `split`), `engine`, `actor_unknown` and `other`, which no total counts. Every count is `{ value, known_runs, runs }`: a fact an older apb did not record is known in fewer runs, never zero. Corrections are counted through the supervisor channel, which does not tell a supervising agent from a person (`apb note` posts the same note as the MCP tool); docs/STATS.md "Interventions". Read-only, journals only, no model |
| `run_grades` | A run's stored grades, oldest first (`{ run_id, grades }`): per criterion the level, `reason_code`, `why`, the cited references and `counts_for_promotion`, plus the grader (`rules/1`, `host/1`) and the reading trace (counts, never text). See Run quality below |
| `run_results` | A run's result snapshots (`{ run_id, node? }`; see `docs/RESULTS.md`): `rows`, one per stamped settlement of a node that declares `results:` (`execution`, `item`, `settlement_seq`, `produced_by_attempt` (the attempt id), `attempt_number`, `status`, `snapshot_id`, `entries` with `entry`, `part`, `scope`, `path`, `size`, `digest`, `redacted`, `format`, `omitted` with their reasons, `incomplete`, `output_omitted`, `provenance` with `cache_hit`, `head`, `commits_seq`, and `verified` `ok`, `missing` or `corrupt`), `legacy`, the artifact refs recorded without stored bytes, `not_stored`, the settlements whose capture failed with why (`node`, `execution`, `item`, `reason`), and `evidence`, one row per evidence session (`node`, `item`, `attempt_number`, `attempt`, `session`, `closed`, `read_chars`, `budget_chars`, `snapshots`, `views` with `collector_complete` for a package, `checked`, `output_unsupported`, `problems`, and `claims` with `id`, `verdict` (`structurally_valid`, `unsupported`, `absence_ok`, `not_enough_data`), the fixed `wording`, the claim `text`, `problems`, `flags` and `cites` with each `ref` and the `fragment` it points at). Every manifest and object is re-hashed on this read; the answer passes the run redactor |
| `run_result_read` | One entry of a stamped snapshot as text (`{ run_id, ref, offset?, limit?, compare_live? }`): `ref` is `r:<snapshot_id>/<entry>`, optionally with a byte range `#[a,b)` of at most 64 KiB; without one, `offset` and `limit` select a window of at most 64 KiB. Answers `{ run_id, ref, content, live? }` with `content` holding `text`, `digest`, `size`, `range`, `redacted_at_capture` and `redacted_on_read` (offsets, digest and size count in the text as served). A `corrupt` snapshot and `secrets_unresolved` are refused. `compare_live` adds `live`: `same`, `differs`, `missing`, `unreadable` or `not_comparable`, never live content |
| `run_evidence_read` | One read through an attempt's evidence session, for an `agent_task` with `evidence:` (`{ session, op, ref?, span?, view?, from?, count?, phrase? }`; see "Evidence for node outputs" in `docs/RESULTS.md`): `session` is the id the step's prompt names (also `APB_EVIDENCE_SESSION`); `op` is `outline` (the views as `n:<view>` with record counts and completeness), `children` (a view's record references with a snippet, `view`, `from`, `count`), `read` (one record by `ref`, whole or a character `span`), `page` (consecutive records of a view, each whole) or `search` (the references whose text holds `phrase`, `view` optional). Answers `{ session, items, read_chars, budget_chars, note? }`, each item with `ref`, `text` (through the run redactor) and `citable` (a record returned whole whose stored text is what was served). Only citable records may be cited in the step's claims; every returned character counts against the session's budget. Refused after the attempt ended and from a step of another run (`APB_RUN_ID`). `apb evidence read` answers the same object. Not routed by a read-only server |
| `playbook_candidate` | A project playbook's candidate version and how it compares with `current` by quality (`{ id, candidate }`, `candidate: null` without one): `trials`, the `gate`, the `decision` as it stands (`verdict` `promote`, `keep_current`, `wait` or `needs_person`, the reason, per criterion the tallies of each side and the result) and the decision `recorded` last; and `summary`, what a person reads before promoting: three axes kept apart (`fitness` on this machine, never blocking; `definition`: validator issues, the diff from `current` and the scenario results fresh for the candidate's digest; `quality`), the `blocking` and `attention` items and the `summary_id` an acknowledgement names (`null` without a candidate). Automatic promotion does not read the summary. Read-only: a person promotes with `apb candidate --promote --expect <version>@<digest> [--ack <summary_id>]` or the dashboard |
| `playbook_known_problems` | A playbook's known problems (`{ id, scope?, problem? }`): trouble with its tools that earlier runs reported, each with `scope`, `symptom`, `workaround`, `runs`, `status` (`open`, `closed`, `dismissed`), the latest recheck, `significant` (a run starting now is shown it), `needs_look` (its latest recheck could not settle it or proposes a close) and `source_now` (`unchanged`, `changed`, `unreadable`; absent for a problem without a readable source). With `problem`: that problem and `changed_passages`, the passages of its source that are new since it was seen. Allowed from a run step. See Known problems below |
| `run_grade` | Grade an ended run, only when the user asks: `{ run_id, grader? }` with `grader` `rules` (default, the built-in criteria, free) or `model` (the playbook's own criteria through the project's decision model, only when `decisions.yaml` turns its `grade` use on and lets run outputs be sent). Answers `{ grader, grade?, skipped?, candidate?, candidate_error? }`; `skipped` names why nothing was stored (`off`, `no_criteria`, `budget`, `send`, `busy`, `state_too_large`). Not read-only; not offered to a supervisor session |
| `judge_evaluate` | One judge node of a project playbook evaluated outside any run, only when the user asks: `{ id, node, version?, inputs?, answers?, emulate? }`. Answers the raw answers per question, `as_configured` (what the node outputs on this machine now, at the `judge_node` use's mode), `at_enforce` (what it would output at enforce), the route of each, `requests`, `cost_usd`, `requests_today` and `daily_cap` (100 sandbox requests per project and UTC day). With `answers` it asks nothing; without, it asks this machine's providers from `decisions.yaml` and logs one line with `use: judge_sandbox` and no state. The answer is never applied anywhere. A live ask is refused from a run step. Not read-only |
| `judge_examples` | A project playbook's labelled judge examples (`{ id, node?, check?, live? }`), kept under `.apb/playbooks/<id>/evals/judge/<node>/`; with `check` each is `stale` (the node changed since labelling), `state_changed` (its inputs render another state), `unanswered` (a live ask got no answer: the cap is spent or every provider failed; no label counts) or `checked` with the agreement of each label, and per node the counts and a confusion table. `live` asks the sandbox again inside its daily cap and is refused from a run step. Not read-only, since a live check may spend |
| `judge_example_save` | Saves one judge execution of a run as a labelled example, only when the user asks and names the expected answers: `{ run_id, node, execution?, expected, note? }`. The inputs are redacted and scrubbed, a secret param is kept as `<secret>`, and a credential-shaped value left refuses the save. Answers the example as stored. Refused from a run step. Not read-only |
| `judge_run_values` | "Fill from a run": `{ run_id, node, execution? }` answers the inputs that judge execution had when it started, every other value the run recorded (node outputs, review notes, params, baseline observations) and the model's answer then, redacted |
| `playbook_scenarios` | A playbook's scenarios (`{ id, version?, scope? }`; files `evals/scenarios/<name>.yaml` next to its versions; `scope` is `project`, the default, or `global` for a playbook of the global store, where the shipped defaults keep theirs): per scenario its `digest`, `stale` (why it does not fit the version, absent when it fits) and `latest`, the newest quick and smoke result with `verdict`, `run_id`, `at_ms` and `fresh` (same version digest and scenario file); `playbook_digest`; and one issue per file that does not load (V146). Not routed by a read-only server |
| `playbook_scenario_run` | Plays one scenario through the real engine with every point a run reaches outside apb answered from the scenario: `{ id, scenario, level, version?, max_decision_requests?, scope? }`; `scope` is `project` (the default) or `global`, and a global playbook's scenario run is still written in the current project's `.apb/scenario-runs/`, a smoke run needing its version approved by digest as for a project one (a shipped default nobody changed is). Answers `{ report, graph? }`: the report (`verdict` `passed`, `failed`, `invalid`, `stale` or `incomplete`, the checks, the trace, unused and missing answers, the boundaries reached), redacted with the scenario run's redactor (credential shapes and the secret values of its tree replaced), and the run graph of the scenario run. `quick` sends nothing, starts no program, writes only below `.apb/scenario-runs/` and takes at most 60 s; `smoke` asks this machine's decision providers, only when the user asks, with `max_decision_requests` (1 to 200, required), for an approved version, never from a run step, at most 300 s. A scenario run is never run history. Not read-only. See `docs/EVALS.md` "Levels" |
| `trigger_list` | The project's start rules, each with `name`, `enabled`, `source`, the pinned `playbook` and `version`, `starts_last_hour`, the last recorded verdict and `needs_approval`. A rule a person wrote and approved starts a pinned playbook from an inbox delivery; you never write, change, approve, enable, disable or remove one: a person does that with `apb trigger` at a terminal or the dashboard signed in. See docs/TRIGGERS.md |
| `trigger_test` | Dry-test a start rule against one stored event of its source (`{ rule, event_seq? }`, the newest when the seq is left out): how the filter and each condition judged it, every param's render, the start key's tag and its no-write peek, and the checks a start surface runs before preparation, each `passed`, `refused` with its code or `not_run`. Answers no rendered value (a person's terminal shows values with `apb trigger test`). Writes nothing and starts nothing; probation, readiness, the concurrency key and the working tree are checked only when a run actually starts, and the report names them as checked at start. Refused from a run step. See docs/TRIGGERS.md |
| `run_grade_start`, `run_grade_read`, `run_grade_submit` | A host's grading session over an ended run, for the playbook's own quality criteria, only when the user asks. Not read-only (they write the session's reading state and the grade into the run) and not destructive; not offered to a supervisor session. See Run quality below |
| `profile_list` | Profiles (project + global) with bundle trust status, and `available_skills`: `total` (the skills a project profile can bind), `project` (the project skill names, at most 15) and a `hint` naming `skills_list` |
| `skills_list` | The skills a profile can bind (`{ scope?, workspace?, query?, limit? }`), each with `name`, `scope` and, when its `SKILL.md` front matter has one, a one-line `description`; `total`, `omitted` and a `note` on where APB resolves skills from. `scope`: `project` (default: project skills, then global ones, a project skill shadowing a global one of the same name) or `global`. `query` ranks by word overlap with each name and description, best fit first (a project skill before a global one of equal fit); without it the order is project then global, each by name. A `skills_dir` of `.apb/config.yaml` that leads out of the repository is refused: no skill of a project profile resolves until it is fixed, so the list is empty and the answer carries a `warning` naming the refusal. A skills directory that exists but cannot be listed is named in the `warning` too (its skills are not shown, though a name under it may still bind). `limit` defaults to 20, at most 50. Lists exactly what a profile can bind: the project's `.agents/skills` (or its `skills_dir`) and the global `~/.agents/skills`, a linked skill directory only when it resolves strictly inside its skills root. Call it before `profile_write` |
| `profile_get` | Profile contents (profile.yaml + SOUL.md) and digests |
| `connectors_list` | Installed connectors an `agent_task` can bind: version, trust, `update_available` (the built-in version when the installed copy differs), function names, configured account names and `account_commands` (per account, each secret read from a command, with the command line); never other account fields or secrets |
| `trust_list` | The approvals in the user's trust store: `digest`, `id`, `kind` (`playbook`, `profile_bundle`, `connector`, `connector_account`), `origin_kind`, `approved_at_ms`; optional `kind` filter |
| `agents_detect` | Agent detection: presence, version, category, local hints for models/providers/auth. The detection itself is local - apb runs `--version` and reads local config, makes no network requests of its own (what the third-party CLI does when actually run is not something apb controls) |
| `profile_howto` | How to write profiles: format, selection rules, model table with assignments, subscriptions, detection (pull only when working with profiles) |
| `playbook_adopt_report` | Will it fit here: adoption readiness of one playbook (`id`, with `scope` `project` by default or `global`) or of every project and global playbook (`scope` narrows to one store), for a run in this project or in `workspace`. Each report is `{id, scope, fit, findings}` (`fit_error` in place of `fit` when no report could be made; a playbook that does not load, or a store asked for by `id` that does not exist, gives only `{id, scope, findings: [{code: playbook_unloadable}]}`): `fit` keeps four sections apart (`compatibility`: what the project cannot change by configuration, such as `requires`, the lifecycle, the sub-playbook tree, missing scripts and connectors that do not resolve; `setup`: profiles, skills, models, connector accounts and secrets, param values with `param_needs_value` and `remembered_incompatible`, and notes `remembered_ignored` and `remembered_unreadable` for memory that was ignored or could not be read, and `same_agent_reviewer` when `apb-reviewer` runs on the agent of `apb-main`; `trust`: each digest with `approved` and `acknowledge_covers`; `consent`: the irreversible sources and the tree's effects), with `ready` (no blocking compatibility or setup item; a start may still need trust or consent) and `trusted` reported separately, so an untrusted playbook can be ready. `findings` keeps the profile codes (`profile_missing`, `untrusted`, `model_unverifiable` and the other model codes). `diagnostics` lists a store that does not exist (`playbook_store_missing`: no project store here, or a `scope` asked for that this machine lacks) |

Read-only tools over definitions and runs accept an optional `workspace`
(workspace_id from `projects_list`) to read from another of the user's
workspaces; without it, the current project is used. Structural workspace-
resolution errors (in `effective_root` and `playbook_prepare_run`):
`workspace_unreachable` - the workspace path was removed or is unreachable;
`workspace_unknown` - the id is not registered in the registry.
A workspace's id is its `.apb/workspace.local` (a regular file, gitignored);
apb does not follow a symlinked `workspace.local`, and it does not move a
registered id to another directory while the original directory still holds
it (a copied checkout keeps its own registration off until it gets its own id:
delete the copied `workspace.local`).

`playbook_catalog` returns both `dismissed_patterns` (the slug list, unchanged) and `suppressed_suggestions`: the active suggestion-decision records for the current project, merged from the project store `.apb/suggestions.json` and the global `<config-dir>/suggestions.json`, each with `pattern`, `synopsis`, `kind`, `scope`, `declines` and `snoozed_until`. Matching a candidate action against those records is done by the meaning of the synopsis, on the agent side; the server does no language processing unless the user enabled catalog ranking (below). Both fields fold into `catalog_revision`, so an `unchanged: true` response stays correct after any dismiss write. Timing defaults are `soft_backoff_days: [1, 7, 30, 90]` and `hard_ttl_days: 90`, overridable per key by a `suggestions:` section in the global `config.yaml` and in the project `.apb/config.yaml` (project wins). `apb suggestions list|allow|reset` and the dashboard's silenced-suggestions section manage the same records.

`playbook_catalog` also takes an optional `query` (the task in one sentence). It changes nothing unless the machine enabled decision-model catalog ranking (`uses.catalog_rank` in `decisions.yaml`, see DECISIONS.md "Catalog ranking") and a provider key resolves. Then, in advise mode, the response carries the unchanged catalog plus `ranked: [{ref, p, trusted, lifecycle, ambiguous}]` (top five; the trust facts are copied from the entry), `confidence`, `needs_playbook_p`, `covered_by: {pattern, scope, p}` when a silenced suggestion covers the task, and `ranking: {provider, model, calibrated}`; on a provider failure `ranking: {error}` instead. The fields are advisory: entries are not filtered or reordered, the host's own matching still decides, and `revision` is bypassed while a query is ranked. The decision request runs on the blocking pool, so a slow provider never delays other tool calls. This is the one place the server does language processing, and only through this opt-in; TIER0 is unchanged whether the feature is on or off.

With `workspace` set to another project, the ranking follows the stricter of both projects' settings: the calling session's project and the target project each narrow the machine's configuration through their own `decisions:` section in `.apb/config.yaml`, so either one switching `catalog_rank` off (or lowering it, or opting out of decisions entirely) applies to the cross-workspace query. The request is journaled in the target project's `.apb/decisions.jsonl`, since it carries the target's catalog.

Mutations (destructive):

| Tool | What it does |
| --- | --- |
| `playbook_run` | Run a playbook (spawns agents, changes project files). Server-side policy gate: draft/untrusted/cross-workspace are rejected, and a playbook whose tree declares `irreversible` needs `confirm_irreversible` with the refusal's `consent_nonce` after asking the person (`irreversible_requires_confirmation` otherwise; see below). `worktree` gives the run its own working tree (a directory in the project or a git worktree of it): its nodes run there and it does not wait on runs over other trees. `execution: "host"` (only when the person asks for mono, host or single-agent mode, or for your own subagents) spawns no agent CLI: every agent step becomes a host task, and the run always starts in the background; see "Host execution mode" below. `budget` limits the run's spend (see Run budget below). `notify` (only when the person asked to hear about the run) is `true`, `false` or `{ on, finished, target }` (see Notifications below). `remember: true` keeps the call's `params` and `instruction` for this playbook in this project once the start succeeded (a refused or failed start remembers nothing); the answer lists `remembered` (names), `not_remembered` (`name`, `reason`: a secret param, a param named like a credential or a credential-shaped value is never stored) and `memory_diagnostics` when earlier memory was replaced. Every successful start answer lists `recalled`: the params (and `instruction`) the start took from this project's memory, absent when none. `unattended: true` (only when the person asked for a run nobody watches) starts it unattended; see Unattended runs below. `deadline` (a duration such as `45m`) ends the run aborted `deadline_exceeded` once it has run that long, the time a person paused it left out; it overrides the playbook's `deadline:` and is refused `deadline_invalid` when it does not parse. `start_key` (the scheduler's or event's id) makes the start happen once: a repeat with the same arguments answers `{ run_id, already_started: true, status }` instead of starting another (follow it with `run_wait`), another request under the key is refused `start_key_conflict` naming the `run_id`, a key that does not pass the check `start_key_invalid`; `start_key_reuse: true` (a person's decision, never a run step's) starts a new run under a key whose run failed or was aborted |
| `playbook_capture` | Distill an action into a draft playbook in the chosen scope (not executed until trial) |
| `playbook_trial` | Trial run of a draft against the effects matrix: filesystem writes go into a git worktree with a diff; irreversible effects are forbidden. A version imported with scripts and not approved by digest is refused (`policy_refusal` with `imported_scripts_require_approval`), as on `playbook_run`. Accepts an `instruction`, exactly like `playbook_run` |
| `playbook_approve` | Activation after trial/confirmation: digest trusted, lifecycle active, recorded as yours (`agent_generated`; the answer's `origin`). A version an import or an update wrote with scripts is a person's to approve: the answer is `script_approval_needs_a_person` with the `version`, the `digest`, the `scripts` (path, sha256, bytes) and the `command` the person runs at an interactive terminal (`apb trust approve <id> [--scope global] --version <v> --digest <d>`); show the person the scripts and the command. Only where the machine's `policy.yaml` sets `trust.agent_script_approval: allow` (a project's file can only narrow it) do you approve such a version, by `digest`, its exact trust digest: without it the answer is `digest_required` with the `digest` and the `scripts`, and a digest that is not the content now is `digest_mismatch`. Under a config dir redirected away from the default one the setting counts only where the default one's `policy.yaml` allows it too. A run step (`APB_RUN_ID` or `APB_HOST_TASK` set) approves nothing: the call is a tool error, whatever the setting. No refusal changes anything; approvals recorded earlier keep their effect |
| `playbook_execute_plan` | Phase 2: execute a confirmed cross-workspace plan by `plan_token`; takes `budget` like `playbook_run` |
| `suggestion_dismiss` | Record the user's decline of a save-as-playbook suggestion: `kind` `soft` (a not-now decline whose silence escalates along the backoff schedule) or `hard` (an explicit never-again, the default so an old-style call is unchanged), a one-sentence `synopsis` of the action, and `scope` `project` (default) or `global`. The `pattern` must be a lowercase slug (`[a-z0-9][a-z0-9-]*`, at most 64 chars), so the record stays addressable by `apb suggestions` and the dashboard. Returns the stored record with the server-computed `snoozed_until`, plus a `diagnostics` array when the `suggestions:` config section is invalid or a broken store had to be moved aside. A project-scope dismiss on a directory with no `.apb` yet initializes it, since the call only happens on a root the user already connected apb to |
| `playbook_create` | New playbook or a new minor version (creating via the tool approves the digest); a definition equal to the current version creates nothing and answers `unchanged: true` |
| `playbook_update` | New minor version of an existing playbook (approves the saved digest, like create); `unchanged: true` when the definition did not change. An id without `scope` is the project's playbook, `scope: "global"` writes the global store (a shipped `apb-` id is refused); the answer carries `scope`. It keeps the base version's scripts unless `scripts` (files `{ path, content, executable }` written over them, each path relative to `scripts/`) or `remove_scripts` (paths to delete) change them; a changed tree waits for a digest approval, and the answer then carries `approval: digest_required`, `digest`, `scripts`, the `command` a person runs at an interactive terminal to approve them, and an `instruction`: by default it asks you to show the scripts and the command to the person, and only where the machine's `policy.yaml` sets `trust.agent_script_approval: allow` does it say to approve with `playbook_approve` after the person agreed (never to an update made from a run step, which never approves). An update writes on the `current` it read: when `current` moved meanwhile, it answers `{ error: "conflict", id, scope, version, detail }`, `version` being the version it kept (not current, not approved), with its approval members. When the version was written but its approval state could not be read, the answer keeps the version and carries `approval: unknown` with `approval_error` |
| `playbook_delete` | Soft delete to trash (`.apb/trash/<id>-<millis>`; runs stay) |
| `playbook_trash_restore` | Restore a trash entry by `name`, or a playbook id's latest deletion, with every version; the restored current version is approved like a save when it has no scripts. A playbook that exists again under the id is a conflict and nothing moves. Current workspace only |
| `trust_revoke` | Revoke approvals: `target` is a digest (exactly that approval) or an id (every approval under it; `kind` narrows it). Returns what was revoked. The same path as `apb trust revoke` and the dashboard's Trust view |
| `run_resume` | Resume a run, optionally from a node. Returns immediately (see Detached runs below). Only a run apb created on this machine resumes (`run_not_created_locally` otherwise, not bypassable); a run whose snapshot digest is not approved needs `acknowledge_untrusted: true`; a run its budget paused needs `budget` (see Run budget below); `retry_now: true` (with an optional `node`) starts a deferred retry now: on a live run that is all it does, a released or paused run is resumed with the retry due (a refused resume leaves it waiting), the request is journaled as the host's (`by: host`), and a run with nothing waiting is refused with `no_deferred_retry`. Refusals come in the dashboard's order: `retry_now_with_from_node` and `node_without_retry_now` first, then the run gate, then `no_deferred_retry`. On a live run the other resume arguments are not applied and are listed in `not_applied` `deadline` (a duration such as `30m`, after asking the person) gives a run that much more time on its deadline clock; a plain resume of a run past its deadline is refused `deadline_passed`. |
| `run_pause` | Pause a run so it can continue later (operator tool: any live or paused run, `by: operator`, no supervisor token). `mode` `drain` (default: running nodes finish) or `now` (running nodes are interrupted and run again on resume); optional `reason`, `until` (RFC 3339 or a duration such as `90m`; the run resumes by itself then) and `keep_lock`. See Pause and resume below |
| `run_notify` | Change whether a person hears about a live run: `notify` `true` (the run's current target, or the machine's), `false`, or `{ on, finished }` with only transitions and end-of-run outcomes it notifies about already. Never a target (the argument has no such field, so the call fails as invalid parameters), never a wider list (`invalid_notify`; on a run that is off, the bound is the list it last had, or else the default): the person changes those in the dashboard or with `apb notify`. The target is checked now and its digests pinned; `notify_unavailable` when it cannot be used, `run_ended` for a run that ended. Answers with the run's `notify` block. Not offered to a supervisor session. See Notifications below |
| `run_stop` | Stop a run: interrupt whatever node it is executing right now, and finalize it outright if the process driving it is gone |
| `run_intent_resolve` | Records a person's decision on a send whose outcome is not known (`run_id`, `intent`: the `si-...` id the outcome's `call outcome unknown` gap and `apb intent list` name, not the `--intent` label; `sent`, optional `note`): `sent: true` makes a repeat of the send answer `already_sent`, `false` lets it go out again. Ask the user first and pass on only their answer, never decide it alone. Refused for a send whose outcome is known or that is still in flight. A subagent (a host task's or an agent step's) must never call it and reports the send as a finding instead; like `review_decide` this is an instruction, since the server cannot tell a person's session from a subagent sharing it (the CLI `apb intent resolve` refuses inside a run). See Run outcome below and "Sending once" in CONNECTORS.md |
| `review_decide` | Decide a run's gate: a human_review node, or a publish node (`run_id`, `node`, `decision`, optional `note`, and for a publish node `nonce`). A publish gate's `pending_review` carries `publish` (the plan: `url`, `branch`, `after`, `remote_before`, `commits` with `this_run` and `apb_run`, `omitted`, `this_run`: how many of all the commits the push carries this run made, `outside_push_suspected`, `plan_digest`, `nonce`): show the person that exact plan first, then pass `decision: publish` with `nonce` only after they saw it and agreed; never decide it alone. A missing nonce is refused, a stale one is a conflict that names the current plan (show it and ask again); `skip` needs no nonce. A subagent must never call it for a publish gate. See `docs/PUBLISH.md`. Optional `request`: the journal seq of the review request you decide (a next action's `arguments.request`); a request a later round replaced, or one already decided, is refused as a conflict. A gate with `approves` carries `pending_review.binding` (the bound snapshots and their `nonce`): an approving decision needs that `nonce`, a stale one is a conflict naming the current binding. A gate with `pending_review.person_only` refuses this tool (`refused (agent_channel)`, and `run_step` inside a run step); ask the person to decide at a terminal or on the dashboard. With a passkey enrolled, the same gate and any approval refuse it with `passkey_required`; from inside a run step, a gate of the step's own run tree is refused (`run_step_own_run`). See Approvals and person-only gates below
| `run_progress_report` | Report cycle progress from inside a run: `done` of `total` iterations of the current cycle group, optional `label`; pass your own node id (`APB_NODE_ID`) when branches run concurrently |
| `run_answer` | Answer a pending interactive question on a run (an `agent_task` with `interactive: true`, or a host task submitted as `blocked`); plain `run_id` path posts `answered_by: "human"`, supervisor-token path posts `answered_by: "supervisor"`. Optional `request`: the journal seq of the question you answer (a next action's `arguments.request`); an answer to a question a later round replaced, or to one that already has an answer, is refused as a conflict |
| `run_task_submit` | Host execution mode: submit a subagent's reply to a pending host task (`run_id`, `task_id`, `status` `succeeded`, `failed` or `blocked`, `output` verbatim, optional `usage`, `note`, `model`, and `findings` and `warnings`: problems the subagent saw and did not fix, and what a person should check, in the shapes of Run outcome below; malformed entries are dropped and counted as `notes_dropped` in the answer, with `notes_dropped_reasons` saying why, and none of them changes the task's result); attributed `submitted_by: host` with the MCP client name. A parent run accepts its sub-playbook runs' tasks |
| `decision_ask` | Ask the configured decision providers a bounded question (`kind` `choose`, `rank`, `filter`, `map`, `is` or `score`, `question`, `options`, `items`, `criteria`), from a host task or a script; with `run_id` (and `node_id`) it is journaled in the run as `decision_made` with `use_site: host_task` and the run's budget applies. Returns `answered: true` with the answer, or `answered: false` with `refused` and a `reason` (see `docs/DECISIONS.md`, "Host-task decisions") |
| `known_problem_decide` | A person's decision on a known problem, relayed only on the person's explicit word: `{ id, problem, action, quote?, reason?, scope? }` with `action` `confirm`, `dismiss`, `reopen` or `close`; a close needs `quote`, text copied exactly from the source's new text that its old text does not have (a problem whose source cannot be read closes on the person's word, with a quote of 12 to 400 characters). Answers the problem as stored. Refused from a run step, and while a run of the playbook waits on a host task (the session is doing the run's work) |
| `known_problem_recheck` | Recheck a known problem whose source changed: `{ id, problem, by, verdict?, quote?, why?, scope? }` with `by` `model` (the project's decision model, when its `problem_recheck` use is on) or `host` (`verdict` `holds`, `closed` or `undetermined`; a `closed` verdict needs `quote` from a changed passage and is stored as `closed_proposed`, hidden until a person decides). `verdict`, `quote` and `why` belong to `by: host` only. Answers the stored recheck record. Refused from a run step, and while a run of the playbook waits on a host task |
| `playbook_discover` | Look for step sequences the user's past agent sessions repeat, only when the user asks: `{ projects?, roots?, since_days? }` with `projects` `current` or workspace ids (default the current project), `roots` history root names from `discover.roots` in the global config (default every configured root that is there), `since_days` 1 to 365. No model call, no network call. Answers the stored result (`id`, `read`, `suggestions` with argument-free `steps`, `support`, `effects`, scrubbed `examples`, `sources` as root name, `<project>/<file>`, workspace id and lines, the draft `yaml` and `status`; `suppressed`: suggestions a decline or an earlier save left out), `signed`, `stored` and `suppressed_suggestions` (the catalog's shape, to compare by meaning). Never a path. `busy` while another discovery runs. Refused from a run step. See docs/DISCOVER.md |
| `playbook_discover_results` | The stored discovery results, newest first (`id`, `created_at`, `request`, `sessions`, `suggestions`, `saved`, `dismissed`, `signed`), or with `result_id` one result in full, with the declines that hold now in its projects (`suppressed_suggestions`). Read-only. Refused from a run step |
| `playbook_discover_save` | Save one suggestion of a stored result as a draft playbook, on the user's word: `{ result_id, slug, scope, yaml?, workspace? }` (`yaml`: the draft as the host rewrote it). Goes through `playbook_capture`'s secret and duplicate checks; the provenance is `created_by: discover` with `pattern`, `result` and `edited` (true for a rewritten draft). The suggestion's own draft names the first profile where it is saved. Only a result this installation signed is saved from, and a suggestion once; later discoveries leave it out by its slug, whatever id the playbook got, in the project it was saved in (everywhere for a global save). A save the result could not record answers with a `warning`. Refused from a run step |
| `playbook_discover_dismiss` | Record the user's decline of one suggestion: `{ result_id, slug, kind, scope?, workspace? }` with `kind` `soft` (not now) or `hard` (never), written where `suggestion_dismiss` writes, with the suggestion's title as the synopsis; later discoveries leave it out. Refused from a run step |
| `profile_write` | Create/update a profile (CAS via expected_digest, auto-approves the bundle); current workspace only. `skills` names the skills APB binds and snapshots for the role; an empty list binds none (on a node without isolation a claude executor still loads the project's own `.claude/skills`; an isolated node sees only the profile's skills). A name APB cannot bind is refused before anything is written, naming where APB looked, whether the name exists under the project's or the home `.claude/skills` (bindable only once its directory is moved or copied into the matching skills directory: the project skills directory, `.agents/skills` or `skills_dir` of `.apb/config.yaml` when set, or the global `~/.agents/skills`; a link from `.claude/skills` back to it keeps the agent's view, APB refuses a skill link whose target leaves the skills root, so a link the other way is refused), that a plugin skill (`plugin:skill`) cannot be bound, and the closest available names. A write with empty `skills`, and no `no_skills_reason` (one sentence why the role needs none, not stored), is refused before anything is written when skills are available in the profile's scope or when it updates a profile that grants skills now (an update replaces the whole list): `{ policy: "profile_skills_unchosen", detail, current_skills, skill_candidates }`. `current_skills` names what the stored profile grants (empty on a create) and `detail` then leads with them; the candidates are those current skills first, then the rest ranked against the profile's name, description and role prompt (at most 12 in all), with `omitted` and `more: "skills_list"`. Resend with `skills`, or with `no_skills_reason` (which, on an update, removes the current skills). With no skill available at all and every skills directory listable, the write goes through as before; a skills directory that exists but cannot be listed refuses the empty list too. Setup's role profiles, the HTTP API and the dashboard do not make this check. More than six skills add a warning. Optional `environment`, `zcode_mode` and `process_env: { policy: inherit \| allowlist, allow: [NAME, PREFIX*] }` (which operator variables the agent process inherits, see PROFILES.md "Process environment"); a field left out keeps the stored value |
| `playbook_memory` | Remembered run input of a playbook in this project (`id`, `scope` of the definition, `action`): `get` (default) returns it checked against the playbook's params now (`instruction`, `instruction_source` `memory`, `legacy_draft` or `none`, `values` with `status` `compatible` or `incompatible` and a `reason`, `missing`: params a start must still pass, `schema_changed`); `set` remembers `params` and/or `instruction` (merged, checked against the current version; an empty instruction clears it on purpose; a stored value that no longer fits is dropped) and answers `stored`, `refused` and `diagnostics`; `clear` forgets `what` (`all`, `params`, `instruction`) and works even when the playbook no longer loads. Values live in `.apb/memory/<scope>/<id>.json` of the project (git-ignored), so a global playbook remembers per project; a global playbook's file is bound to this installation, and one a checkout brought is ignored with a diagnostic. `workspace` reads another workspace's memory (get only) |
| `playbook_make_global` | Make a project playbook available in every project (`id`, `variant`, `move_profiles`, `dry_run`): copies it with every version to the global store (digests, and so trust, carry over), carries the project's remembered input to the global scope (moved; copied with `keep`), and applies the chosen fate of the project copy: `trash` (restorable), `retire` (the catalog shadows it) or `keep` (the pair is `ambiguous` while both are active and trusted, until one is retired; otherwise the project copy is `shadowed`). Ask the person which. A step that fails undoes the earlier ones. The answer carries the `plan` (`blockers`, `actions`, `warnings`) and, once applied, the global playbook's `fit` (null with a warning when it cannot be built). Blockers: `not_found`, `no_global_store` (this machine has no global config directory), `global_id_taken`, `candidate_on_trial`, `scripts_undigestable`, `invalid_as_global` (the version fails validation as a global playbook), `profile_project_only` (pass `move_profiles`), `profile_has_project_skills`, `profile_unreadable`, `sub_playbook_not_global`, `variant_fate_required`. Warnings: `sub_playbook_per_project`, `connector_accounts_project_only`, `profile_shadow_change` (the global profile of the name, or the content of a skill it uses, differs), `same_id_elsewhere` (another project on this machine has its own playbook with this id; reported, never changed). Errors after the plan: `digest_changed` (the global copy did not digest like the source and was removed), `copy_unreadable` (the global copy could not be loaded; removed), `unknown_variant`. `dry_run` only reports |
| `profile_move` | Copy a profile between scopes (the source remains) |
| `profile_delete` | Delete a profile (blocked on references unless forced) |
| `subscriptions_set` | Record agents' declared subscriptions, or opt out of the poll (overlay + onboarding state) |

## Run quality

A playbook's `quality:` block declares the criteria its runs are graded on
(docs/QUALITY.md). The built-ins are graded by apb's rules as a run ends;
`run_status` then carries `grades`, the latest grade of each grader as
`{ grader, grade_id, levels: { <criterion>: <level> } }`, absent for a run
nobody graded. The playbook's own criteria are graded by the host, only
when the user asks:

1. `run_grade_start { run_id, budget_chars? }` opens a session (one per run
   at a time, open for an hour, 200000 characters by default; a run takes
   one host grade, and a new session is refused until a person reopens the
   run with `apb grade <run> --reopen` or the dashboard) and returns
   `session`, `expires_at`, `criteria` (id, subject, `applies_when`,
   `evidence`, `reads`, the `good`, `partial` and `poor` descriptions) and
   `outline` (the run's views: `journal`, `outputs`, `connector_calls`,
   `findings`, one per attempt stream `t:<stem>/<session|stdout|stderr>`).
2. `run_grade_read { run_id, session, op, ref?, span?, view?, from?, count?,
   query? }`: `op` `outline`, `children` (`view`, `from`, `count`: the
   view's references with short snippets), `read` (`ref`, optionally a
   `span` `[from, to]`), `page` (`view`, `from`, `count`: records, each
   whole) or `search` (`query`, optionally one `view`). Answers `items`
   (`ref`, redacted `text`, `citable`), `read_chars`, `budget_chars` and a
   `note` when it stopped short (the budget, the page size: every
   character a listing or a search returns counts too). Only
   `citable: true` items (a record read whole) may be cited, and only from
   the views the criterion reads; outline, children and search answers
   route.
3. `run_grade_submit { run_id, session, grades: [{ criterion, level,
   reason_code, why, cites: [{ ref, span? }], absence }] }`: one entry per
   criterion; `level` `good`, `partial`, `poor`, `not_applicable` or
   `not_enough_data`; `absence: true` claims that something did not happen
   and needs at least one view of the kinds the criterion reads, each
   complete and read to its end. `reason_code` is a short slug
   (`[a-z0-9_]`, at most 40 characters; anything else is stored as the
   level's name); `not_applicable` is stored but never counts toward
   promoting a candidate. Two entries for one criterion are refused.
   Answers `status: graded` with the stored `grade`, or `status: rejected`
   with `problems` (`criterion`, `problem`): correct them and submit once
   more; a level changed without a record newly read whole becomes
   `not_enough_data`.

A stored grade re-decides the playbook's candidate when it is on trial
under `promote_supervisor_patches: { when: quality }`; the answer then
carries `candidate` (the decision recorded: `verdict`, `reason`, the
comparison, `decided_by: apb`) or `candidate_error`. `apb grade`, `apb
grade --backfill` and the dashboard's "Grade by rules" re-decide the same
way. `run_grade { run_id, grader }` grades on request by `rules` or by
`model`: the model grader grades the playbook's own criteria through the
project's decision model (docs/QUALITY.md, "The model grader"), and
answers `skipped` with the reason when it stored nothing. A malformed
argument (an unknown `op`, `level` or `grader`, a `read` without
`ref`) answers `{ error: "invalid_arguments", detail }`. The grading tools
are refused when the MCP server itself runs as a step of a run
(`APB_RUN_ID` or `APB_HOST_TASK` in its environment): a run never grades
its own playbook's runs.

## Known problems

A playbook's runs report trouble with their tools as findings (`kind:
tool_problem`, a location such as `connector:crm.update_contact` or
`path:scripts/build.sh`), and connector calls that fail alike are counted
too. apb keeps them per playbook, and a playbook with a `known_problems:`
block shows the significant ones to its agents as facts to check
(docs/KNOWN-PROBLEMS.md). `playbook_known_problems` reads them; the run
surfaces carry `known_problems`, what one run was shown and what it hid.

Deciding is a person's: `known_problem_decide` records a person's confirm,
dismiss, reopen or close, relayed by the host only on the person's explicit
word. A close rests on a quote of the source's new text: read
`playbook_known_problems { id, problem }` for `changed_passages` and copy
one exactly. `known_problem_recheck { by: host }` is the host's own reading;
its close waits for a person as `closed_proposed`. `{ by: model }` asks the
project's decision model, only when `decisions.yaml` turns
`uses.problem_recheck` on. Both writing tools are refused when the MCP
server runs as a step of a run, and while a run of the playbook waits on a
host task: in host execution mode the session relaying the person's word
is also the one doing the run's work. A malformed argument (an unknown
`action`, `by` or `verdict`, a close without `quote`, `by: host` without
`verdict`, `by: model` with any of the host's fields) answers `{ error:
"invalid_arguments", detail }`. `apb problems` and the dashboard's known
problems card do the same.

## Repeats in session history

`playbook_discover` reads the Claude Code and Codex history of the
projects it is given, within fixed bounds, and finds the step sequences
the sessions keep repeating (docs/DISCOVER.md). Call it only when the user
asks to look for repeats; never on your own initiative. Show the user each
suggestion's steps, support and sources, compare it with
`suppressed_suggestions` by meaning, and save one
(`playbook_discover_save`) or record a decline
(`playbook_discover_dismiss`) only on the user's word. A surface never
names a history directory: roots are configured by name in the global
config, and a result names files only as `<project>/<file>` under a root
name. Every discovery tool, the reading ones too, is refused when the MCP
server runs as a step of a run: reading session history is a person's act.
`apb discover` and the dashboard's Discover page do the same.

## Run policy and trust

Match confidence and execution risk are kept separate (spec 9). A playbook
carries a lifecycle (`draft`/`active`/`retired`) and trust tied to a content
digest of the version: its `playbook.yaml` plus every file under its
`scripts/` (`apb_core::scope::definition_digest`). Any file change (an edit
outside apb, a git pull, a changed script) drops trust, and the same YAML
shipped with other scripts is not the approved content. A version without
scripts digests exactly as its YAML alone. A run copies the scripts into its
run directory and refuses to start when the copy does not match the digest
the gate checked.

A save through apb itself - `playbook_create` / `playbook_update`, the
dashboard editor - goes through one save path
(`apb_core::versioning::save_definition`, over the project's or the global
store: `save_definition_in`). A definition equal to the current
version (compared in the stored form, the `version:` field and formatting set
aside) writes nothing: no version is created, trust is untouched and the
answer carries `unchanged: true`. Otherwise the save approves the digest it wrote:
the user asked for that write, so its result is trusted (the same rule as
`profile_write`). A save writes YAML only and carries the base version's
scripts along, so a result with scripts is approved only when its base was
approved and the scripts are unchanged. `playbook_update` with `scripts` or
`remove_scripts` changes them: a tree equal to the base's is such a save, an
empty one a save without scripts (approved like any save), and a changed
tree is written by the import path from a bundle apb assembles from the
update (`imported.update` names the channel it came through, `mcp`,
`terminal` or `cli_unattended`, never a person, and the version it was
written on), so it waits for an approval of its exact digest like an import, for an
update through MCP and through `apb update` alike. `apb import` is the exception
(`apb_core::versioning::save_imported`): it writes the YAML and the bundle's
scripts as one new version (a format-2 bundle that lists no scripts gives a
version without scripts) and never approves it, with or without scripts,
because the bundle came from elsewhere; the import says so, and the version
waits for `playbook_approve` (or a run confirmation) like any untrusted
content. A version imported with scripts goes further: it runs only after an
approval that names its exact digest, for the playbook and every
sub-playbook, and `acknowledge_untrusted` does not stand in for it (refusal
`imported_scripts_require_approval` with `id`, `version`, `digest` and
`scripts`). That approval is a person's: `apb trust approve <id> --version
<v> --digest <d>` at an interactive terminal outside a run step, after
typing the playbook's id. `playbook_approve` is refused
`script_approval_needs_a_person` with that command, unless the machine's
`policy.yaml` sets `trust.agent_script_approval: allow` (docs/GUARDRAILS.md
"Who approves scripts"); then `playbook_approve` with `digest` approves it,
recorded as the agent's. From a run step `playbook_approve` is refused
whatever the setting. A script changed after the approval digests
differently and needs a new one, and a version whose import record does not
read waits the same way. The rule rests on the import record in the version's provenance
sidecar: it hardens the import path, while content someone writes into the
repository directly is untrusted repository content as before. A restore from the trash
(`playbook_trash_restore`, the dashboard's Trash view, `apb trash restore`)
goes through one path too (`apb_core::versioning::restore_from_trash`) and
approves the restored current version the same way when it has no scripts;
with scripts it keeps the approval its digest already had.

Upgrading to a build whose digest covers scripts invalidates the approvals of
playbooks that have scripts (playbooks without scripts keep theirs). apb does
not migrate those approvals automatically, because that would approve
whatever scripts are on disk now, which is exactly what the digest exists to
catch. Re-approve such a playbook after reviewing its scripts: MCP
`playbook_approve`, or confirm the next `playbook_run` with
`acknowledge_untrusted: true`. `trust_list` (and `apb trust list`, the
dashboard's Trust view) shows every approval; `trust_revoke` removes one by
digest, or all of an id's.
`playbook_run` goes through a server-side gate: draft is rejected (only via
`playbook_trial`), an unapproved digest requires `acknowledge_untrusted: true`
after user confirmation, and running in another workspace only happens via the
two-phase `playbook_prepare_run` / `playbook_execute_plan`.

Irreversible effects are enforced, not only listed (0.24.0). The catalog and
`playbook_prepare_run` show the effects for the consent screen; the start
itself is refused with `policy_refusal: { policy:
"irreversible_requires_confirmation", sources, consent_nonce, detail }` when
the tree (the playbook, its nodes, every sub-playbook, every granted connector
function flagged `irreversible: true`) declares `irreversible`, even for a
trusted playbook. Consent is its own argument: show the sources to the person
and, if they agree, call again with `confirm_irreversible: "<consent_nonce>"`.
The nonce binds the consent to what the person saw (the playbook and every
pinned sub-playbook); a tree that changed in between is refused again with a new nonce (`reason: consent_nonce_mismatch`).
The manifest records `consent: { irreversible: true, by: "mcp:<client>",
sources }`. `acknowledge_untrusted` answers trust only: a trust refusal of an
irreversible playbook also lists `irreversible` and `consent_nonce`, so the
host asks one question and passes both answers in one retry. For one release
`acknowledge_untrusted: true` alone, or `confirm_irreversible: true`, is still
accepted as the consent and the response carries a `deprecation` note. The same
holds for `playbook_execute_plan`, which records the client name too, and for
`run_resume`, which asks once for a run with no valid consent recorded (one an
older apb started) and writes the consent into its manifest. Every start path
checks it (the engine again when it prepares the run, and on every resume); a
supervisor patch may not add irreversible steps the consent does not cover or
retarget a consented sub-playbook node; a sub-playbook inherits the parent's
consent for a node that consent covered. The tier-0 text itself is unchanged (it sits at the
host's byte limit); the argument is described on the tools and in the refusal.
`playbook_execute_plan` runs the same gate in the target workspace, with the
caller's `acknowledge_untrusted`: the parent and every sub-playbook child must
be approved (or acknowledged), and the verified child pins go to the engine,
so a child that changes after the check is refused when it would start. The
read-only/destructive annotations remain client hints; enforcement lives on
the server.

A resume executes what the run directory holds, and a run directory lives in
the workspace, so a repository can ship one. apb stamps every run it prepares
with an HMAC keyed by a per-installation secret (`<config-dir>/run-origin.key`,
created on first use), and MCP `run_resume` refuses a directory without a valid
stamp (`run_not_created_locally`, an acknowledge does not bypass it). It then
gates the snapshot's digest (its `playbook.yaml` plus its `scripts/`) like a
start. Runs created before the stamp existed resume from the dashboard or
`apb resume`, where the person resuming is the confirmation.

The dashboard's Run button and `apb run` (with or without `--detach` or
`--supervise`) go through the same gate (`apb_engine::gate::check_run`). The
person starting the run there is the confirmation, so an unapproved digest is
acknowledged for them; everything else refuses on every surface: a draft or
retired playbook, unmet `requires`, an unapproved connector or account, and a
broken sub-playbook tree.

Supervisor tools (`supervisor_*`) are only available inside a supervisor
session (behind a session gate) and are not part of the normal surface. Each
takes the session `token`; the capability column names the grant it needs:

| Tool | What it does | Capability |
| --- | --- | --- |
| `supervisor_wait_event` | Blocks until the next wake, a new `human_review` gate to relay, the end of the run, or `timeout_ms`, then returns it with fresh status; keeps the heartbeat alive | `observe` |
| `supervisor_run_inspect` | Inspection report of the run: status, nodes, outputs, context, wakes, actions, events | `observe` |
| `supervisor_report` | Writes the final supervisor report | `observe` |
| `supervisor_node_retry` | Retries a failed node, optionally with a new prompt | `retry` |
| `supervisor_run_continue_from` | Continues the run from a given node, skipping the failed one | `retry` |
| `supervisor_run_pause` | Pauses the run (journaled with `by: supervisor`, drain mode; the operator's `run_pause` takes mode, reason and until) | `retry` |
| `supervisor_run_abort` | Aborts the run | `retry` |
| `supervisor_context_append` | Adds a note delivered to every new agent attempt; overrides the node template and run instruction on conflict | `retry` |
| `supervisor_interrupt_attempt` | Kills a wedged running attempt (one `node`, or all) so ordinary retry and fallback proceed; the run continues | `retry` |
| `supervisor_rebind_profile` | Rebinds a node's profile mid-run when its agent is wedged; re-runs the trust gate; follow with `supervisor_node_retry` | `rebind` |
| `supervisor_patch_playbook` | Patches the playbook for the current run (new patch version, run migrated) or for next runs | `patch_playbook` |

The rest of this section covers how supervision works. A supervisor's authority is its capability set
(`supervisor.policy.capabilities`) on those token-bearing tools. The background
supervisor agent that `apb run --supervise` spawns gets
`APB_MCP_ROLE=supervisor` in its environment; an `apb mcp` started under it
(agents pass their environment to their MCP servers) serves only the
`supervisor_*` tools, the read-only tools and `run_answer`, whose `run_id`
path (answering as the human) it refuses. The operator's run control
(`run_stop`, `run_pause`, `run_resume`, `review_decide`, `run_intent_resolve`), authoring and run starts take no
token, so they are not offered to a supervisor. One is worth naming regardless, because its polling contract is easy
to get wrong: `supervisor_wait_event { token, after_seq, timeout_ms }` blocks
until the run's next wake, a new human_review gate, the end of the run, or a
timeout, whichever comes first. Pass `after_seq` as the response's
`next_after_seq` (omit it on the first call), so you walk the event stream
forward instead of re-scanning wakes you already handled. `reason` says why
it returned: `wake`, `review` (relay `pending_review`), `ended` or `timeout`.
`timeout_ms` bounds the block (default 50000, max 1800000). Every return is a
model turn for the supervisor, so pass the largest value the host's tool-call
limit allows: the server refreshes the supervisor heartbeat while it blocks
(so a long wait never reads as a lost supervisor) and sends progress
notifications every 15 s when the call carries a progress token. On `timeout`,
just call again. A park wake may carry `triage: {action, p, confidence,
looping_p, provider, model, applied?}`, a decision model's recommendation
(only when the machine's `decisions.yaml` puts `supervisor_triage` in advise
or enforce; `applied: true` means the engine already posted the retry). A
`pending_review` may carry `recommendation: {option, p, confidence,
provider, model, calibrated, applied?}`, advisory and never preselected (see
DECISIONS.md). A wake's `detail` is capped at its last 16 KiB
(`detail_truncated: true`); `supervisor_run_inspect` has the full output.
`supervisor_run_inspect` itself elides texts over 512 bytes inside `events`
(they repeat `outputs`, `context` and `wakes`); pass `full_events: true` for
the raw journal.

An interactive `agent_task` node (`interactive: true`) can park a run on a
question mid-attempt; `run_status`'s `pending_question` (`{ node, question,
options, answer_by, asked_at }`, `null` when nothing is pending) and
`progress.waiting_kind: "question"` report it, and `supervisor_wait_event`
raises a wake the moment it is asked. The node's `answer_by` sets who may
resolve it, and this is a contract for a supervisor agent, not just a
capability check: for `answer_by: human`, relay the question to the user
verbatim, in the user's chat language, and post back their answer to
`run_answer` verbatim - never answer such a question with the supervisor's
own judgment. A supervisor that tries anyway is refused: `run_answer`'s
supervisor-token path against an `answer_by: human` node returns an error
instructing it to relay the question instead. For `answer_by: supervisor`,
the supervisor may answer directly from its own judgment, and should still
escalate to the user when unsure rather than guess.

Each supervisor tool requires a capability the run's `supervisor.policy.capabilities`
grants; the default when the key is absent is all of them
(`observe`, `retry`, `rebind`, `patch_playbook`). `observe` covers reads
(`supervisor_wait_event`, `supervisor_run_inspect`, `supervisor_report`);
`retry` covers in-run control-flow interventions (`supervisor_node_retry`,
`supervisor_run_continue_from`, `supervisor_run_pause`, `supervisor_run_abort`,
`supervisor_context_append`, `supervisor_interrupt_attempt`); `patch_playbook`
gates `supervisor_patch_playbook`.

<!-- issue #192: forward patches -->
`supervisor_patch_playbook { token, yaml, classification, scope?,
continue_from?, rationale?, evidence? }` has two scopes:

- `current_run` (default): a patch version of the run's active version that
  the run migrates onto, continuing from `continue_from` (required). Only
  nodes the run will (re-)execute may change (spec 10.3). `classification`
  is `improvement` or `workaround`; the run's success promotes an
  improvement per `promote_supervisor_patches`.
- `next_runs`: a forward patch for later runs. It may change any node,
  executed or not; nothing migrates, the run keeps its version, and nothing
  is journaled into it. The version becomes the playbook's candidate, which
  the next starts without an explicit version run as trials
  (`supervisor.policy.trial_candidates`) until a trial promotes or rejects it
  (see HOWTO-authoring, "Supervisor policy"). It is allowed while the run is
  live and up to 30 minutes after it ended, with the run's supervisor token.
  `classification` must be `improvement` (`workaround_refused` otherwise);
  `rationale` and `evidence` (a list: journal seqs, node ids, durations) go
  into the version's provenance (`meta/<version>.yaml`, with `created_by:
  supervisor`, `run_id`, `classification`, `scope: next_runs` and
  `base_version`). The answer is `{ version, scope, base_version, candidate:
  true, replaced_candidate }`. Refusals name a code: `window_closed` (also
  30 minutes after the last journal line of a run whose driver died),
  `max_patches` (`max_patches_per_run` counts both scopes), `stale_base`
  (the run's version is neither `current` nor the candidate on trial),
  `goal_changed`, `effects_changed` (declared or inferred effects, `secrets`
  included), `irreversible_added`, `trust_fields_changed` (`requires`, the
  `supervisor` block, `defaults.host_decisions`, `defaults.retry_advice`,
  `worktree`, connector grants, sub-playbooks), `schema`, `invalid` (the
  validator, a frozen playbook). Binding another profile is allowed: the run
  gate checks the candidate's profile bundles on their own.

A run that was a candidate trial carries `candidate_trial: { version,
verdict, reason? }` in `run_status` (`verdict`: `running`, `passed`,
`promoted`, `rejected` or `undecided`), and `playbook_get` names the current
candidate (`candidate: { version, provenance }`).

Candidate trust: the candidate inherits the trust of `current`, the way an
in-run supervisor patch runs under the trust of the version its run started
on (it passed the definition guard and its lineage reaches `current`). A
`playbook_run` without a version runs it, with no acknowledgement, when
`current` is approved and the candidate's profiles, connectors and
sub-playbooks pass the gate; the start response then carries
`candidate_trial: "<version>"`. Otherwise the start falls back to `current`
and carries `candidate_skipped: "untrusted"` (or `"refused: <policy>"`); a
trust refusal of `current` itself names it too. `acknowledge_untrusted`
never covers an untrusted candidate (nor does a CLI or dashboard start);
pass the candidate's `version` to run it anyway. `run_status` repeats
`candidate_skipped` for such a run. A version a person saves or promotes
ends the trial (`superseded`), and a candidate whose lineage no longer
reaches `current` is dropped at the next start.

`supervisor_node_retry` and `supervisor_run_continue_from` also act while the
run is parked on an undecided `human_review` gate, the moment a supervisor
often notices that an earlier node went wrong: the driver withdraws the open
review (a `review_withdrawn` event; the gate is no longer pending and the
decision surfaces refuse it), moves to the named node, and asks for the review
again when the gate is reached anew. A directive to a node behind a
person-only or approving gate no decision passed is refused instead
(`directive_refused`, see "Approvals and person-only gates"); a node before
the gate, the producer of what it approves for one, is always allowed. A `supervisor_patch_playbook` queued behind
such a directive is applied right after it.

`rebind` gates `supervisor_rebind_profile { token, node, profile, scope?,
acknowledge_untrusted?, reason? }`, the sanctioned escape hatch for switching a
node's executor profile mid-run when its bound agent is wedged (a service that
hangs on every attempt). Per-node executor bindings are pinned in the immutable
run manifest, so a playbook patch that only swaps a node's profile does not move
the running binding; this tool does. It re-runs the trust gate for the NEW
profile bundle exactly as run start does (an unapproved bundle is refused with
`untrusted_profile_requires_acknowledge` unless `acknowledge_untrusted: true` is
set after user confirmation; a missing profile with `profile_unresolved`),
journals the accepted rebind as a `profile_rebound` event, and changes the
node's effective binding for future attempts through a journaled overlay while
leaving the original manifest intact as the record of what the run started with.
The verified bundle is pinned and re-checked from the run snapshot when the drive
applies it, so any drift between gate and apply is refused (`rebind_rejected`).
It is its own capability because it is strictly larger than a retry, so a policy
can grant `retry` without granting `rebind`. The usual sequence is
`supervisor_rebind_profile` then `supervisor_node_retry`: the next attempt picks
up the new profile.

### Instruction source precedence

An `agent_task` (and finish-with-prompt) attempt assembles instructions from three sources: the node template (`prompt` in the playbook), the run-level `instruction`, and applied supervisor notes from `supervisor_context_append`. The engine appends the run instruction and the supervisor notes to the rendered template as explicit trailing sections on every new attempt, so both reach the executor even when the template references neither `{{run.context}}` nor `{{run.instruction}}`; the run instruction lands in its own `## run instruction` section and the notes in a trailing supervisor notes block. When the template does reference `{{run.context}}`, the context already leads with the `## run instruction` section, so the trailing copy is left out and the instruction appears exactly once; applied notes also appear inside the context, next to their trailing block. On conflict the engine frames the higher sources as overrides: supervisor notes override the run instruction, and the run instruction overrides the node template's boilerplate. The notes block header and a short trailing `## instruction precedence` section state this order explicitly; neither re-embeds the full instruction text. When both the run instruction is empty and no notes are applied, the prompt is left byte-unchanged (no spurious framing).

## Asynchronous run model

A run can take minutes, while some hosts have a short timeout on a single
tool call (for example, ChatGPT Apps at around 60 seconds). That's why
`playbook_run` supports a non-blocking mode:

- `playbook_run` with `background: true` starts the run in the background and
  returns `run_id` **immediately**, without waiting for completion.
- The client then calls `run_wait { run_id, timeout_ms }`, which blocks
  server-side and returns only when the run finishes (`reason: finished`),
  needs input (`needs_input`, with `needs` naming the channel, `question`,
  `review`, `supervisor` or `host_task`, and the matching `pending_question`,
  `pending_review`, `pending_supervisor` or `pending_tasks`), is paused or driverless (`stopped`), or `timeout_ms`
  runs out (`timeout`: call it again). Do not poll `run_status` in a loop:
  every call is a model turn that re-reads the whole conversation plus every
  node output, while `run_wait` costs one turn per decision. `timeout_ms`
  defaults to 50000 (under the strictest ~60 s host limits) and goes up to
  1800000; pass the largest value your host allows. Progress notifications go
  out every 15 s when the call carries a progress token. A gate must stay
  pending for 1.5 s before `run_wait` reports it, so a wait right after
  `run_answer` or `review_decide` does not return the gate just answered.
- If the run hits a human_review node, the client resolves it via
  `review_decide`, and the run continues. At a publish node it first shows
  the person `pending_review.publish`, the exact plan, and passes its
  `nonce` only after they agreed (see `docs/PUBLISH.md`).
- If the run hits an interactive `agent_task` node that asked a question
  (`run_status.pending_question` non-null), the client resolves it via
  `run_answer`, and the run continues.

Without `background: true`, behavior is unchanged: `playbook_run` blocks
until completion and returns the result. This remains the default for
backward compatibility.

The CLI has the same shape for an agent that drives apb through a shell:
`apb run <id> --detach` prints the run id and returns at once, and
`apb wait <run_id> [--timeout SECS]` blocks until the run finishes, needs
input or stops. Run `apb wait` as one background command and act on its exit
code (0 succeeded, 1 failed or aborted, 3 needs input, 4 paused or
driverless, 5 timeout); no status polling, no tokens while it blocks. Exit 4
for a paused run prints the pause (reason, who, since, until) and lists the
gates (a review, a question, host tasks) that stay open across it; the pause
comes first because nothing answers a gate while the run holds no driver.
The same holds for `run_wait`: `reason: stopped` carries a `pause` object
and the usual `pending_*` fields. A plain
`apb run <id>` also blocks, but it cannot report a gate: it just keeps waiting
until someone answers it.

## Next actions

`run_status`, `run_wait` and `run_report` say what the run is ready for:
`next_actions` lists one entry per open wait of the run and of its live
sub-playbook runs (a question, a review, a publish gate, a host task, a
supervisor decision, a `wait` node, a deferred retry, a pause, a release or
a dead driver; on a finished
run, each send nobody can tell went out, the repair of a failed run and
the report), `primary` is the
index of the one to lead with, and `stop` is one verdict over all of them:
`finished`, `needs_input`, `stopped` or `progresses_by_itself`. Each entry:

- `code` (`answer_question`, `decide_review`, `decide_publish`,
  `submit_host_task`, `supervisor_retry_node`, `supervisor_continue_from`,
  `supervisor_abort`, `resume_run`, `resume_with_budget`, `retry_now`,
  `resolve_intent`, `wait_again`, `patch_playbook`, `rerun_from_run`,
  `read_report`) and `run_id`: the run it acts on, a child's id for a
  child's wait; a failed run lists `patch_playbook` (a project or a
  global run that did not read external data: `playbook_update` with `id`
  and `scope` given, `yaml` to fill and `scripts` optional; on the CLI
  `apb update --scope=<scope> <id> <file>`), `rerun_from_run`
  (`playbook_run` with `continued_from`) and `resume_run` with
  `from_node`, after any send to resolve (see "When the run ends failed"
  in `docs/HOST-INTEGRATION.md`);
- `tool` and `arguments`: the tool that takes it and the arguments it
  carries, `request` among them for a question or a review (pass it back
  unchanged: an answer to a request that a later round replaced, or that
  already has an answer, is refused as a conflict); `fill` lists what you
  supply (`options` and `default` for a choice, `hint` for free text, and
  `token` for a supervisor tool);
- `principals`: whom the run takes it from (`person`, `operator`, `host`,
  `supervisor`; `person` alone for a person-only gate),
  `available_to_caller` and `caller_refusal` for this session (a code from
  a closed list: a supervisor session takes only the supervisor's actions,
  a person-only gate refuses this server, a run step never takes its own
  run's; see Approvals and person-only gates below), `person_only` on a
  gate only a person decides, and
  `relay_to_person` when you pass the choice to your person rather than
  make it;
- `ready` and `not_ready`, `auto` (what happens without anyone: `at` with
  `at_ms`, `outcome` and `assured`, or `frozen` with `remaining_ms` while
  the run is paused; a pause with `until` is a resume attempt, never
  assured), `unattended` (what an unattended run does at this wait, on
  every run, attended or not: `proceeds` with `auto`, `decides` with
  `option`, `answers_default`, `fails_run` with `code`, or
  `refused_at_start` with `code`; absent where the mode changes nothing,
  such as an operator pause), and `reason`, one line.

An action never carries a param value or a token; a nonce appears only on
the publish gate or the bound review gate it answers, and every text is redacted with the secret
values of the run it acts on. The tool that takes an action checks
everything again, so an action shown as available can still be refused. A
start that is refused before a run exists answers `start_actions` beside
`policy_refusal` (`playbook_run`, `playbook_execute_plan`): `code`
`confirm_irreversible_start` (with the consent nonce, a person only),
`acknowledge_untrusted` or `fix_requirement` with a `remedy`
(`approve_digest`, `provide_param`, `install_agent`, `set_env`,
`run_doctor`, `manual`). `playbook_adopt_report`'s `fit` and the catalog's
`fit: true` entries carry the same `start_actions` for what a start would
need.

## Approvals and person-only gates

A `human_review` may declare `approves: { results: [<node>...] }`: its
request is bound to the latest stored result snapshots of those nodes, and
a later node with `requires_approval: { gate: <review> }` starts only on an
approval of exactly those bytes (docs/HOWTO-authoring.md "Approving exact
results", docs/GUARDRAILS.md "Approvals and person-only gates").

- **Reading.** `pending_review.binding` (in `run_status` and `run_wait`;
  `run_report` has it at `progress.pending_review.binding`) lists the bound
  snapshots (`node`, `execution`, `item`,
  `settlement_seq`, `snapshot_id`, `incomplete`, `redacted`, `omitted`),
  the named nodes with nothing to bind (`missing`: `not_run` or
  `no_snapshot`; approving does not approve them) and the binding `nonce`.
  `run_results` and `run_result_read` show the snapshots themselves.
- **Deciding.** Show the person what the binding names, then pass
  `review_decide` with the approving option and `nonce`. A missing nonce is
  refused naming the binding; a nonce of an earlier request is a conflict
  that names the current one (a loop asks anew, even when the snapshots are
  the same); a non-approving option needs no nonce.
- **What fails later.** A node whose approval check fails finishes failed
  with `approval_missing`, `approval_stale`, `approval_snapshot_unreadable`,
  `approval_incomplete`, `approval_unverifiable` or, for a publish node,
  `approval_mismatch`, before any attempt: when its visit is admitted and
  again as each execution begins (a resume after a pause, a deferred retry,
  a list item). An approval never replaces the
  publish consent.

A gate with `person_only: true` (`pending_review.person_only`) is decided
only through a person's channel: `apb review` at an interactive terminal
after the typed confirmation, or the dashboard with a signed-in session.
This server is never one: `review_decide` answers a tool error `refused
(agent_channel): ...` naming both ways (`run_step` when the server runs
inside a run step), and nothing is queued. `run_wait`'s `instruction` at
such a gate says to ask the person to decide at a terminal
(`pending_review.how_to_decide`) or on the dashboard, never to call
`review_decide`, then to wait again; its next action has `principals:
[person]`, `available_to_caller: false` and `caller_refusal:
agent_channel`.

With a passkey enrolled on the machine, MCP `review_decide` on a
person-only gate or an approval is refused as `passkey_required` and the
person decides on the dashboard, with a fresh assertion bound to the run,
the gate, the request and the option. Without one, behavior is as
documented here; `apb doctor` shows a warning row recommending `apb
passkey enroll` (docs/GUARDRAILS.md "Passkeys on person-only gates and
approvals").

From inside a run step (`APB_RUN_ID` or `APB_HOST_TASK` in the server's
environment), `review_decide`, `run_answer` for a question a person
answers and `run_intent_resolve` refuse the step's own run tree with
`run_step_own_run`, on every gate: the run, its ancestors and every
descendant of them, siblings included; a tree that cannot be read whole
refuses the step too.

A dashboard key from `apb server key issue` is a person's credential:
whoever holds it can sign in to the dashboard and decide a person-only gate
there, so the HTTP `bearer_key` refusal guards against mistakes only. Never
hand a key to a host agent or a script that must not decide person-only
gates. `supervisor_patch_playbook` (either scope) refuses a patch that
weakens a person-only gate or an approval (`approval_weakened`); an in-run
patch also when it changes where an option of such a gate routes, or
continues past such a gate no passing decision of the current visit
answered. The same check holds `supervisor_run_continue_from` and
`supervisor_node_retry`: a directive past such a gate is refused, journaled
as a `supervisor_action` `directive_refused`, and the run stays where it
was (an open request stays open). `run_resume` with a `from_node` past such
a gate is refused with `agent_channel` (`run_step` inside a run step): only
a person resumes past it, at a terminal or on a signed-in dashboard
(docs/GUARDRAILS.md "Moving a run past a gate").

The `caller_refusal` codes, the same on MCP, the HTTP API and the CLI:
`read_only_server`, `supervisor_only`, `relay_to_person`,
`not_this_caller`, `agent_channel`, `run_step`, `no_terminal`,
`keyless_dashboard`, `bearer_key`, `run_step_own_run`, `passkey_required`
(meanings in
docs/GUARDRAILS.md "Caller refusal codes").

## Unattended runs

`playbook_run { unattended: true }` starts a run nobody watches, such as a
CI job. Every wait the playbook gives no unattended outcome ends the run
`failed` at once, with `failure_reason` `hitl_required: ...` naming the
node, and no failure route is taken: a `human_review` without
`unattended: { decide: <option> }`, a publish gate, a question without a
`default_answer`. A review with `unattended: { decide }` is decided with
that option (its `review_decided` says `decided_by: unattended`, which is
never a person's consent), a question with a default is answered with it,
a budget pause fails the run with `budget_exhausted`, and a billing pause
(billed or unknown-basis agent work the run's record does not cover)
fails it with `hitl_required` naming the node it held. Child runs
inherit the mode, and a resume never changes it.

The mode grants nothing. Trust, the irreversible consent and the launch
policy are asked as for any start. A start that also passes `execution:
"host"` (or resolves to host execution from the project's settings) or
`supervise: "self"` is refused before any run file exists, with
`policy_refusal` `unattended_unsupported` (`requirement` `cli_execution`,
`autonomous_mode`, or `unattended_caller` for a start from a run step of an
attended run, and a `detail`) and a `fix_requirement` start action with
a `manual` remedy.
An unattended run never falls back to host tasks. `run_status` carries
`unattended: true`, and every next action says what the mode does at its
wait (`unattended`, see Next actions above). The same start is `apb run
--unattended` and `POST /api/playbooks/{id}/run` with `"unattended": true`;
`GET /api/runs/{id}` carries `unattended` (only when true) and
`read_only`.

## Host execution mode

`playbook_run` with `execution: "host"` runs a playbook without any agent
CLI: every agent step becomes a host task the calling session executes with
its own subagents. `run_wait` returns `needs: host_task` with
`pending_tasks` (`run_id`, `task_id`, `node`, `attempt`, `prompt` with the
report contract, `role_prompt`, `prompt_path` and `role_path` (the absolute
paths of the same texts: the host tells its subagent to read them instead of
copying the prompt; `inline_prompt: false` on `run_wait` or
`supervisor_wait_event` then drops the inline texts), `skills`, `workdir`, `env`, `outputs`,
`deadline`, `model_hint`, `hint_source`, `fallback_of`, `hint_note`,
`execution_note`,
`requested_at`); the session runs each with its own subagent tool, never by
launching an agent CLI (the execution contract every task carries as
`execution_note`, stated once in `docs/HOST-INTEGRATION.md`), and submits its final
reply with `run_task_submit` (optionally with the `model` it ran on, which
`run_status` `attempt_models` then shows against the profile's), then
waits again. A task may ask bounded decisions of the configured providers
with `decision_ask` (or `apb decide`): that is not running the task
elsewhere. `model_hint` is advisory only: the model the profile declares for a
fallback entry or a routed tier; `hint_source` names the chain step and
`fallback_of` what closed the previous one, so a fallback task reads as a
declaration, not as the model that did the work. `run_status` carries the run's `execution` block (absent on a `cli`
run started without the host fallback and without a person-only gate or an
approval; on such a guarded run it carries `guarded: true` and the `mode`
stays the base mode, `cli` or `host`) and `pending_tasks` only while a task
waits (absent, never null or empty, in `run_status`, `run_wait` and
`supervisor_wait_event` alike), and `supervisor_wait_event` returns
`reason: host_task` with `pending_tasks` for a session that supervises its
own run. The TIER0 instructions carry none of this (their byte budget is
spent, and a test pins them byte for byte); the protocol lives in the tool
descriptions of `playbook_run`, `run_wait` and `run_task_submit` and in
`playbook_howto`. A background or supervised `cli` run a session starts also
hands a single step to it as a host task when none of the step's CLIs can
start (`execution_fallback`). `docs/HOST-INTEGRATION.md` has the whole
protocol, when an agent should choose the mode, and the fallback's
switches.

## Run outcome

`run_report` answers what a run did and how much of that anyone checked, as
`outcome`:

- `headline`: one line, such as `Run succeeded; 2 of 3 checks passed; 5 not
  verified; needs a look (1 finding, 1 warning)`.
- `done`: the steps that succeeded (start and finish aside), the commits per
  node (with how many lack an `Apb-Run` trailer for this run or name another
  run), the connector writes that went through, per function, and the sends
  apb's lookup found or a person confirmed went out.
- `verified`: what the engine itself checked, each `{ source, subject,
  result, detail?, basis, freshness? }`. `basis` says what decided it:
  `executed` (a command apb ran: a script criterion, check or baseline
  source), `read` (a connector response or the run's own journal),
  `agent_text` (a marker or an output field the agent wrote, so the
  agent's own word) or `model` (a judge item check). `freshness` is
  `{ state, reason? }` for a check a later node could change: `current`,
  `stale` (a file in the check's declared `scope` changed after it ran) or
  `unknown` (a node that can act ran after it or was still running when
  it passed, and the check declares no scope, no finish compared the tree
  again, or the pass was restored from the node cache); absent for a
  failed result, a goal criterion, a baseline comparison, a marker and a
  check an older apb bound to nothing. A pass that is not `current` is not counted
  as passed in `headline` (`0 of 1 check passed, 1 not current`); see
  "Success checks" in `docs/HOWTO-authoring.md`. `source` is `goal` (a script, marker or list criterion,
  `result` `passed`, `failed` or `error`), `success_check` (a node whose
  `success_check` passed), `baseline` (a compared observation, `result`
  `met` or `not_met`) or `item_check` (a list node's item check once an
  item was processed: `result` `passed` when no item needs a look, else
  `failed`, and a detail such as `41 of 43 items passed, connector
  asana.get_task`).
- `unverified`: what nobody checked, each `{ kind, subject, detail? }`.
  `kind` is `manual_criterion` (a person confirms it), `self_reported_node`
  (an `agent_task` that succeeded with no `success_check`: its own report is
  the only evidence), `goal_not_checked` (the run ended before a finish
  node), `unknown_call` (a connector write that timed out, hit a network
  error or a server error: whether it changed anything is not known; for a
  send-once function one gap per send intent, whose detail names the intent
  and `apb intent resolve --sent|--not-sent <run> <si-id>`, also for a send
  whose process died before its call was recorded, and none once a replay,
  apb's lookup or a person settled it; a replay that did not go out leaves
  the send it repeated open),
  `incomplete_response` (a connector response cut short), `inbox_gap`
  (unread inbox events lost to retention), `output_truncated` (an attempt's
  output was cut), `baseline_unknown` (an observation that could not be
  compared, or a check with no after snapshot in a run that ended),
  `item_needs_look` (a list item its check, its step or its send left for a
  person; `subject` is `<node>/<item id>`, the detail says why; at most 30,
  then one `and N more` entry) or `self_reported_items` (a list node with
  no item check whose items passed on the agent's own report).
- `lists`: per list node `{ node, total, processed, passed,
  passed_with_note, needs_look, check? }`, where `check` says how each item
  was checked (`connector asana.get_task`, `script scripts/x.sh`, `output
  blocking equals 0`, `judge`) and is absent for a list without a check;
  absent for a run without a list. The text rendering prints one line per
  list right under the headline.
- `findings` and `warnings`: as in `notes` above.
- `baseline`: the baseline check told as `problem` (what the before snapshot
  found), `change` (each observation before and after, its rule and verdict)
  and `goal_reached`, which comes from the goal criteria only (every checked
  criterion passed and no manual one waits) and is absent when they cannot
  tell. A baseline shows the change; it never decides the goal.
- `agent_summary`: the finish node's answer, the agent's own account,
  labelled as not checked.
- `needs_look`: as in `runs_list`. Only a baseline regression, findings,
  warnings, unknown sends (`unknown_sends`) or list items that need a look
  (`list_items`) set it, read from the journal alone; a failed run says so
  in its status instead. Resolve an unknown send
  with `run_intent_resolve` after asking the user.

`apb runs <id>` prints the same outcome as text, and `apb runs` marks a run
that needs a look.

## List nodes

A node with `list:` runs its step once per item and keeps every item's
state in the journal (HOWTO-authoring, "List processing"). `run_status` and
`run_report` carry those states as `lists`, one entry per list node that
started a visit (its latest visit), absent for a run without a list:

- `node`, `title` (when the node has one);
- the counts `total` (items after the filter), `processed` (`passed` plus
  `needs_look`), `passed` (with a note included), `passed_with_note`,
  `needs_look`, `pending` and `running`;
- `batch` (the batch running or last run, from 1) and `batches` (how many
  the visit needs at its batch size);
- `items`, each `{ id, state, round, verdict?, note?, reason?, attempts }`:
  `state` is `pending`, `running`, `passed` or `needs_look`; `round` counts
  the re-runs after a rejection (0 for the first run); `verdict` is the
  check's last word (`accept`, `accept_with_note`, `reject`); `reason` says
  why an item needs a look (`rejected`, `check_unknown`, `unknown_send`,
  `failed`, `item_too_large`); `attempts` counts the item's attempts in the
  visit.

`run_status` keeps the counts whole but lists only the items that need a
look, at most 50 per list, so a status read on a 500-item list stays small;
a list with more carries `items_truncated`, the needs-look items left out.
`run_report` lists the items in list order, at most 500 per list; a list
with more carries `items_truncated`, the count left out, and `apb runs
<id> --items` prints them all. The dashboard run detail carries the same
`lists`, the progress report carries the counts per list, and `apb runs
<id> --items [--node N] [--state pending|running|passed|needs_look]`
prints one line per item. An item whose unknown send blocks it is resolved
like any other send, with `run_intent_resolve` after asking the user.

## Detached runs, resume, and stop

A run started via `playbook_run` with `background: true`, via
`supervise: "self"`, or via `run_resume`, is handed to a separate DETACHED
driver process (spawned from the current `apb` executable, stdio nulled) that
survives the calling MCP session: the run keeps going even if the chat
session, or the `apb mcp` process that started it, exits. That process writes
`runs/<id>/driver.pid` while it drives the run and removes it on a clean
exit; `run_status`'s `driver_alive` field reports whether that pid is
currently alive (`null` when no driver ever claimed the run, for example a
run driven synchronously in-process).

`run_resume` does not wait for the resumed run to finish. It computes the
resume decision, hands the run to a detached driver, and returns an ack right
away:

```json
{ "run_id": "...", "resumed_from": "some_node", "reason": "interrupted_restart", "detached": true }
```

`resumed_from` is the node id the run resumes at; `reason` is one of
`interrupted_restart` (exactly one node was cut off mid-execution and
restarts), `advance_past_finished` (nothing was interrupted; the run
continues past the last finished node without re-running it),
`parallel_fallback` (two or more branches were cut, so the run restarts from
the last finished node), or `explicit_from_node` (the caller named
`from_node`). A `from_node` resume (unlike an automatic restart of
interrupted work) re-runs that node and everything only downstream of it: `run_events` shows the revival as `nodes_revived`
(`from_node`, `nodes`), a join fed by its branch waits for it again, and each
write-off this undoes is a `join_input_revived` (`node`, `sources`,
`from_node`). `run_status` keeps the earlier results of the revived nodes
until they run again. Follow it with `run_wait` the same
way you would for a `background: true` run.

When the run still has an unapplied stop in its control queue, the ack also
carries `"stops_on_pending_abort": true` and a `note` saying so. Control
commands are consumed in order, so that resume applies the stop and the run
stops again without executing anything; call `run_resume` once more to
continue past it. This is what the stop, note, resume recovery pattern looks
like from the tool side.

`run_stop { run_id }` posts an abort. If a live driver owns the run, that
driver's watcher interrupts the in-flight node and its own drive loop writes
the terminal event (`outcome: "signaled_live_driver"`). If nothing is driving
the run any more, `run_stop` finalizes it itself
(`outcome: "finalized_dead_run"`). If the run was already terminal, nothing
is written (`outcome: "already_terminal"`). `apb stop <run_id>` is the CLI
equivalent; `apb doctor --run <id>` diagnoses a run's process state read-only
(open attempts and their pid liveness, the driver and workdir-lock holders,
unapplied control entries).

## Pause and resume

`run_stop` ends a run. `run_pause` (CLI `apb pause <run_id>`, the dashboard's
Pause button) stops it for a while and keeps everything: the run continues
later from where it was, and finished nodes never run again.

```text
apb pause <run_id> [--drain | --now] [--reason <text>] [--until <time|duration>] [--keep-lock]
```

`run_pause { run_id, mode, reason, until, keep_lock, workspace }` takes the same
arguments (`mode` is `drain` or `now`). It is an operator tool: it works on any
run, needs no supervisor token, and is not offered to a supervisor agent
(`supervisor_run_pause` is the supervisor's own, journaled with
`by: supervisor`).

- **`drain` (default).** No new node or batch chunk starts; running nodes
  finish. The run reads `running` with a `pause` object whose `pausing` is true
  until nothing runs, then `paused`; the driver exits, so a paused run holds no
  process and a reboot does not lose it.
- **`now`.** Running nodes are interrupted: scripts get SIGTERM to their
  process group, a grace period (10 s) and then SIGKILL; agents are killed the
  same way and keep their session id. The interrupted nodes run again on
  resume, and the interruption is not a failed attempt (no retry is spent).
- **`until`.** An RFC 3339 time (`2026-10-16T08:00:00Z`) or a duration from now
  (`90m`, `2h`). A small detached waker resumes the run then. A reboot kills the
  waker; `apb resume --all` resumes runs whose `until` has passed (see
  `docs/DEPLOYMENT.md` for a boot unit).
- **The wait park.** A timer wait in a run that may release, with more than a
  minute of the timer left and nothing else to run, pauses the run on its own:
  the pause reads `paused` with cause `wait` and the line "waiting on timer
  `<node>` until <T>"; no driver and no agent run, and the small pause waker
  resumes the run when the timer is due (`apb resume --all` after a reboot). A
  resume before `until` parks the run again for the time left. A pause or a
  stop of such a run works as on any paused run, also one sent while the run
  is about to wait on its timer.
- **`keep_lock`.** The working-tree lock is released while paused so another
  run can use the tree; `keep_lock` holds it for the paused run (`apb doctor`
  lists it, `apb stop` of the run releases it).
- Pausing a paused run updates its reason and `until`; pausing a finished run
  is an error. Gates are unchanged: a review, question or host task that was
  open stays open, and a host-task reply submitted while paused is stored and
  applied on resume.
- **Clocks freeze.** Node and host-task deadlines, wait-node timers, question
  timeouts, the eval deadline, `expected_duration` comparisons and the run and
  node durations in `apb stats`, `run_report` and the retro leave the paused
  time out. A playbook can read `{{run.active_elapsed_seconds}}` for its own
  budget. A wait park is not paused time: the wait's timer keeps running.

`run_status`, `run_wait` and `runs_list` (and `apb runs`, the dashboard) carry
the pause as a `pause` object: `reason`, `by` (`operator`, `supervisor` or
`engine`), `mode`, `since`, `until` (epoch milliseconds), `keep_lock` and
`pausing`. `apb runs` appends `paused (reason, by, since, until)` after the
status column, or `pausing (...)` while a live driver drains.

`run_resume` (and `apb resume <run_id>`) continues a paused run. Before its
`until` that is an early resume: the ack carries `"resumed_early": true` and
`pause_until`, and the CLI prints `resuming early`. `apb resume --all` resumes
the runs of the workspace a lost driver or a passed `until` left waiting
(runs reading `running` with no live driver, paused runs whose `until` has
passed), skipping sub-playbook children, which follow their parent; a driverless
run the run gate refuses is journaled `paused (driverless)` so `apb runs` does
not show it as `running`. The dashboard has the same buttons:
`POST /api/runs/{id}/pause` and `POST /api/runs/{id}/resume`, which goes
through the run gate and the irreversible-consent check like `run_resume`.
A resume is refused while another live run holds the busy lock of the run's
working tree (or another paused run keeps it with `keep_lock`): `run_resume`
returns the conflict, `apb resume` exits 2 with `workdir busy`, the dashboard
endpoint answers 409 `{"error": "workdir_busy", "detail": ...}`, and the run
stays paused. A waker whose `until` arrives while the tree is busy keeps
waiting and resumes the run once the lock frees, and `apb resume --all`
leaves such a run as it is for a later pass.

## Run budget

A run's `budget` (the playbook's `budget:` block, or the `budget` argument of
`playbook_run` and `playbook_execute_plan`, which overrides it per field)
pauses the run before an agent or `playbook` node whose median spend in
comparable runs no longer fits what is left. The rules, the estimate and the
limits are in "budget" in `docs/HOWTO-authoring.md`.

```json
{ "id": "triage-and-fix", "budget": { "tokens": 400000, "usd": 4.0, "on_no_estimate": "ask" } }
```

- **`budget_needs_decision`.** With `on_no_estimate` `ask` (the default), a
  gated node with no estimate in a dimension the budget limits (a node with
  token history only, under a dollar limit, included), and no
  `on_no_estimate` in the argument, the start is refused instead of run: `{ "error":
  "budget_needs_decision", "unestimated": [...], "estimate": {...},
  "options": ["pause", "continue"], "instruction": ... }`. Ask the person
  whether the run pauses before such a node or runs it, then call again with
  `budget.on_no_estimate` set to the answer. `invalid_budget` refuses a zero
  or negative amount, an unknown policy, `on_no_estimate` alone without
  any limit, and a set and a raise of the same dimension in one resume.
- **Answers.** Every start answer (`playbook_run` in each mode,
  `playbook_execute_plan`) carries `estimate`: the run figures the run
  started with (`comparable` counts, `time`, `tokens`, `cost_usd`, each a
  median with a range, `unestimated`, `unestimated_tokens`,
  `unestimated_cost`, `note`) and a `summary` text (the pre-start check's
  estimate, kept as the run's snapshot, so the history is read once), and
  `budget` when the run has one; `warnings` names a dollar limit no
  comparable attempt can weigh (no cost reported) and an estimate over a
  limit. `run_status` and `run_wait` carry the same `estimate` and `budget`:
  `limit`, `on_no_estimate`, `source` (`playbook`, `run` or `resume`), per
  limited dimension `tokens` and `usd` with `spent`, `unknown_attempts`,
  `imputed` (the estimate for the attempts that reported nothing) and
  `remaining`, `sets`, `paused` (the `node`, `batch`, `basis`, `need` and
  `remaining` of the budget pause holding the run) and `waiver`.
  `playbook_get(estimate: true)` and `playbook_prepare_run` (as
  `plan.estimate`) give the estimate before a start, per node too.
- **A budget pause.** The run's `pause` has `cause: "budget"` and `by:
  "engine"`. `run_wait` returns `reason: "stopped"` with `budget` and a
  `next` that says to ask the person whether to raise the budget, set a new
  one or let the paused node run once.
- **`budget_paused`.** A plain `run_resume` of such a run is refused with `{
  "error": "budget_paused", "detail": ..., "budget": {...}, "next": ... }`.
  Resume it with `budget: { raise_tokens, raise_usd, tokens, usd,
  on_no_estimate, once }`: a raise adds to the limit in force, `tokens` and
  `usd` set a new one, `once` lets the paused node run once over the budget.
  Only a person changes a budget: a `run_resume` with `budget` is answered
  first with `{ "error": "budget_change_requires_confirmation", "change":
  ..., "budget_nonce": ..., "instruction": ... }`; show the person the
  change and, if they agree, call again with the same `budget` and
  `confirm_budget` set to `budget_nonce`. The nonce binds the change to the
  run and its pause; it is not a secret, so this makes you ask, it does not
  prove a person answered. A run a supervisor agent watches refuses budget
  changes here (`budget_change_refused`): a person uses `apb resume` or the
  dashboard. The change is journaled with the resume's `run_resumed` only
  once the resume is admitted, so a refused resume changes nothing. A
  running run's budget does not change (pause it first).
- **HTTP.** `GET /api/playbooks/{id}/estimate?workspace=&version=` returns
  the estimate. `POST /api/playbooks/{id}/run` takes `budget` and answers
  409 with the same `budget_needs_decision` body; `POST
  /api/runs/{id}/resume` takes `budget` and answers 409 `budget_paused`;
  `GET /api/runs/{id}` carries `budget` and `estimate`.

## Notifications

A run can tell a person about its transitions (a review or a question
waiting, a pause the engine or the supervisor made, the end) through a
connector they configured on the machine. The full model, the config and the
trust rules are in `docs/NOTIFY.md`; the MCP side:

- `playbook_run` takes `notify` only when the person asked: `true` (the
  machine's target), `false` (none for this run, whatever the machine
  default), or `{ "on": ["review", "finished"], "target": { "connector":
  "telegram", "account": "me", "function": "send_message", "to": "123" } }`
  (each field left out takes the machine's). A request that cannot be
  honoured is refused before the run exists: `{ "error":
  "notify_unavailable", "detail": ... }`; a malformed one is
  `invalid_notify`, and so is a `target` in a start made from inside a run
  step (`APB_RUN_ID` or `APB_HOST_TASK` set in the server's environment).
  A machine default that cannot be used only adds a warning to the start
  answer.
- `run_notify { run_id, notify }` turns a live run's notifications on
  (`true`: the run's current target, or the machine's) or off (`false`), or
  keeps fewer transitions or end-of-run outcomes (`{ "on": ["review"] }`,
  `{ "finished": ["failed"] }`, only ones the person chose: those in force, or on a run that is off the ones it last had, or
  else the default; a wider list is `invalid_notify`, checked against the
  journal the change is made on), and answers with its `notify` block;
  `run_ended` for a run that has ended. It never takes a target (a
  `target` field fails as invalid parameters): an agent cannot redirect a
  person's notifications. A new target comes from
  the person, in the dashboard or with `apb notify <run> --via/--to` from a
  terminal outside any run (inside a run step the CLI refuses it too).
- `run_status` and `run_report` carry `notify` when the run ever had a
  subscription: `active`, `target` (`connector`, `account`, `function`, `to`;
  no digest, no secret), `on`, `source` (`run`, `project`, `machine`,
  `person`, `parent`), `sent` (per transition `transition` such as
  `review.12`, `state` `pending`, `confirmed`, `not_sent` or `unknown`, and
  `at`) and `problems` (including a notification given up because the run
  ended).
- Notifications are not part of the run permit. The target is trust-checked
  when it is set and at every send against the digests pinned then.
- **HTTP.** `POST /api/playbooks/{id}/run` takes `notify` (409
  `notify_unavailable`, 400 `invalid_notify`); `POST /api/runs/{id}/notify`
  takes `{ "notify": ... }` (409 `run_ended` on a finished run);
  `GET /api/notify` shows the machine's target and whether runs of the
  workspace notify by default; `GET /api/runs/{id}` carries `notify`;
  `GET /api/runs/{id}/report.html` serves the report page as a download with
  its own Content Security Policy and `X-Content-Type-Options: nosniff`. A
  `notify` value of the wrong shape answers 400 `invalid_notify` like MCP.

## Connecting (local agents, no relay)

Local agents run the stdio MCP server themselves, so APB works for them as-is,
with full access to the filesystem, git, and keys.

`apb setup apply` registers the server for you in Claude Code, Codex and
OpenCode. By hand, in Claude Code (the server identifies itself as
`agentic-playbooks`):

```sh
claude mcp add agentic-playbooks -- apb mcp
```

or in the project's `.mcp.json`:

```json
{ "mcpServers": { "agentic-playbooks": { "command": "apb", "args": ["mcp"] } } }
```

For global scope (available in all projects), add `--scope user`:

```sh
claude mcp add --scope user agentic-playbooks -- apb mcp
```

Other MCP-compatible hosts (Codex, OpenCode, etc.): add a stdio MCP server
with command `apb` and args `["mcp"]`, using the name `agentic-playbooks`.

Claude Desktop (`claude_desktop_config.json`):

```json
{
  "mcpServers": {
    "apb": {
      "command": "apb",
      "args": ["mcp"],
      "cwd": "/path/to/your/project"
    }
  }
}
```

opencode (`opencode.json`):

```json
{
  "mcp": {
    "apb": {
      "type": "local",
      "command": ["apb", "mcp"]
    }
  }
}
```

Hermes and Pi consume local stdio MCP servers the same way: the launch command
is `apb mcp` in the project directory.

## Read-only server

```
apb mcp --read-only
```

A read-only server lets an agent look at playbooks and runs without being able
to change or start anything.

**The guarantee.** From its start to its exit the process changes nothing: no
playbook, version, `current`, candidate, profile, skill, trust entry or
approval, run or run channel, remembered input, suggestion, known problem,
grade, notification subscription, project registry entry, workspace identity,
installation key, `.gitignore`, cache or log, under any project root or the
machine config directory. It starts no program (no `ps`, no agent probe, no
sandbox probe, no git, no script, no connector, no secret helper), makes no
network request and sends no decision-model request, so it spends nothing. It
shows run content like a normal server, except host task prompts and redacted
secret values (below).

**The tools.** The set is a fixed allowlist, not the tools' read-only hints.
A tool outside it is not routed at all: it is missing from `tools/list` and a
direct `tools/call` of it is refused as an unknown tool.

| Kind | Tools |
|---|---|
| Full (32) | `playbook_list`, `playbook_get`, `playbook_validate`, `playbook_howto`, `playbook_interview`, `setup_howto`, `playbook_adopt_report`, `playbook_trash_list`, `playbook_candidate`, `playbook_stats`, `playbook_known_problems`, `playbook_discover_results`, `projects_list`, `profile_list`, `profile_get`, `profile_howto`, `skills_list`, `connectors_list`, `trust_list`, `runs_list`, `run_status`, `run_wait`, `run_events`, `run_report`, `run_retro_context`, `run_grades`, `run_results`, `run_result_read`, `run_scenario_capture`, `playbook_corrections`, `trigger_list`, `trigger_test` |
| Restricted (3) | `playbook_catalog` (a `query` is not ranked; the answer carries `ranking: { "skipped": "read_only" }`), `agents_detect` (`refresh: true` is refused with `error: read_only`), `playbook_memory` (`action: get` only; `set` and `clear` are refused with `error: read_only`) |
| Removed (57) | run starts and launch preparation (`playbook_run`, `playbook_trial`, `playbook_prepare_run`, `playbook_execute_plan`); run control (`run_stop`, `run_pause`, `run_resume`, `run_answer`, `review_decide`, `run_task_submit`, `run_intent_resolve`, `run_notify`, `run_progress_report`); `run_report_html`; `run_evidence_read` (a read spends an evidence session's budget and writes its trace); every `supervisor_*` tool; the corrections ledger (`correction_decide`); decisions and grading (`decision_ask`, `run_grade`, `run_grade_start`, `run_grade_read`, `run_grade_submit`, `known_problem_recheck`, `known_problem_decide`); the judge sandbox and examples (`judge_evaluate`, `judge_examples`, `judge_example_save`, `judge_run_values`); scenario runs (`playbook_scenarios`, `playbook_scenario_run`); authoring and trust (`playbook_create`, `playbook_update`, `playbook_delete`, `playbook_trash_restore`, `playbook_make_global`, `playbook_capture`, `playbook_approve`, `suggestion_dismiss`, `trust_revoke`, `profile_write`, `profile_move`, `profile_delete`, `subscriptions_set`); setup (`setup_plan`: detection starts every agent's program); discovery (`playbook_discover`, `playbook_discover_save`, `playbook_discover_dismiss`) |

The supervisor role an agent environment may name does not apply: a
read-only server never serves the `supervisor_*` tools.

**What the allowed tools show instead of acting.**

- Liveness: a run's status is the journal's, never `running` or `lost` from a
  guess, `driver_alive` is `"unknown"`, and node statuses come from the
  journal.
- Agent detection: the detection memo as it is, stale or not and never
  rewritten; without a memo every agent reads `installed: false` with the
  note `not probed: read-only server`.
- Fit (`playbook_adopt_report`, catalog fit): an isolated node's sandbox item
  and a publish node's remote item are notes reading `not checked by a
  read-only server`.
- Host tasks: `pending_tasks` (top level, in `progress` and in `run_wait`)
  keep each task's id, node, attempt and deadline, with an empty prompt, no
  role prompt, no prompt paths and no environment, and `prompt_withheld:
  "read_only"`. The prompt is delivery to the host that executes the task,
  and a read-only caller executes nothing.
- Next actions: every action that changes a run carries `available_to_caller:
  false` and `caller_refusal: "read_only_server"`; waiting again and reading
  the report stay available.
- Unresolved connector secrets: when a connector account of the workspace
  references a secret this server cannot resolve (a variable missing from
  its environment, or a command helper it may not start), it cannot tell
  whether a run's text holds that secret (a connector whose definition or
  accounts do not load counts the same). A run answer of the workspace
  then keeps, at its root (each `runs_list` row is a root), the strings
  `run_id`, `parent_run`, `playbook`, `version`, `status`, `run_status`,
  `driver_alive`, `stop` and `execution`; in each item of `events` the
  strings `type`, `node` and `ts`, of `next_actions` `code`, `run_id` and
  `tool`, of `children` `run_id`, `node_id` and `status`. A kept string
  must be 1 to 64 characters of ASCII letters, digits, `_`, `.`, `:` and
  `-`. Numbers, booleans and null at those levels stay. Every other value
  (a string, an object, an array) reads `[secrets_unresolved]` as a whole,
  keys included, and every object root carries `secrets_unresolved:
  true`.

**What the guarantee rests on.** Three layers together. The allowlist above
decides what can be called. Under it, a process-wide read-only mode, entered
right after the arguments are read and before the workspace is registered or
the installation key is created, refuses each guarded operation at the
operation itself: the atomic file writers and directory locks, output capture
files, the workspace identity and `.gitignore` upkeep, the installation key,
registry writes, opening the run journal for writing and every append, every
git command, agent detection probes, the sandbox probe, the process probe,
secret helper programs, connector calls and every decision request (also from
a provider chain built earlier). This guard set covers the operations the
allowed tools reach, not every write in the code base. An end-to-end test
then checks the whole: it snapshots both project trees and the config
directory (path, bytes and mode) before the server starts, calls every allowed
tool, and finds them unchanged after the server exits, with stub programs on
`PATH` (`ps`, `git`, `bwrap`, the agent CLIs, a secret helper) that never ran.

**Redaction limit.** A read-only server redacts a run's secret values like a
normal one: the run's sensitive params (and its parents') and the connector
secrets read from the environment or a secrets file. A connector secret that
only a command produces (`{{cmd:...}}`) is never run to be redacted, by any
server: running the helper would start a program. Such a value is not
redacted if an agent echoed it into run output.

An older `apb` refuses the unknown flag, so a host configured for a read-only
server against an older binary fails to start instead of starting writable.

## Cloud hosts (ChatGPT, Claude.ai web)

These products run in the vendor's cloud and can only call a public HTTPS
remote MCP endpoint, while APB runs locally. That means they need a hosted
relay (remote MCP + OAuth) that reaches the local machine. This is a separate
milestone; see the design doc
`docs/superpowers/specs/2026-07-10-remote-access-design.md`, section 13.3.

## Protocol compatibility and adoption plan

Current position. apb serves the MCP over the local stdio transport through rmcp pinned at `=3.12.1`. One `apb mcp` binary speaks both eras: a client of an older revision (2025-06-18, 2025-11-25) negotiates its revision at `initialize`, and a client of revision 2026-07-28 (the stateless core) opens with `server/discover` and sends the protocol version and client capabilities in each request's `_meta`. The exact pin is deliberate: rmcp is a young SDK and a patch can change wire behavior, so the version moves only together with the wire tests below. The MCP client apb uses to call the tools of an MCP server from a connector (`docs/CONNECTORS.md`, "MCP servers") pins the same rmcp.

What the wire tests prove (`crates/apb-cli/tests/suite/mcp_revision_test.rs`, run against the real binary):

- A 2025-06-18 client (`initialize`, `notifications/initialized`, `tools/list`, `tools/call playbook_catalog`) gets the same envelopes as before, recorded in `crates/apb-cli/tests/fixtures/mcp/legacy_2025_06_18.jsonl`: the `initialize` result with tier 0 in `instructions`, a `tools/list` result without `ttlMs`, `cacheScope`, `resultType` or `nextCursor`, and a `tools/call` result without `resultType`. The fixture holds the envelopes, the sorted tool names and two full tool definitions (`playbook_catalog`, `run_status`), so adding or removing a tool changes only the name list.
- A 2025-11-25 client gets a `tools/list` with no `ttlMs`, `cacheScope` or `resultType`.
- A 2026-07-28 client that sends `server/discover` first gets `supportedVersions` with `2026-07-28` and tier 0 in `instructions`, a `tools/list` with `resultType: complete`, a numeric `ttlMs` and a `cacheScope`, a `tools/call` with `resultType: complete`, and an empty `prompts/list`.
- A 2026-07-28 request without its required `_meta` is refused with JSON-RPC error `-32602`.
- On an older revision and on 2026-07-28, `prompts/list`, `resources/list` and `resources/templates/list` answer an empty list and `completion/complete` answers no values, as in apb 1.0, although apb advertises only `tools`. From 3.11.0 rmcp answers these four `-32601` (method not found) unless the capability is advertised, and advertising it would change the `initialize` and `server/discover` answers, so both servers (`apb mcp` and the `apb __ask-server` sidecar) answer the four themselves (`crates/apb-mcp/src/unadvertised.rs`; `unadvertised_capabilities_keep_their_1_0_answers` here and in `crates/apb-cli/tests/suite/ask_server_cli_test.rs`).
- Two inputs that no host could use against apb 1.0 are answered since rmcp 3.12.1, and the wire tests pin the new answers: a request line longer than rmcp's 16 MiB line limit, whose first 8 KiB name its `id` and `method`, gets JSON-RPC error `-32600` (1.0 dropped it unanswered, so the host waited forever; `an_oversized_request_line_is_answered_invalid_request`), and a notification sent before the first request is dropped while the server waits for `initialize` (1.0 ended the session; `a_notification_before_initialize_does_not_end_the_session`). One more change is not pinned: when a client closes stdin while a request still runs, apb's servers keep writing that request's progress notifications during rmcp's drain of up to 5 seconds, where 1.0 wrote only the responses.

Tier 0 reaches both channels from one source: rmcp derives the `server/discover` result from the same `get_info` the `initialize` result uses and copies its `instructions`, so overriding `get_info` alone feeds TIER0 to both eras (pinned by `tier0_reaches_both_the_initialize_and_discover_channels` in `crates/apb-mcp/src/server/tests.rs`).

Cache hints. rmcp fills `ttlMs: 0` and `cacheScope: private` into a result only for a peer that negotiated 2026-07-28 or later, and strips `resultType` for older peers, so the old-revision wire is unchanged and a new-revision host gets both hints. apb keeps rmcp's values and sets nothing itself: a zero TTL tells a host to ask again, which is right for a server whose read-only and supervisor modes answer different tool lists. `CallToolResult` carries no cache field, so `playbook_catalog` keeps its own revision-digest caching with `unchanged` answers as the tool-payload equivalent.

What apb depends on from the protocol: the stdio transport; the server `instructions` field for tier-0 behavior delivery (see `docs/HOST-INTEGRATION.md`); `tools/list` and `tools/call`; and the `readOnlyHint` / `destructiveHint` annotations as client-side hints only. Nothing in the run lifecycle depends on protocol-level session state: supervisor session tokens and single-use plan nonces are minted at tool-call time, travel as tool arguments and resolve from the run directory, and the `WfMcp` handler overrides only `get_info` and the four answers of the capabilities it does not advertise (no custom `initialize`, `on_initialized` or `Mcp-Session-Id` handling; the sidecar `AskServer` sets no instructions). The `instructions` field is the one dependency on the opening handshake, and it reaches both eras as above.

What apb deliberately does not use: none of the features that the 2026-07-28 revision deprecates. No Roots, no Sampling, no MCP-level Logging, no legacy HTTP+SSE transport, and no Dynamic Client Registration.

Open items (issue #57, which stays open). The wire tests prove what the server sends, not what a host does with it. Not measured yet: the per-host matrix on one binary (Claude Code on 2026-07-28 and on an older revision, Codex, opencode, Hermes, and the `supervisor_wait_event` long-poll under 2026-07-28), and the tier-0 delivery contract on 2026-07-28 (the `server/discover` delivery path, the truncation limit, the offer-to-save trigger). `docs/HOST-INTEGRATION.md` keeps its measured contract as the pre-2026-07-28 one until then. Follow-up work tracked against issue #57 (MCP Tasks for runs, multi round-trip requests for human gates, MCP Apps) is split into separate issues when it closes.
