# Profile skill choice through MCP

## Problem

A coding agent that authors a playbook through APB's MCP tools creates its
profiles with `profile_write`, and those profiles came out with no skills
at all:

- No MCP tool listed the skills a profile can bind. The core inventory
  (`skills::list_available`) fed only the dashboard's `GET /api/skills`,
  carried no description, and skipped a linked skill directory that
  resolution would accept.
- `profile_write` took an empty `skills` list silently: the argument had
  no schema description, the tool description asked for no choice, and an
  unknown name was refused only with "not found in scope".
- The one instruction to pre-select skills sat in the middle of the
  profile format text, and the interview and authoring guides never asked
  for a choice.
- APB resolves skills from the project's `.agents/skills` (or its
  `skills_dir`) and the global `~/.agents/skills`, while the authoring
  agent sees `.claude/skills`, `~/.claude/skills` and plugin skills in its
  own session, so a name copied from there does not resolve.

## Decisions

D1. The core inventory lists exactly what `resolve_skill` accepts: one
`locate` rule serves both, so a linked skill directory inside its skills
root is listed and resolved, one that leads out of it (or to the root
itself) is neither and still shadows the global skill of the same name. Each entry carries an
optional one-line `description` from its `SKILL.md` front matter, read
from at most 8 KiB of the file through `fsutil::beneath` anchored at the
canonical skills root (no link followed at any component, a regular file
with one link), with
whitespace collapsed and cut to 160 characters. `apb_core::skill_rank`
ranks the inventory against a role's text: best fit first, by word
overlap with each name (two points) and description (one point), a
project skill before a global one of equal fit, then by name; no model
and no network. The description is found by a line scan of the front
matter, never the general YAML parser, so anchors and aliases in a
repository file cost nothing. A refused project `skills_dir` is reported
(`skills_dir_refusal`) in the words resolution refuses it with. It also gives the closest names
to one that does not resolve.

D2. A read-only MCP tool `skills_list` (`scope`, `workspace`, `query`,
`limit` up to 50, default 20) answers `skills`, `total`, `omitted` and a
`note` on where APB resolves skills from. It is served by a read-only
server, joins the frozen tool schemas and the host-consumed result
contracts, and is named in the authoring instructions.

D3. The MCP `profile_write` entry (`profile_tools::profile_write_chosen`)
makes the choice explicit; setup's role profiles, the HTTP API and the
dashboard keep the shared write.

- An empty `skills` list while skills are available in the profile's
  scope, without a non-blank `no_skills_reason`, is refused before
  anything is written: `policy: profile_skills_unchosen`, a `detail` that
  lists up to 12 ranked candidates with their descriptions, and
  `skill_candidates`. With no skill available and every skills directory
  listable the write goes through as before. On an update the empty list would replace the skills the
  stored profile grants, so it is refused while that profile grants any:
  the refusal carries `current_skills`, leads its `detail` with them and
  lists them first among the candidates; `no_skills_reason` removes
  them. With a refused project `skills_dir` nothing is available, and a
  create is not refused. The reason is not stored; the profile schema and digests are
  unchanged. `docs/COMPATIBILITY.md` records this refusal as the one
  documented exception to "every input a 1.0 tool accepts stays
  accepted": the same call with a reason or with skills is accepted.
- A name APB cannot bind is refused with where APB looked, whether the
  name exists under the project's or the home `.claude/skills` (probed by
  existence only), that a `plugin:skill` name cannot be bound, and up to
  five closest available names. The `.claude/skills` hints apply only
  to a missing name; a skill that resolves outside its root is told to
  move inside it; a name that is not a valid skill name is echoed cut to
  64 characters with no closest names. The remedy for a skill under
  `.claude/skills` is to move or copy its directory into the matching
  skills directory (the project's `.agents/skills`, or `skills_dir` of
  `.apb/config.yaml` when set, or the global `~/.agents/skills`; a link
  from `.claude/skills` back to it keeps the agent's view); APB refuses a skill link whose target leaves the skills root, such as a link from the skills directory into `.claude/skills`.
- The skill choice is decided inside the shared write, under the
  profile's lock, after the name, the scope, the existence and
  `expected_digest` checks and the strict parse of the stored profile,
  from the skills that stored profile grants; the ungated callers pass no
  gate and write as before.
- More than six skills add a warning.
- `skills` stays a list of plain names through MCP, resolved with scope
  `auto`; the `{name, scope}` form of `profile.yaml` is not offered there.
- APB binds and snapshots only the skills a profile names, so an empty
  list binds none (on a node without isolation a claude executor still loads the project's own `.claude/skills`; an isolated node sees only the profile's skills). A skills directory that exists but cannot be listed
  is reported in `skills_list`'s `warning` and makes the empty-list
  refusal fire, since a name under it may still bind. A refused project
  `skills_dir` supersedes it: the warning names only the refusal.
- The `skills` argument and the tool description say that an empty list
  binds no skills, that names must come from APB's skill directories, and that
  zero is valid with `no_skills_reason`.

D4. `profile_list` adds `available_skills`: `total`, up to 15 project
skill names and a `hint` naming `skills_list`.

D5. The profile format text leads with the skill choice; the interview
and authoring guides and `docs/PROFILES.md` say how to choose skills,
where they resolve from, and the `.claude/skills` and plugin gap. The
server's tier-0 instructions are unchanged.

## Deferred

- Resolving `.claude/skills`, `~/.claude/skills` or plugin skills
  directly, so a skill the authoring agent sees binds without a link or a
  move.
- A validator code for a profile with no skills.
- A default `.agents/skills` that is itself a link out of the repository
  is not refused (only a configured `skills_dir` is checked); resolution
  is unchanged in this patch.
