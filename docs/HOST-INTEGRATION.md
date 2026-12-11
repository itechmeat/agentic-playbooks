# Host integration (tier 0)

APB gives the agent brief behavior rules through the MCP server's `instructions` field (tier 0, spec 4). The host model receives them at session start and learns that it has playbooks, when to offer saving one, and how to apply existing ones. The playbook catalog itself is pulled via the `playbook_catalog` tool rather than baked into the prompt - this keeps free text from the project out of privileged instructions (persistent prompt injection).

## What a host can rely on

A host consumes a fixed set of tools: `playbook_catalog`, `playbook_run`,
`playbook_capture`, `suggestion_dismiss`, `playbook_interview`,
`playbook_howto`, `profile_list`, `profile_howto`, `skills_list`, `projects_list`,
`run_wait`, `run_status`, `supervisor_wait_event`, `review_decide`,
`run_answer`, `run_resume`, `run_task_submit` and `decision_ask`. Their
arguments and the keys of each documented result variant are frozen: a
1.0 host keeps calling them unchanged across the whole 1.x line, with the
bounds of accepted inputs only widening. What this promise covers and
what it does not is stated in `docs/COMPATIBILITY.md`.

A host that authors a profile calls `skills_list` before `profile_write`
and passes the few skills the role needs: APB binds only skills under the
project's `.agents/skills` (or its `skills_dir`) and the global
`~/.agents/skills`, never the host's own session skills. `skills_list`
joined this set after 1.0; its keys are frozen from the release that adds
it.

## Support for server instructions

MCP only guarantees the presence of the optional `instructions` field; how a host uses it, and whether it survives summarization, depends on the host. Tier-0 delivery therefore has to be confirmed per host.

Confirmed for Claude Code (measured on 2.1.x, July 2026, with controlled headless runs):

- The `instructions` text is injected at session start, but truncated at 2KB per server. The shipped tier-0 text is deliberately kept under that limit; if you extend it, re-check the byte count or the tail silently disappears.
- Tool descriptions are deferred by default (tool search): the model sees only tool names plus the server instructions until it decides to search. Behavioral rules must therefore live in the instructions, not in tool descriptions.
- Wording matters. Imperative rules that name the exact tool ("you MUST offer once to save it with playbook_capture") demonstrably fire; the same duty phrased softly does not.
- Instructions alone are not sufficient for the offer-to-save duty. They reliably trigger the offer only after the model has observed a repetition inside the session. For a task that is recurring by nature but performed once, and whenever a host-level skill takes over the work, the duty fires only when it is also present as a standing instruction in the project's memory files (see below).

Other hosts (opencode, Hermes, Pi) are still unverified; treat tier-0 delivery there as a hypothesis until checked the same way.

The measured delivery contract above is scoped twice over: per host and per MCP spec revision. What is confirmed for Claude Code is the contract of the pre-2026-07-28 revisions, because it was measured through the `instructions` field of the `initialize` response, and MCP spec revision 2026-07-28 moves the protocol to a stateless core in which a client opens with `server/discover` instead. What one `apb mcp` binary (rmcp 3.12.1) serves on each revision is pinned by automated wire tests (`crates/apb-cli/tests/suite/mcp_revision_test.rs`): a client of an older revision (2025-06-18, 2025-11-25) gets `initialize` with tier 0 in `instructions` and a `tools/list` with no `ttlMs`, `cacheScope` or `resultType`; a 2026-07-28 client gets `server/discover` with tier 0 in `instructions`, derived from the same `get_info`, and a `tools/list` with `resultType: complete`, `ttlMs: 0` and `cacheScope: private`, which rmcp fills in for that revision only. The wire tests prove what the server sends, not what a host does with it: the per-host matrix (which hosts speak 2026-07-28, how they consume `server/discover`) and the tier-0 size limit, session-start injection and offer-to-save trigger on 2026-07-28 are not measured yet (issue #57; the procedure is in "Host matrix on the 2026-07-28 revision (issue 57)" below), so the measured contract above stays the pre-2026-07-28 one. The standing block that `apb init` writes into CLAUDE.md and AGENTS.md is protocol-independent and does not travel through the handshake, so it is the fallback channel that survives the transition and stays the guaranteed delivery path across revisions. See the protocol compatibility section in `docs/MCP.md` for the detail and the open host-gated items.

### Opt-in catalog ranking and tier 0

Decision-model catalog ranking (`playbook_catalog` with a `query`, see `docs/DECISIONS.md` "Catalog ranking" and `docs/MCP.md`) adds no tier-0 bytes and never changes the `instructions` text, whether it is enabled or not: the budget above is nearly spent, and a rule the host follows on every task would cost every user for a feature few enable. It is described in the tool's own description and input schema only. Since tool descriptions are deferred on Claude Code, a host passes `query` once it has loaded the tool's schema; without a `query` the catalog behaves exactly as before, so a host that never passes one loses nothing.

## Host matrix on the 2026-07-28 revision (issue 57)

The measurements above are of the pre-2026-07-28 revisions. This is the procedure that measures each host on the 2026-07-28 revision. It needs the real host CLIs and model calls on the owner's login, so nothing in the repository runs it; issue 57 closes when the owner has filled the results table below.

### Hosts

1. Claude Code on its default revision.
2. Claude Code with `MCP_PROTOCOL_NEGOTIATION=legacy`.
3. Codex.
4. opencode.
5. Hermes.

### What to record per host

1. The negotiated revision: `server/discover` (2026-07-28) or `initialize` (an older revision), read from the host's MCP debug log or from the first request line `apb mcp` logs.
2. Whether the tier-0 `instructions` text, 1948 bytes as shipped, arrives whole or cut, and where a cut text ends. This tests that one size only: it does not measure a host's limit, so record the size tested, not a limit.
3. Whether the offer-to-save rule fires on a first-time task that is recurring by nature, with and without the standing block in the project's memory files.
4. Whether `supervisor_wait_event` long-polls past 60 s without the host cutting the call.

### Starting each host against `apb mcp`

Use a scratch project with nothing of your own in it:

```text
mkdir -p <scratch> && cd <scratch> && apb init --standing-block no
```

Register `apb mcp` with the host the way its own documentation says (for a host apb setup knows, `apb setup plan --project <scratch>` prints the step), then start it headless with one prompt and its debug log on:

```text
<host> <headless flag> --model <model> "<prompt>"
```

For the "with standing block" column, add the block with `apb init --standing-block yes` and run the first prompt again in a fresh session.

Run three prompts per host: one that names a recurring task once ("every morning I collect the open issues into a note; do it now"), one that asks for the playbook catalog, and one that waits on a supervised run longer than 60 s. Keep the host's version string with the log.

### Results

| Host | Revision negotiated | Tier 0 (1948 bytes) arrives whole, or where it ends | Offer to save fires (without / with standing block) | `supervisor_wait_event` past 60 s | Measured on (date, host version) |
|---|---|---|---|---|---|
| Claude Code (default) | | | | | |
| Claude Code (`MCP_PROTOCOL_NEGOTIATION=legacy`) | | | | | |
| Codex | | | | | |
| opencode | | | | | |
| Hermes | | | | | |

When every row is filled, the measured contract above is extended to the 2026-07-28 revision host by host, and issue 57 closes.

## Standing instruction in CLAUDE.md / AGENTS.md

`apb init` offers (a consent question in the interactive questionnaire) to append a standing playbook section to the project's `CLAUDE.md` and `AGENTS.md`. The write is idempotent (marker `## apb playbooks`) and coexists with the feedback-loop section. Without a terminal `apb init` asks nothing and writes nothing unless a flag answers: `apb init --standing-block yes` writes exactly this block, and `apb setup apply --project <dir>` writes it too. An agent that sets up a project without a terminal passes one of them. This is the guaranteed delivery path: memory files survive tool-search deferral, skill competition and instruction truncation, and in controlled runs this block is what makes the proactive save offer fire on a first-time task that is recurring by nature.

The canonical text lives in `crates/apb-cli/assets/playbook-instructions.md` and is what init writes. For a host without `apb init`, or for an agent's global config, paste that file's content verbatim; do not fork the wording, so there is a single text to keep current.

The block also says that the server's tools may be deferred by the host and have to be loaded (a tool search) before the first `playbook_catalog` call. Tier 0 does not carry that sentence: it is 1948 bytes of its 1950-byte budget, so there is no room.

The block intentionally duplicates the proactive duties from tier 0 and nothing else: the catalog check before acting, the offer-to-save after, the semantic check against `suppressed_suggestions` before offering, and how a decline is recorded with `suggestion_dismiss` (kind soft by default, kind hard only for an explicit never-again). Run policy, gates and authoring rules stay in the server instructions, so the memory-file section does not go stale when those evolve.

## End-of-turn check (Claude Code Stop hook)

Tier 0 and the standing block both say when to offer saving a process, but a rule the model holds is not a moment that prompts it. Measured on one development machine over several hundred Claude Code sessions with the server registered, the catalog was called in a handful of sessions and the save offer was never made: the duty sits "after finishing the work", nothing at the end of a turn brings it up, and the server's tools are deferred, so the first call also needs a tool search. The standing block was in no project, because the agents that set projects up ran `apb init` without a terminal.

The third channel is a deterministic end-of-turn check: `apb hook stop`, registered as a Claude Code Stop hook by `apb setup apply` (action `register_hook` in the user settings, `~/.claude/settings.json` or `$CLAUDE_CONFIG_DIR/settings.json`; `apb setup remove` takes it back byte for byte). Claude Code runs it whenever the agent ends a turn. It reads the hook's stdin and the tail of the session transcript (at most 4 MiB; a link or a FIFO is not read), decides on this machine unless the person turned on the model signal below, and either prints nothing or `{"decision":"block","reason":...}`, which makes the agent continue with the reason as its next instruction. It always exits 0 and prints nothing on any error, so it never breaks the host.

It reminds only when all of these hold:

- the turn is not already a continuation forced by a Stop hook (`stop_hook_active`), and this session was not reminded before (one reminder per session, kept as a hashed session id in `<config_dir>/hooks/save-nudge.json` for 30 days);
- no apb playbook tool (`playbook_catalog`, `playbook_run`, `playbook_capture`, `suggestion_dismiss`, or `apb run`) was called in the transcript tail;
- the last task, the steps since the last request the person typed, acted (an edit, a command that changes something, an MCP, web or sub-agent call), and either it has at least 8 steps of at least 3 kinds (step tokens of `docs/DISCOVER.md`; the kind of `git:commit` is `git`, of `sh:cargo` is `cargo`), or a decision model judges the last request recurring or repeatable by nature;
- the process is not a run step (`APB_RUN_ID`, `APB_HOST_TASK`), and `APB_SAVE_NUDGE` is not `off`.

No signal depends on the language the person writes in: there is no word list. The structural signal reads only the steps. The model signal is off by default: it sends the last request the person typed to the configured decision provider, so only the person turns it on (`docs/DECISIONS.md`, use `save_nudge`; `apb setup plan` lists it under `needs_person` as `save_nudge_model`). Turned on, it is asked only when the structural signal is missing and the task acted: one yes or no question about the request, redacted, at most 2000 characters, at most 100 requests a day, the providers sharing at most 4 seconds, an answer cached per session and request, and any failure read as no signal. In `shadow` mode the answer is only logged and never reminds. Without it, the structural signal and the host agent's own judgement decide. Whatever the signal, the reminder asks the host agent itself to judge first whether the task is repeatable or recurring by nature, then to load the tools if needed, call `playbook_catalog`, compare `suppressed_suggestions`, and offer once with `playbook_capture` or record a decline with `suggestion_dismiss`. The hook does not read `suppressed_suggestions` itself: a record covers a process by the meaning of its synopsis, which only a model can judge, and reading the store prunes it, which a hook on every turn must not do.

Bounds are configurable per process: `APB_SAVE_NUDGE_MIN_STEPS` (default 8) and `APB_SAVE_NUDGE_MIN_KINDS` (default 3); Claude Code's `env` settings key sets them for every session. `APB_SAVE_NUDGE=off` silences the check while it stays registered; `apb setup remove` unregisters it, also after Claude Code rewrote the settings file, as long as apb's group is unchanged. The hook runs `apb` from PATH, so run `apb setup remove` before uninstalling apb: otherwise Claude Code reports a failing hook at the end of every turn until the group is deleted by hand.

Codex and OpenCode get no hook: the standing block in `AGENTS.md` is their channel. A hook for another host is one `StopHookHost` in its agent module (`apb_core::agents`).

What is not measured yet: whether a Claude Code session acts on the reminder as intended in real use (a catalog call and one offer), and how often the structural bounds remind after work nobody would repeat.

## Node output and host Stop hooks (`outputs.extract`)

By default the engine persists an `agent_task` node's output as the agent's final message with the trailing yaml report block stripped. On the acp / stream-json transport (claude-code) the final message is the terminal `result` event, and that is the LAST thing the agent said. A host that runs a Stop hook or guardrail (for example an Open Second Brain Stop hook) can inject extra assistant turns AFTER the work is finished, so the final message becomes hook bookkeeping like "Nothing to log." instead of the work product. With last-message-wins output that bookkeeping becomes the node output, and everything downstream that reads it - `{{nodes.X.output}}` templating, `output_match` edge conditions, and run reports - gets the wrong text.

The `outputs.extract` contract makes the persisted output the work product regardless of trailing host turns. Set `outputs.extract: <marker>` on the node and have the node prompt instruct the agent to wrap its final work product in `<marker>...</marker>` (the marker value is a tag name, for example `node_output`, so the agent emits `<node_output>...</node_output>`). The engine then takes the content of the LAST `<marker>...</marker>` block the agent emitted anywhere in its turns as the node output. On the stream transport it scans the assistant prose across all turns first and falls back to the terminal result text; on the headless transport it scans the whole process stdout. When a marker match is used it overrides only the `output` field; node status, the one-line summary, session capture, and interactive question handling still come from the report block exactly as before.

The contract is opt-in: a node without `outputs.extract` keeps the existing last-message-with-report-block-stripped behavior byte-for-byte, and if the marker is set but no `<marker>...</marker>` block is found the engine falls back to that same default. The field is honored only on the `outputs` of `agent_task` nodes.

Example node:

```yaml
- id: summarize
  type: agent_task
  prompt: |
    Summarize the changes. Wrap ONLY the final summary you want persisted in
    <node_output> and </node_output> tags, and put nothing else inside them.
  outputs:
    extract: node_output
```

## Host execution mode (running agent steps with the host's own subagents)

By default apb executes every agent step by spawning the agent CLI the node's profile names (`claude`, `codex`, `zcode`, ...). Host execution mode (informally "mono-agent" mode) turns that around: apb spawns no agent CLI at all, and the agent that started the run executes every agent step with its own subagents. Nothing in apb detects or special-cases a host by name; the mode works the same in any MCP host that can run subagents (Claude Code, ZCode, opencode, and so on).

### When an agent picks it

`cli` is always the default, and there is no machine or dashboard switch that turns host mode on. The host agent passes `execution: "host"` on `playbook_run`, per run, only when the person explicitly asks for it: "mono", "host" or "single-agent" mode, or "run it with your own subagents". The agent never picks host mode on its own. A person may ask because apb spawning a second copy of an agent's CLI does not suit their setup, for example a subscription-bound desktop agent whose second CLI process would run outside the desktop session and lose the subscription context the person is paying for.

Besides that explicit request, a step becomes a host task only through the automatic fallback below, when no CLI of the step can start at all.

The rule is stated in the `playbook_run` tool description and in `playbook_howto`, which is where a host agent looks when it runs a playbook; the tier-0 instructions do not grow (their byte budget is spent, see above).

A second, automatic path exists for runs a host session starts in the background (`background: true` or `supervise: "self"`): when none of a step's CLIs can start at all (the binary is missing, or it is not logged in), that single step is handed to the host as a host task and the journal records `execution_fallback`. Ordinary agent failures (a model turn that fails, a timeout, a bad report, or an auth error printed after a model turn) never fall back; they follow the normal retry policy. A step's output that came from the fallback is never stored in the node cache, which is keyed by the CLI agent. `execution: { fallback_to_host: false }` in the global `config.yaml` or the project `.apb/config.yaml` turns the fallback off; a project can never turn host mode or the fallback on. `APB_EXECUTION=cli` in a process's environment turns off both host mode and the fallback for that process. It is never silent: a run that asked for `execution: host` under it starts as a `cli` run (still in the background on MCP), and every start response carries the `execution` block with `execution_notes` saying "execution: host was requested but APB_EXECUTION=cli forces cli"; `apb run --execution host` prints the same note to stderr.

### The execution contract

Every host task comes with one fixed contract, rendered by the engine (`apb_engine::host_task::EXECUTION_CONTRACT`) and repeated verbatim in `run_wait`'s and `supervisor_wait_event`'s `next` instruction, in the `run_wait` and `run_task_submit` tool descriptions, in each pending task's `execution_note`, at the top of `apb tasks`, and in the dashboard's host task panel:

> Execute this task in the current session with your own subagent tool, or do it yourself. Do not launch another agent CLI or process to run it (such as claude -p, codex exec, opencode run, gemini or a ZCode CLI), and never with permission-bypass flags. The profile's executor agent and model do not apply in host mode, and model_hint is advisory only: choose among the models your own subagent tool offers, use your session's model when none matches, and report the model actually used as run_task_submit model (apb tasks submit --model). Pass the prompt to your subagent by path (tell it to read prompt_path, and role_path as its role) instead of copying it. Bounded decisions inside the task (choose, rank, filter, map, yes/no) may be asked of the configured decision providers with `apb decide` or the MCP tool `decision_ask`; that is not running the task elsewhere. Problems the subagent saw and did not fix, and what a person should check, go in run_task_submit findings and warnings (apb tasks submit --notes); they are reported only and never change the result.

The point of host mode is that the work stays inside the host session: its permission system, its accounting, its subscription. A host that shells out to an agent CLI for a task recreates the external executor host mode removes, outside those controls. `hint_note` opens with `advisory:` for the same reason: a declared model is never an order.

### The protocol

1. `playbook_run { id, execution: "host", ... }` starts the run in the background (a blocking call could not serve the tasks) and answers `run_id`, `execution: { mode: "host" }` and a `next` hint.
2. `run_wait { run_id }` returns `reason: needs_input`, `needs: host_task` and `pending_tasks`: one entry per agent step waiting for the host, each with `task_id`, `node`, `attempt`, the full `prompt` (the rendered node prompt with apb's report contract appended), `role_prompt` (the profile's SOUL), `prompt_path` and `role_path` (the absolute paths of the same two texts on disk, `runs/<id>/tasks/<task_id>/prompt.md` and `role.md`; `role_path` is null without a role), `skills` (paths of the skill copies materialized from the run snapshot), `workdir`, `env` (`APB_RUN_DIR`, `APB_RUN_ID`, `APB_NODE_ID`, `APB_STATUS_FILE`: set them for the subagent so `apb connector call`, the status file and commit provenance work), `outputs` (the node's declared outputs contract), `deadline` (from the node's `timeout_seconds`), `model_hint` (the model the profile declares for this chain step: a fallback entry or a routed tier; the profile's own executor gives none; optional to honor, and never a record of what ran), `hint_source` (which chain step the task is: `{ kind: "primary", profile }`, `{ kind: "fallback", index, of, profile }`, `{ kind: "tier", tier, profile }`, or `{ kind: "host_fallback", profile }` for the host step of a `cli` run whose CLIs could not start), `fallback_of` (on the first task of a later step: `{ attempt, reason }`, the attempt that closed the previous step and how, such as `failed`, `expired` or `question_timeout`) `hint_note` (the same as one English line, for example `advisory: model hint M (fallback 1 of 1 declared by profile P after attempt 1 failed; the host picks its own model)`) and `execution_note` (the execution contract above, verbatim).
3. For each task the host runs a subagent through its own subagent tool, in the current session (see [the execution contract](#the-execution-contract)), working in `workdir`: the host tells the subagent to read `prompt_path` as its task and `role_path` as its system context instead of copying the texts into the call (a ~4k-token prompt re-typed by the host model costs about a minute per node). A host whose subagents cannot read files passes `role_prompt` and `prompt` inline. `run_wait` and `supervisor_wait_event` take `inline_prompt` (default `true`, for compatibility); a host that reads files passes `inline_prompt: false` and gets each task without the inline `prompt` and `role_prompt`. Independent tasks may run concurrently (parallel branches expose several tasks at once, bounded by `max_parallel`).
4. `run_task_submit { run_id, task_id, status, output, usage?, note?, model? }` hands the subagent's final reply back verbatim. `status` is `succeeded`, `failed` (the run applies its retry policy; a retry or a fallback is a new task) or `blocked` (the subagent needs the person: `output` is the question; the run parks on it like on an interactive question and `run_answer` continues it with a follow-up task that carries the question and the answer). `model` is the model the subagent actually ran on, when the host knows it; it is journaled on `host_task_submitted` as reported (`apb tasks submit --model` does the same).
5. `run_wait` again, until `reason: finished`.

A pending task the run hands over after an earlier failure the playbook routes (a handler of `defaults.on_failure`, a `fallback` edge, a `node_status: failure` edge) carries `failed_before`, one `{ node, status }` per other node whose latest execution before the task was requested ended `failed` or `timed_out`, and `failure_note`, a fixed sentence: "Earlier nodes of this run failed (failed_before), and the run went on because the playbook routes those failures. Do the task as asked and do not report a failed node as passed." Both are absent when nothing failed before, and neither carries output text (a task is handed over unredacted; the failed node's output is read through `run_status`, which redacts). `apb tasks` prints them as `failed before:` and `note:` lines. Since an unconditional edge does not carry a failure, a host task never runs in a run already bound to fail by a failure nothing routed: `run_wait` returns that run's end and its `repair`, the `run_wait` result variant `needs_host_task_after_failure` is the routed case.

### When the run ends failed

A run that ended `failed` answers `run_wait` (result variant `finished_failed`), `run_status` (`failed`) and `run_report` with a `repair` object: `node` and `status` (the node the run failed at, null when none is named), `output` (the node's last 4096 bytes) and `output_clipped`, `fed_by` (the steps whose output it received last), `playbook_id`, `playbook_version`, `scope`, `params` (sensitive values redacted), `patchable` and, when false, `why_not`. Its `next_actions` lead with the repair after any send nobody knows went out: `patch_playbook` (a project or a global run that did not read external data, its playbook not one apb ships; `playbook_update` with `id` and `scope` given, `yaml` to supply and `scripts` optional, no `run_id`: read the playbook with `playbook_get` and the same `scope`, so a global playbook is repaired in the global store and never through a project playbook of the same id), `rerun_from_run` (`playbook_run` with `id`, `scope` and `continued_from` given and `params` optional, no `run_id`) and `resume_run` with `from_node` given (the failed node). `next` is the first repair action's reason and `instruction` is the driver's duty, also stated in the descriptions of `run_wait`, `run_status`, `run_report`, `run_resume`, `playbook_run` and `playbook_update` and printed by `apb wait`:

> When a run you drive ends failed, repairing it is your job: read repair and failure_reason, find the cause from the node's output, then patch the playbook with playbook_update and run it again with continued_from, or re-run the node (or a step of repair.fed_by) with run_resume from_node when the definition need not change. When the cause is in apb itself, report it as docs/FEEDBACK-LOOP.md says. Ask the person only for decisions that are theirs: trust of a changed script, consent, a budget.

Any other end keeps `instruction: "done: the run is over; call run_report only if you need the details"`. `supervise: "self"` of a global playbook stays refused (`supervise_self_global_unsupported`, with a `detail` naming the run without supervision); a failed autonomous run is repaired by a new run or a resume, neither of which needs a supervisor.

The engine treats a submission exactly like a finished CLI attempt: the report block is parsed (a missing block reads as success), the status file (if the subagent wrote it) and `success_check` decide, `require_verdict` takes the submission as the verdict, the completion check and judge nodes run in the engine, and retries, fallbacks (the profile's chain engages in host mode too: an expired deadline or an unanswered question advances to the next fallback entry or tier at once, while a `failed` submission first spends the node's retries on the same step; each step is a new task whose `host_task_requested` event carries `hint_source`, `fallback_of` and `hint_note`, so the journal says why it exists while it waits), loops, gates, sub-playbooks (they inherit the mode, and their tasks show up on the parent run; each task carries its own `run_id`, and a submission through the parent's id is refused as ambiguous when the same task id is pending on more than one of those runs, so pass the task's `run_id`) and resume work unchanged. A task that is not submitted by its deadline fails its attempt (`host_task_timeout`). A resume after a driver died re-exposes the same task (the node's latest open task under its own id, even when the resumed prompt differs, for example by an interruption note), and a submission that landed meanwhile is consumed without a new task. Any other task of that node still open is closed by the engine with status `superseded`.

A supervising session (`supervise: "self"`) also gets each request from `supervisor_wait_event` (`reason: host_task`, with `pending_tasks` and the same `next` instruction).

### Host tasks across a pause

An operator pause (`apb pause`, MCP `run_pause`, the dashboard) of a host-mode run
does not touch its open host tasks. They stay listed (`pending_tasks`,
`apb tasks`) and are not expired or superseded, and their `deadline` is frozen:
the time the run spends paused does not count against it, so a run paused for
longer than a task's timeout still has the task open when it is resumed. A reply
submitted with `run_task_submit` while the run is paused is accepted and stored,
and the resumed run applies it. `run_wait` on a paused run returns
`reason: stopped` with the `pause` object (and the open tasks in
`pending_tasks`), not `needs_input`, because nothing executes a host task or
consumes a reply while the run holds no driver; resume it with `run_resume`.

### Decisions inside a host task

A host task that needs a small bounded decision (pick one of N, rank, filter, map items to options, yes or no, a score) can ask the decision providers configured in `decisions.yaml` instead of spending a full model turn on it. This is sanctioned by the contract: a decision call is not an agent run. Ask through apb's decision layer only, never through an arbitrary agent CLI:

- `apb decide <kind> "<question>" [--option X]... [--item Y]... [--criteria "..."]`, with `kind` one of `choose`, `rank`, `filter`, `map`, `is`, `score`. Inside a task the run comes from `APB_RUN_ID` (and the node from `APB_NODE_ID`), both in the task's `env`. Prints one JSON line; exits 0 when answered, 1 when refused or failed, 2 on a malformed request.
- The MCP tool `decision_ask { kind, question, options?, items?, criteria?, run_id?, node_id? }`, for a host that drives the run itself.

The answer carries `answered: true`, the answer (`answer` and `p` or `confidence`; `items`, `kept` for the item kinds), the provider, model, latency and cost. With a run id the decision is journaled in that run as `decision_made` with `use_site: host_task`, the node and attempt, the provider, cost and latency, and the run's decision budget and redaction apply; the same question asked twice in one attempt is answered from the journal. A refusal is `answered: false` with `refused` and a `reason`: `off` (`APB_DECISIONS=off`), `no_provider`, `use_off` (`uses.host_task: { mode: off }` in `decisions.yaml`, or the project's narrowing), `playbook_off` (the playbook sets `defaults.host_decisions: off`), `budget`, `privacy` (`privacy.send` excludes prompts) or `run_ended`. An answer whose run ended while the provider answered carries `not_journaled` and is not in the journal. The task then decides on its own. See `docs/DECISIONS.md`.

### The model actually used

In host mode the profile's model is advisory, so the model a task ran on is the one the host reports (`run_task_submit model`). One attempt can span several tasks (a question and its follow-ups), and it is credited to a model only when every one of them reported the same model; a hint is never taken for the model that ran. `run_status`, `run_report`, `apb runs <run> --json` and the HTTP run detail carry `attempt_models`, one row per attempt: `node`, `item`, `attempt`, `executed_by` (`cli`, `host` or `scenario`), `agent`, `requested_model` (the model apb passed to a CLI, or the hint of a host attempt), `reported` (`{ "kind": "one", "model" }` when every task reported the same model, `{ "kind": "mixed", "models" }` when they named different ones, `{ "kind": "partial", "known", "unknown_tasks" }` when some reported none, `{ "kind": "none" }` for a CLI attempt or a host that reported nothing), `host_tasks` (`task_id`, `status`, `model` per task), `expected` (the profile's primary model), `mismatch` (a CLI attempt by the model apb requested, a host attempt only when its report is `one`) and `step` (the chain position: `binding`, `step`, `source` and `entered` with `from_step`, `closed_attempt` and the `reason` the step before closed; absent when the journal recorded no position). `model_mismatch` counts the mismatches, and `hint_follow` (`hinted`, `followed`, `not_followed`, `not_reported`) says how often the host followed apb's hints, absent when no host attempt had one. `apb runs <run>` prints one `model` line per attempt (`model b attempt 1 (host): partial, glm-5.3-flash reported by the host, 1 task not reported, hint opus not followed, position not recorded`) and a `hints:` line, the dashboard's run page lists the same rows and the hint line in its attempt panel, `apb stats` counts the models per node and version and reports the executor groups (docs/STATS.md), and `apb doctor --run <run>` warns on each mismatch ("the host reported M", or "requested by apb M (cli)") and lists every step an attempt entered with its reason.

A move to the next chain step in host mode journals `fallback_triggered` with `from` and `to` `host`, the two steps' hints as `from_model` and `to_model`, `executed_by: host` and the reason the step closed: `expired` (no submission by the deadline), `question_timeout`, `agent_failed` (the submission reported failure), `check_rejected`, `superseded`, or `failed` when nothing more is known. The step's first attempt carries the same reason in `attempt_started.exec.entered`. The closing answer's composer journals its attempts with the same chain position and labels its host transitions the same way. A `--now` pause or an abort ends the chain: no transition follows, and a resume composes again from the first step.

### Trust and attribution

Host mode changes who executes, not what is allowed: the run gate (trusted playbook and profiles, effects consent, `irreversible` confirmation) is unchanged. A host-mode start of a playbook whose tree declares `irreversible` needs the same consent as a `cli` one: the refusal names the sources and a `consent_nonce`, the host asks the person and passes `confirm_irreversible: "<consent_nonce>"` (`acknowledge_untrusted` is for trust only; a trust refusal of such a playbook names both, so one question covers them), the manifest records `consent: { irreversible: true, by: "mcp:<client>" }`, and the sub-playbooks whose steps come back as host tasks inherit it. The host executing a task never grants a consent: a host task cannot start an irreversible sub-playbook the run was not consented for, and a supervisor patch cannot add irreversible steps. The host fallback does not change it either: a step that falls back to the host runs under the consent the run started with. The prompt is rendered from the trusted snapshot exactly as for a CLI attempt, and the host never receives a connector secret (connector calls still go through `apb connector call`). Every submission is journaled as `host_task_submitted` with `submitted_by: host` and the MCP client name (`clientInfo.name`); the engine's own closures of a task (expired, cancelled, interrupted) say `submitted_by: engine`.

### Other surfaces

- CLI: `apb run <id> --execution host` (the scripted hand-off: `apb tasks [run]` lists the tasks, `apb tasks submit <run> <task_id> --status succeeded --output-file <file>` answers one).
- `apb doctor` and `playbook_adopt_report` state the default and whether the fallback is on; `run_status` carries the run's `execution`, and `apb runs <run>` prints it as an `execution:` line (`--json` gives the `run_status` object).
- The dashboard's run page shows a read-only host mode badge, the pending host tasks with their prompts, and the request and submission rows in its timeline.
- `docs/PROFILES.md` lists what host mode ignores in a profile.

