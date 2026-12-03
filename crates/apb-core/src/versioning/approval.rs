//! Approval of a version by its exact trust digest.
//!
//! A version an import or an update wrote with scripts carries code nobody
//! on this machine vouched for. It runs only after an approval that names
//! the digest of that exact content: the approver says what they looked
//! at, and content that changed afterwards (a script edited after the
//! import or after the approval) digests differently and needs a new
//! approval. Acknowledging an untrusted run does not count as this
//! approval. A version saved on top of such a version before its approval
//! keeps the import record, so the rule follows the scripts through every
//! save and patch.
//!
//! Such an approval is a person's: `apb trust approve` at an interactive
//! terminal outside a run step, after a typed confirmation ([`Approver::Person`]).
//! An agent (MCP `playbook_approve`, `apb trust approve` without a
//! terminal) is refused [`ApproveError::PersonRequired`], naming the
//! command the person runs, unless this machine's `policy.yaml` sets
//! `trust.agent_script_approval: allow`
//! ([`crate::policy_file::trust`]; under a config dir redirected away from
//! the default one, only when the default one's file allows it too); an
//! approval it then makes is recorded as the agent's. A run step approves
//! nothing on any surface: the tool layer refuses it before this rule is
//! asked. Approvals already recorded keep their effect: the rule decides
//! who may record one, never whether a recorded one counts. A version
//! whose import record exists but cannot be told is held as if it listed
//! scripts ([`ImportRecord::Unknown`]).
//!
//! The rule guards against mistakes and against agents acting through
//! apb's surfaces (MCP, the CLI, a run step), not against a process that
//! already has the user's shell and filesystem: such a process can run
//! any code directly, or write the trust store and the sidecars itself.
//!
//! Every decision about such scripts is [`scripts_verdict`]: the run gate
//! (through [`pending_import`]), every approval surface (through
//! [`approve_version`]), the automatic approval of a save and the version
//! listing ask it, so a change of who may approve scripts is a change of
//! that one function.

use std::path::Path;

use super::{ImportRecord, ScriptEntry, import_record_in};
use crate::content::{TreeLimits, read_tree_files};
use crate::policy_file::AgentScriptApproval;
use crate::registry::{Registry, RegistryError};
use crate::scope::Scope;
use crate::trust::{OriginKind, TrustStore};

/// Why a version could not be approved.
#[derive(Debug, thiserror::Error)]
pub enum ApproveError {
    #[error(transparent)]
    Registry(#[from] RegistryError),
    /// The version was imported with scripts: the approval must name the
    /// digest (`digest`) of the content it covers.
    #[error("this version was imported with scripts: approve it by naming its digest {digest}")]
    DigestRequired {
        digest: String,
        scripts: Vec<ScriptEntry>,
    },
    /// The named digest is not the version's current content.
    #[error("digest mismatch: the version's content digests to {actual}, not {expected}")]
    DigestMismatch { expected: String, actual: String },
    /// The version holds scripts an import or an update wrote, and an agent
    /// asked to approve them where this machine leaves that to a person:
    /// `version` at `digest`, with the `scripts` the person reviews.
    #[error(
        "the scripts of version {version} are approved only by a person, at an interactive terminal (digest {digest})"
    )]
    PersonRequired {
        version: String,
        digest: String,
        scripts: Vec<ScriptEntry>,
    },
    #[error("could not record the approval: {0}")]
    Trust(#[from] std::io::Error),
}

/// What [`approve_version`] approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approved {
    pub version: String,
    pub digest: String,
}

/// Who approves a version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approver {
    /// A person: `apb trust approve` at an interactive terminal outside a
    /// run step, after the typed confirmation. Recorded `LocallyApproved`.
    Person,
    /// An agent: MCP `playbook_approve`, or `apb trust approve` without an
    /// interactive terminal, under the `trust.agent_script_approval`
    /// setting in force where it works. Recorded `AgentGenerated`.
    Agent(AgentScriptApproval),
}

impl Approver {
    /// The origin an approval by this approver is recorded with: never a
    /// person's for an agent, whatever the setting.
    pub fn origin(self) -> OriginKind {
        match self {
            Approver::Person => OriginKind::LocallyApproved,
            Approver::Agent(_) => OriginKind::AgentGenerated,
        }
    }
}

/// Who asks [`scripts_verdict`] about a version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptsAsk<'a> {
    /// Whether the version may run now: a start, a trial, a scenario, the
    /// answer of an update and the version listing.
    Run,
    /// The approval a save records for the version it wrote
    /// (`approve_written`): it names no digest, so it never clears such
    /// scripts.
    Save,
    /// An approval of the version by `by`, naming the trust digest `digest`
    /// or not. The caller has already checked that a named digest is the
    /// version's digest now.
    Approve {
        by: Approver,
        digest: Option<&'a str>,
    },
}

/// The answer of [`scripts_verdict`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptsVerdict {
    /// Nothing holds the version: it carries no scripts an import or a
    /// playbook update wrote, or (to run) its digest now is approved, or
    /// (to approve) an approver who may approve them names the digest.
    Clear,
    /// The version waits for an approval that names its digest: a start is
    /// refused, and an approval without the digest is asked for it. The
    /// scripts are the ones to review, as they are now.
    Pending(Vec<ScriptEntry>),
    /// An agent may not approve these scripts here: only a person can,
    /// named digest or not. The scripts are the ones the person reviews.
    PersonRequired(Vec<ScriptEntry>),
}

/// The one rule over the scripts an import or a playbook update with
/// changed scripts wrote into `<playbook_dir>/<version>` (directly, or
/// carried by a save on top of such a version nobody approved yet), whose
/// trust digest now is `live_digest`. A version without such scripts is
/// [`ScriptsVerdict::Clear`] for everyone; one whose record exists but
/// cannot be told ([`ImportRecord::Unknown`]: a sidecar that does not read,
/// or `created_by: import` without its import record) is held like one
/// with scripts, its scripts as they are now under review. Otherwise it
/// runs only once `live_digest` is approved (by anyone, before or after
/// this rule), and an approval of it must name the digest and come from a
/// person, or from an agent where `trust.agent_script_approval` is
/// `allow`. Who may approve such scripts is decided here and nowhere else.
pub fn scripts_verdict(
    playbook_dir: &Path,
    version: &str,
    live_digest: &str,
    trust: &TrustStore,
    ask: ScriptsAsk<'_>,
) -> ScriptsVerdict {
    // Fail closed: a record that exists and cannot be told holds the
    // version like one that lists scripts, reviewed as they are now.
    let recorded = match import_record_in(playbook_dir, version) {
        ImportRecord::Recorded(i) if !i.scripts.is_empty() => i.scripts,
        ImportRecord::Unknown => Vec::new(),
        ImportRecord::Recorded(_) | ImportRecord::None => return ScriptsVerdict::Clear,
    };
    let review = || scripts_to_review(&playbook_dir.join(version), recorded);
    match ask {
        ScriptsAsk::Run if trust.is_approved(live_digest) => ScriptsVerdict::Clear,
        ScriptsAsk::Approve {
            by: Approver::Agent(AgentScriptApproval::Deny),
            ..
        } => ScriptsVerdict::PersonRequired(review()),
        ScriptsAsk::Approve {
            digest: Some(_), ..
        } => ScriptsVerdict::Clear,
        ScriptsAsk::Run | ScriptsAsk::Save | ScriptsAsk::Approve { digest: None, .. } => {
            ScriptsVerdict::Pending(review())
        }
    }
}

/// The command a person runs at an interactive terminal to approve version
/// `version` of playbook `id` in `scope` at `digest`: the one line every
/// surface names. `id` and `version` are passed as the caller shows them.
pub fn person_command(id: &str, scope: Scope, version: &str, digest: &str) -> String {
    let scope_flag = match scope {
        Scope::Project => "",
        Scope::Global => " --scope global",
    };
    format!("apb trust approve {id}{scope_flag} --version {version} --digest {digest}")
}

/// What a person's approval of a version holding such scripts is shown
/// before the typed confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptsToApprove {
    pub version: String,
    pub digest: String,
    pub scripts: Vec<ScriptEntry>,
}

/// The version of playbook `id` (the current one when `version` is `None`)
/// under the definition parent `def_parent`, its trust digest now and its
/// scripts, when an approval of it must name its digest; `None` for a
/// version without scripts an import or an update wrote. Reads only.
pub fn scripts_to_approve(
    def_parent: &Path,
    id: &str,
    version: Option<&str>,
) -> Result<Option<ScriptsToApprove>, ApproveError> {
    let loaded = Registry::open_dir(def_parent)?.load(id, version)?;
    let digest = loaded.trust_digest()?;
    let ask = ScriptsAsk::Approve {
        by: Approver::Person,
        digest: None,
    };
    let playbook_dir = def_parent.join("playbooks").join(id);
    Ok(
        match scripts_verdict(
            &playbook_dir,
            &loaded.version,
            &digest,
            &TrustStore::load(),
            ask,
        ) {
            ScriptsVerdict::Clear => None,
            ScriptsVerdict::Pending(scripts) | ScriptsVerdict::PersonRequired(scripts) => {
                Some(ScriptsToApprove {
                    version: loaded.version,
                    digest,
                    scripts,
                })
            }
        },
    )
}

/// The scripts of `<playbook_dir>/<version>` as they are now, when that
/// version may not run yet by [`scripts_verdict`]: it holds scripts an
/// import or an update wrote and `live_digest` (its trust digest now) is
/// not approved. `None` otherwise.
pub fn pending_import(
    playbook_dir: &Path,
    version: &str,
    live_digest: &str,
    trust: &TrustStore,
) -> Option<Vec<ScriptEntry>> {
    match scripts_verdict(playbook_dir, version, live_digest, trust, ScriptsAsk::Run) {
        ScriptsVerdict::Clear => None,
        ScriptsVerdict::Pending(scripts) | ScriptsVerdict::PersonRequired(scripts) => Some(scripts),
    }
}

/// What an approval of `version_dir` is shown: its scripts as they are now,
/// or the fingerprints the import recorded when the tree cannot be read
/// (never an empty list for a version whose record lists scripts; empty
/// only for a record that cannot be told over a tree that holds none or
/// cannot be read, which holds all the same).
fn scripts_to_review(version_dir: &Path, recorded: Vec<ScriptEntry>) -> Vec<ScriptEntry> {
    live_scripts(version_dir).unwrap_or(recorded)
}

/// The scripts under `version_dir/scripts` by fingerprint, as they are now:
/// what an approval covers. `None` when the tree cannot be read.
fn live_scripts(version_dir: &Path) -> Option<Vec<ScriptEntry>> {
    let dir = version_dir.join("scripts");
    if !dir.is_dir() {
        return Some(Vec::new());
    }
    let (files, _) = read_tree_files(&dir, &TreeLimits::default()).ok()?;
    Some(files.iter().map(ScriptEntry::of).collect())
}

/// Whether `<playbook_dir>/<version>` was imported with scripts and its
/// current content (`live_digest`) is not approved.
pub fn import_pending(
    playbook_dir: &Path,
    version: &str,
    live_digest: &str,
    trust: &TrustStore,
) -> bool {
    pending_import(playbook_dir, version, live_digest, trust).is_some()
}

/// Approves `version` (the current one when `None`) of playbook `id` under
/// the definition parent `def_parent` (`<project>/.apb` or the global
/// store's parent) by `approver`, recorded with its origin: the one
/// approval every surface (MCP `playbook_approve`, `apb trust approve`)
/// goes through.
///
/// A named digest must equal the version's trust digest now
/// ([`ApproveError::DigestMismatch`] otherwise), for any version. Then
/// [`scripts_verdict`] decides for a version holding scripts an import or
/// an update wrote: an agent where this machine leaves them to a person is
/// refused ([`ApproveError::PersonRequired`]), and an approval without
/// `expected_digest` is asked for it ([`ApproveError::DigestRequired`],
/// listing the digest and the scripts). A refusal records nothing.
pub fn approve_version(
    def_parent: &Path,
    id: &str,
    version: Option<&str>,
    expected_digest: Option<&str>,
    approver: Approver,
) -> Result<Approved, ApproveError> {
    let reg = Registry::open_dir(def_parent)?;
    let loaded = reg.load(id, version)?;
    let digest = loaded.trust_digest()?;
    let playbook_dir = def_parent.join("playbooks").join(id);
    if let Some(expected) = expected_digest
        && expected != digest
    {
        return Err(ApproveError::DigestMismatch {
            expected: expected.to_string(),
            actual: digest,
        });
    }
    let mut trust = TrustStore::load();
    let ask = ScriptsAsk::Approve {
        by: approver,
        digest: expected_digest,
    };
    match scripts_verdict(&playbook_dir, &loaded.version, &digest, &trust, ask) {
        ScriptsVerdict::Clear => {}
        ScriptsVerdict::Pending(scripts) => {
            return Err(ApproveError::DigestRequired { digest, scripts });
        }
        ScriptsVerdict::PersonRequired(scripts) => {
            return Err(ApproveError::PersonRequired {
                version: loaded.version,
                digest,
                scripts,
            });
        }
    }
    trust.approve(&digest, id, approver.origin())?;
    Ok(Approved {
        version: loaded.version,
        digest,
    })
}
