//! The `trust:` section of `policy.yaml`: who may approve the scripts an
//! import or an update wrote ([`crate::versioning::approval`]). On its own
//! so the settings reader names it without depending on how the two files
//! combine ([`super::Policies::agent_script_approval`]).
//!
//! ```yaml
//! trust:
//!   agent_script_approval: deny   # allow | deny (default deny)
//! ```
//!
//! `deny`, the default, leaves such an approval to a person (`apb trust
//! approve` at an interactive terminal outside a run step, after a typed
//! confirmation). `allow` lets an agent approve them too (MCP
//! `playbook_approve`, `apb trust approve` without a terminal), for a
//! machine that runs agents with full autonomy; such an approval is still
//! recorded as the agent's. The machine's file sets it and a project's file
//! may only narrow it: the stricter of the two wins, so a project's `allow`
//! changes nothing. A file that does not read denies, since it may have
//! said so.

use serde::Deserialize;

/// Whether an agent may approve the scripts an import or an update wrote.
/// Ordered from loose to strict, so the stricter of two is their `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentScriptApproval {
    /// An agent approves them by naming their digest, like a person.
    Allow,
    /// Only a person approves them (the default).
    Deny,
}

impl AgentScriptApproval {
    /// The value in the file (`allow`, `deny`).
    pub fn as_str(self) -> &'static str {
        match self {
            AgentScriptApproval::Allow => "allow",
            AgentScriptApproval::Deny => "deny",
        }
    }
}

impl std::fmt::Display for AgentScriptApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The `trust:` section of one `policy.yaml`. Absent keys set nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrustSection {
    pub agent_script_approval: Option<AgentScriptApproval>,
}

impl TrustSection {
    /// What it sets, for the doctor.
    pub fn describe(&self) -> Vec<String> {
        self.agent_script_approval
            .map(|a| format!("trust.agent_script_approval {a}"))
            .into_iter()
            .collect()
    }
}
