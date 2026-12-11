//! MCP tool handlers for the profile domain. Split out of `server` so the
//! handler surface stays navigable; each block registers a named router that
//! `server::WfMcp::tool_router` combines. Handler logic delegates to
//! `crate::tools` / `profile_tools` / `advisory_tools` / `catalog`.

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router};

use super::args::*;
use super::{WfMcp, to_call_tool_result};
use crate::tools::ToolError;

#[tool_router(router = profile_router, vis = "pub(crate)")]
impl WfMcp {
    #[tool(
        description = "List agent profiles (project and global scope) with trust status. A node references an executor only through a profile.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn profile_list(
        &self,
        Parameters(ProfileListArgs { workspace }): Parameters<ProfileListArgs>,
    ) -> CallToolResult {
        let root = match self.effective_root(workspace.as_deref()) {
            Ok(r) => r,
            Err(e) => return to_call_tool_result(Ok(e)),
        };
        to_call_tool_result(crate::profile_tools::profile_list(&root))
    }

    #[tool(
        description = "List the skills a profile can bind, with each one's scope and, when its SKILL.md has one, its description: call it before profile_write to pick the few skills a role needs. scope: project (default; project skills, then global ones) or global. query: words describing the role, to rank the best fits first (a project skill before a global one of equal fit). limit: default 20, at most 50; total and omitted say how many exist; warning names a refused project skills_dir (no skill of a project profile resolves then, so the list is empty) or a skills directory that cannot be listed. APB resolves skills only from the project's .agents/skills (or its skills_dir) and the global ~/.agents/skills.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn skills_list(
        &self,
        Parameters(SkillsListArgs {
            scope,
            workspace,
            query,
            limit,
        }): Parameters<SkillsListArgs>,
    ) -> CallToolResult {
        let root = match self.effective_root(workspace.as_deref()) {
            Ok(r) => r,
            Err(e) => return to_call_tool_result(Ok(e)),
        };
        to_call_tool_result(crate::skill_choice::skills_list(
            &root,
            scope.as_deref().unwrap_or("project"),
            query.as_deref(),
            limit,
        ))
    }

    #[tool(
        description = "List installed connectors an agent_task node can bind (spec connectors): each with version, trust state, exposed function names, and configured account names. No account field or secret values. Read this before writing a node `connectors` binding.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn connectors_list(
        &self,
        Parameters(WorkspaceArg { workspace }): Parameters<WorkspaceArg>,
    ) -> CallToolResult {
        let root = match self.effective_root(workspace.as_deref()) {
            Ok(r) => r,
            Err(e) => return to_call_tool_result(Ok(e)),
        };
        to_call_tool_result(crate::tools::connectors_list(&root))
    }

    #[tool(
        description = "List the approvals in the user's trust store: digest, id, kind (playbook, profile_bundle, connector, connector_account), origin and approval time. Pass kind to filter.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn trust_list(
        &self,
        Parameters(TrustListArgs { kind }): Parameters<TrustListArgs>,
    ) -> CallToolResult {
        to_call_tool_result(crate::tools::trust_list(kind.as_deref()))
    }

    #[tool(
        description = "Revoke approvals in the user's trust store: target is a digest (exactly that approval) or an id (every approval under it, e.g. every version of a playbook; kind narrows it). Returns what was revoked. The content then needs a new approval, or acknowledge_untrusted, to run. Ask the user before revoking anything they did not ask to revoke.",
        annotations(destructive_hint = true)
    )]
    pub(crate) async fn trust_revoke(
        &self,
        Parameters(TrustRevokeArgs { target, kind }): Parameters<TrustRevokeArgs>,
    ) -> CallToolResult {
        to_call_tool_result(crate::tools::trust_revoke(&target, kind.as_deref()))
    }

    #[tool(
        description = "Get a profile's full content (profile.yaml + SOUL.md) and digests.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn profile_get(
        &self,
        Parameters(ProfileGetArgs { name, scope }): Parameters<ProfileGetArgs>,
    ) -> CallToolResult {
        to_call_tool_result(crate::profile_tools::profile_get(&self.root, &name, &scope))
    }

    #[tool(
        description = "Create or update an agent profile (agent+model+fallbacks, SOUL, skills). Choose its skills first: call skills_list and pass the few the role needs (typically 1 to 4); APB binds and snapshots only the skills a profile names, so an empty list binds NO skills (on a node without isolation a claude executor still loads the project's own .claude/skills; an isolated node sees only the profile's skills); zero is valid with no_skills_reason. Skill names must exist in APB's skill directories, not only in your own session; an unknown name is refused with where APB looked and the closest names. An empty skills list while skills are available or a skills directory cannot be listed, or on an update of a profile that grants skills now (an update replaces the whole list), is refused with policy profile_skills_unchosen, current_skills and skill_candidates; resend with skills or no_skills_reason. Update requires expected_digest (optimistic concurrency). Auto-approves the resulting bundle, except when skills the profile kept changed since it was last approved: then it returns trusted: false and skills_unapproved for the user to review. Only for the current workspace. Create a project profile a directly requested playbook needs without extra questions; ask the user before an unexpected global mutation or an initiative-driven change to a profile other playbooks use.",
        annotations(destructive_hint = true)
    )]
    pub(crate) async fn profile_write(
        &self,
        Parameters(ProfileWriteArgs {
            name,
            scope,
            description,
            soul_md,
            skills,
            no_skills_reason,
            agent,
            model,
            fallbacks,
            soul,
            expected_digest,
            environment,
            hermetic,
            zcode_mode,
            process_env,
        }): Parameters<ProfileWriteArgs>,
    ) -> CallToolResult {
        let executor = crate::profile_tools::ExecutorInput {
            agent,
            model,
            fallbacks: fallbacks.into_iter().map(|f| (f.agent, f.model)).collect(),
        };
        let soul_requirement = match crate::profile_tools::parse_soul_requirement(soul.as_deref()) {
            Ok(r) => r,
            Err(e) => return to_call_tool_result(Err(ToolError::Engine(e))),
        };
        let environment = match apb_core::profile::AgentEnvironment::from_surface(
            environment.as_deref(),
            hermetic,
        ) {
            Ok(e) => e,
            Err(e) => return to_call_tool_result(Err(ToolError::Engine(e))),
        };
        let zcode_mode = match zcode_mode
            .as_deref()
            .map(apb_core::profile::ZcodeMode::parse)
            .transpose()
        {
            Ok(m) => m,
            Err(e) => return to_call_tool_result(Err(ToolError::Engine(e))),
        };
        let process_env = match process_env
            .map(|p| {
                apb_core::process_env::ProcessEnvPolicy::from_surface(p.policy.as_deref(), &p.allow)
            })
            .transpose()
        {
            Ok(p) => p.flatten(),
            Err(e) => return to_call_tool_result(Err(ToolError::Engine(e))),
        };
        to_call_tool_result(crate::profile_tools::profile_write_chosen(
            &self.root,
            crate::profile_tools::ProfileWrite {
                name,
                scope,
                description,
                soul_md,
                skills: crate::profile_tools::skill_refs(&skills),
                executor,
                expected_digest,
                soul_requirement,
                options: crate::profile_tools::ProfileOptions {
                    environment,
                    zcode_mode,
                    process_env,
                },
            },
            no_skills_reason.as_deref(),
        ))
    }

    #[tool(
        description = "Copy a profile between scopes (project <-> global); the source stays. Deleting the source is a separate profile_delete. Only for the current workspace.",
        annotations(destructive_hint = true)
    )]
    pub(crate) async fn profile_move(
        &self,
        Parameters(ProfileMoveArgs { name, from, to }): Parameters<ProfileMoveArgs>,
    ) -> CallToolResult {
        to_call_tool_result(crate::profile_tools::profile_move(
            &self.root, &name, &from, &to,
        ))
    }

    #[tool(
        description = "Delete a profile. Blocked when playbooks of this project reference it, unless force is true. Only for the current workspace.",
        annotations(destructive_hint = true)
    )]
    pub(crate) async fn profile_delete(
        &self,
        Parameters(ProfileDeleteArgs { name, scope, force }): Parameters<ProfileDeleteArgs>,
    ) -> CallToolResult {
        to_call_tool_result(crate::profile_tools::profile_delete(
            &self.root, &name, &scope, force,
        ))
    }

    #[tool(
        description = "Detect installed coding agents: presence, version, category, local model/provider/auth hints, and options_by_agent (the model ids apb offers per agent, the same lists the dashboard shows). Detection is local - apb runs each agent's --version and reads local config, and makes no network request of its own (it does not control a spawned agent's network when apb runs). Cached; pass refresh to re-probe.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn agents_detect(
        &self,
        Parameters(AgentsDetectArgs { refresh }): Parameters<AgentsDetectArgs>,
    ) -> CallToolResult {
        // A refresh starts every agent's program.
        if self.is_read_only() && refresh {
            return to_call_tool_result(Ok(super::read_only::refused(
                "a read-only server does not probe agents; call without refresh for what is known",
            )));
        }
        to_call_tool_result(crate::advisory_tools::agents_detect(refresh))
    }

    #[tool(
        description = "How to author agent profiles: format, selection rules, the curated models table with purposes, declared subscriptions, and detected agents. Pull only when working with profiles. Advisory only.",
        annotations(read_only_hint = true)
    )]
    pub(crate) async fn profile_howto(&self) -> CallToolResult {
        to_call_tool_result(crate::advisory_tools::profile_howto())
    }

    #[tool(
        description = "Record the user's declared agent subscriptions (or that they declined the survey). Writes the local models overlay and onboarding state. Ask the user before changing this on their behalf.",
        annotations(destructive_hint = true)
    )]
    pub(crate) async fn subscriptions_set(
        &self,
        Parameters(SubscriptionsSetArgs {
            subscriptions,
            declined,
        }): Parameters<SubscriptionsSetArgs>,
    ) -> CallToolResult {
        let mut subs = Vec::with_capacity(subscriptions.len());
        for s in subscriptions {
            if s.agent.trim().is_empty() {
                return to_call_tool_result(Err(ToolError::Engine(
                    "subscription agent must not be empty".into(),
                )));
            }
            // An unknown coverage is a refusal, not a silent Unknown (spec 8.4).
            let coverage = match s.coverage.as_deref() {
                None | Some("unknown") => apb_core::models_table::Coverage::Unknown,
                Some("full") => apb_core::models_table::Coverage::Full,
                Some("partial") => apb_core::models_table::Coverage::Partial,
                Some(other) => {
                    return to_call_tool_result(Err(ToolError::Engine(format!(
                        "invalid coverage `{other}` for `{}` (use full | partial | unknown)",
                        s.agent
                    ))));
                }
            };
            subs.push(apb_core::models_table::Subscription {
                agent: s.agent,
                plan: s.plan,
                coverage,
            });
        }
        to_call_tool_result(crate::advisory_tools::subscriptions_set(subs, declined))
    }
}
