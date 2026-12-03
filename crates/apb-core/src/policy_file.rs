//! The settings file `policy.yaml`: the machine's in the config dir and a
//! project's in `.apb/`. It holds what older binaries must never misread,
//! so it lives beside `config.yaml` instead of inside it: an older apb
//! never opens it and loads its config exactly as before.
//!
//! Its sections: `notify:`, the filters of a default notification
//! subscription, `launch:`, the launch policy of agents
//! ([`crate::launch`]), `billing:`, billed use ([`crate::billing`]),
//! `runs:`, `health:`, `unattended:`, and `trust:`, who may approve the
//! scripts an import or an update wrote ([`trust`]):
//!
//! ```yaml
//! notify:
//!   finished: [failed, aborted]          # the outcomes a `finished` notice covers
//!   playbooks: [deploy, global:triage]   # the playbooks a default subscription covers
//!   remind: [1h, 4h, 24h]                # one reminder after each, of active run time
//! launch:
//!   agent: ask                           # every playbook, for an agent
//!   playbooks:                           # machine: exact `<workspace id>/<id>` or `global/<id>`
//!     "3f2a.../deploy": allow            # project file: `<id>` or `global:<id>`
//! billing:
//!   billed: ask                          # agent work whose cost is billed
//!   unknown_basis: ask                   # agent work whose basis is not known
//!   budget_counts_subscription: true     # a budget counts subscription equivalents
//! unattended:
//!   after_attended_successes: 3          # the least attended successes before a playbook runs alone
//!   waive_probation: false               # machine file only: no probation on this machine
//! trust:
//!   agent_script_approval: deny          # allow lets an agent approve scripts (default deny)
//! ```
//!
//! The machine file sets them; a project file may only narrow them. The
//! reader is strict: an unknown section, key or value is an error that
//! names it. A present file with an error creates no default subscription
//! (the run journals the problem) and refuses launches through agent
//! channels (`policy_file_invalid`). No apb surface writes the file; `apb
//! doctor` reads it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::launch::policy::LaunchPolicy;
use crate::notify::FinishOutcome;
use crate::registry::is_safe_segment;

pub mod trust;

pub use trust::AgentScriptApproval;

/// The file name, in the machine config dir and in a project's `.apb/`.
pub const POLICY_FILE: &str = "policy.yaml";

/// The prefix of a global playbook in a `playbooks` list.
pub const GLOBAL_PREFIX: &str = "global:";

/// One `policy.yaml`, read and checked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PolicyFile {
    pub notify: NotifyPolicy,
    pub launch: LaunchSection,
    pub billing: crate::billing::section::BillingSection,
    pub runs: RunsSection,
    pub health: HealthSection,
    pub unattended: UnattendedSection,
    pub trust: trust::TrustSection,
}

/// The `health:` section: which playbooks with a `health:` block this
/// machine (or project) watches. The rules themselves live in the
/// playbook.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HealthSection {
    /// `<id>` or `global:<id>`; absent: every playbook with a block;
    /// empty: none.
    pub playbooks: Option<Vec<String>>,
}

/// The `unattended:` section: the least attended successes before any
/// playbook runs alone in a project here, and whether this machine waives
/// probation (a machine file's setting only).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UnattendedSection {
    /// The least attended successes before any playbook runs alone in a
    /// project here (1 to 100); a project file may only raise the
    /// machine's.
    pub after_attended_successes: Option<u32>,
    /// Machine file only: no probation on this machine (a CI runner that
    /// never has attended runs). A person's file; nothing in apb writes it.
    pub waive_probation: bool,
}

impl UnattendedSection {
    fn validate(&self, source: PolicySource) -> Result<(), String> {
        if let Some(n) = self.after_attended_successes
            && !(1..=crate::readiness::MAX_PROBATION).contains(&n)
        {
            return Err(format!(
                "unattended.after_attended_successes is {n}; use 1 to {}",
                crate::readiness::MAX_PROBATION
            ));
        }
        if self.waive_probation && source == PolicySource::Project {
            return Err(
                "unattended.waive_probation is a machine setting; a project cannot waive probation"
                    .into(),
            );
        }
        Ok(())
    }
}

impl HealthSection {
    fn validate(&self) -> Result<(), String> {
        for entry in self.playbooks.iter().flatten() {
            let id = entry.strip_prefix(GLOBAL_PREFIX).unwrap_or(entry);
            if !is_safe_segment(id) {
                return Err(format!(
                    "health.playbooks: `{entry}` is not a playbook id or `global:<id>`"
                ));
            }
        }
        Ok(())
    }

    /// Whether `playbook` passes this file's list.
    fn watches(&self, playbook: &PlaybookKey) -> bool {
        self.playbooks
            .as_ref()
            .is_none_or(|list| list.iter().any(|e| *e == playbook.name()))
    }
}

/// The `runs:` section: how long apb keeps what a run start leaves.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunsSection {
    /// The days a start key is remembered (1 to 365, default 7). A project
    /// file may only lengthen the machine's.
    pub start_key_days: Option<u32>,
    /// Successful runs older than this many days are removed (1 to 3650,
    /// default 30).
    pub keep_days: Option<u32>,
    /// The newest runs of each playbook always stay (1 to 3650, default
    /// 20).
    pub keep_last: Option<u32>,
    /// Failed and aborted runs older than this many days are removed (1
    /// to 3650, default 90).
    pub keep_failed_days: Option<u32>,
}

/// The retention settings in force over one project: each value the
/// larger of the machine and the project, defaults when unset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionSettings {
    pub keep_days: u32,
    pub keep_last: u32,
    pub keep_failed_days: u32,
}

impl RunsSection {
    fn validate(&self) -> Result<(), String> {
        match self.start_key_days {
            Some(d) if !(1..=365).contains(&d) => {
                Err(format!("runs.start_key_days is {d}; use 1 to 365 days"))
            }
            _ => Ok(()),
        }?;
        for (key, value) in [
            ("keep_days", self.keep_days),
            ("keep_last", self.keep_last),
            ("keep_failed_days", self.keep_failed_days),
        ] {
            if let Some(v) = value
                && !(1..=3650).contains(&v)
            {
                return Err(format!("runs.{key} is {v}; use 1 to 3650"));
            }
        }
        Ok(())
    }
}

/// The `launch:` section: the default for every playbook an agent
/// launches, and per-playbook entries. Machine keys are exact
/// (`<workspace id>/<id>` or `global/<id>`), so an entry reaches one
/// playbook of one project; project keys are `<id>` or `global:<id>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LaunchSection {
    pub agent: Option<LaunchPolicy>,
    pub playbooks: BTreeMap<String, LaunchPolicy>,
}

impl LaunchSection {
    fn validate(&self, source: PolicySource) -> Result<(), String> {
        for key in self.playbooks.keys() {
            let ok = match source {
                PolicySource::Machine => key
                    .split_once('/')
                    .is_some_and(|(ws, id)| is_safe_segment(ws) && is_safe_segment(id)),
                PolicySource::Project => {
                    is_safe_segment(key.strip_prefix(GLOBAL_PREFIX).unwrap_or(key))
                }
            };
            if !ok {
                let want = match source {
                    PolicySource::Machine => "`<workspace id>/<id>` or `global/<id>`",
                    PolicySource::Project => "`<id>` or `global:<id>`",
                };
                return Err(format!(
                    "launch.playbooks: `{key}` is not a playbook key ({want})"
                ));
            }
        }
        Ok(())
    }

    /// Whether the section sets anything.
    pub fn is_empty(&self) -> bool {
        self.agent.is_none() && self.playbooks.is_empty()
    }
}

/// The `notify:` section: filters of a default subscription. Absent keys
/// filter nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyPolicy {
    /// The run outcomes a `finished` notice is sent for.
    pub finished: Option<Vec<FinishOutcome>>,
    /// The playbooks a default subscription covers: `<id>` for a project
    /// playbook, `global:<id>` for a global one.
    pub playbooks: Option<Vec<String>>,
    /// One reminder for an open review, question or host task after each
    /// duration, of active run time (`1h`, `4h`). Absent: no reminders;
    /// an empty list is the same. A project file may only set `[]`.
    pub remind: Option<Vec<String>>,
}

/// The playbook a run starts, as a `playbooks` filter names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybookKey<'a> {
    pub id: &'a str,
    pub global: bool,
}

impl<'a> PlaybookKey<'a> {
    /// The key of the playbook `r` names.
    pub fn of(r: &'a crate::scope::PlaybookRef) -> Self {
        PlaybookKey {
            id: &r.id,
            global: matches!(r.origin, crate::scope::Origin::Global),
        }
    }

    /// `<id>` or `global:<id>`.
    pub fn name(&self) -> String {
        if self.global {
            format!("{GLOBAL_PREFIX}{}", self.id)
        } else {
            self.id.to_string()
        }
    }
}

impl NotifyPolicy {
    fn validate(&self, source: PolicySource) -> Result<(), String> {
        if self.finished.as_ref().is_some_and(Vec::is_empty) {
            return Err(
                "notify.finished names no outcome; remove `finished` from policy.yaml (to stop end-of-run notices, leave `finished` out of `notify.on` in config.yaml)"
                    .into(),
            );
        }
        if let Some(list) = &self.playbooks {
            if list.is_empty() {
                return Err("notify.playbooks names no playbook".into());
            }
            for entry in list {
                let id = entry.strip_prefix(GLOBAL_PREFIX).unwrap_or(entry);
                if !is_safe_segment(id) {
                    return Err(format!(
                        "notify.playbooks: `{entry}` is not a playbook id or `global:<id>`"
                    ));
                }
            }
        }
        if let Some(list) = &self.remind {
            // A project file may only turn reminders off: its non-empty
            // list is refused before the entries are read.
            if source == PolicySource::Project && !list.is_empty() {
                return Err(
                    "notify.remind: a project may only turn reminders off (remind: [])".into(),
                );
            }
            if list.len() > 5 {
                return Err(format!(
                    "notify.remind has {} entries; use at most 5",
                    list.len()
                ));
            }
            const MIN_MS: u64 = 10 * 60 * 1000;
            const MAX_MS: u64 = 7 * 24 * 60 * 60 * 1000;
            let mut previous: Option<u64> = None;
            for entry in list {
                let Some(secs) = crate::duration::parse_duration_str(entry) else {
                    return Err(format!("notify.remind: `{entry}` is not a duration"));
                };
                let ms = secs.saturating_mul(1000);
                if ms < MIN_MS {
                    return Err(format!("notify.remind: `{entry}` is shorter than 10m"));
                }
                if ms > MAX_MS {
                    return Err(format!("notify.remind: `{entry}` is longer than 7d"));
                }
                if let Some(prev) = previous
                    && ms <= prev
                {
                    let before = crate::duration::format_duration_ms(prev);
                    return Err(format!(
                        "notify.remind: `{entry}` does not come after `{before}`"
                    ));
                }
                previous = Some(ms);
            }
        }
        Ok(())
    }

    /// Whether `playbook` passes the `playbooks` filter.
    pub fn covers(&self, playbook: &PlaybookKey) -> bool {
        self.playbooks
            .as_ref()
            .is_none_or(|list| list.iter().any(|e| *e == playbook.name()))
    }

    /// The `finished` filter, every outcome when absent.
    pub fn finished(&self) -> Vec<FinishOutcome> {
        self.finished
            .clone()
            .unwrap_or_else(|| FinishOutcome::ALL.to_vec())
    }
}

/// The machine's and the project's files, each read and checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policies {
    pub machine: PolicyFile,
    pub project: PolicyFile,
}

/// Which file failed to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicySource {
    Machine,
    Project,
}

/// A file that is present and does not read: the problem names the file
/// and what is wrong in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyError {
    pub source: PolicySource,
    pub message: String,
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The machine file's path; `None` without a config dir.
pub fn machine_path() -> Option<PathBuf> {
    crate::config::config_dir().map(|d| d.join(POLICY_FILE))
}

/// The project file's path in the workspace at `root`.
pub fn project_path(root: &Path) -> PathBuf {
    root.join(".apb").join(POLICY_FILE)
}

impl Policies {
    /// Both files of the workspace at `root`; an absent file filters
    /// nothing.
    pub fn load(root: &Path) -> Result<Self, PolicyError> {
        Self::load_in(Some(root))
    }

    /// Both files, or only the machine's without a workspace.
    pub fn load_in(root: Option<&Path>) -> Result<Self, PolicyError> {
        Self::load_with(root, machine_path().as_deref())
    }

    /// Both files, the machine's read from `machine` (a config dir's
    /// `policy.yaml`; `None` without one).
    pub fn load_with(root: Option<&Path>, machine: Option<&Path>) -> Result<Self, PolicyError> {
        let machine = match machine {
            Some(p) => read(p, PolicySource::Machine).map_err(|message| PolicyError {
                source: PolicySource::Machine,
                message,
            })?,
            None => PolicyFile::default(),
        };
        let project = match root {
            Some(root) => {
                read(&project_path(root), PolicySource::Project).map_err(|message| PolicyError {
                    source: PolicySource::Project,
                    message,
                })?
            }
            None => PolicyFile::default(),
        };
        let policies = Policies { machine, project };
        // Each file reads on its own; together they must leave an outcome,
        // or a run that asks for `finished` would quietly never hear of it.
        if policies.finished().is_empty() {
            return Err(PolicyError {
                source: PolicySource::Project,
                message: format!(
                    "notify.finished of `{}` keeps no outcome the machine's policy.yaml allows",
                    root.map(project_path).unwrap_or_default().display()
                ),
            });
        }
        Ok(policies)
    }

    /// The days a start key is remembered: the machine's
    /// `runs.start_key_days` (7 when unset), lengthened by the project's
    /// (a project file never shortens it).
    pub fn start_key_days(&self) -> u32 {
        let machine = self
            .machine
            .runs
            .start_key_days
            .unwrap_or(crate::start_key::DEFAULT_DAYS);
        self.project
            .runs
            .start_key_days
            .map_or(machine, |p| p.max(machine))
    }

    /// The retention settings in force: each the machine's value (the
    /// default when it sets none), lengthened by a value the project sets;
    /// a project that sets nothing never lengthens it.
    pub fn retention(&self) -> RetentionSettings {
        let take = |m: Option<u32>, p: Option<u32>, default: u32| {
            let machine = m.unwrap_or(default);
            p.map_or(machine, |p| p.max(machine))
        };
        RetentionSettings {
            keep_days: take(self.machine.runs.keep_days, self.project.runs.keep_days, 30),
            keep_last: take(self.machine.runs.keep_last, self.project.runs.keep_last, 20),
            keep_failed_days: take(
                self.machine.runs.keep_failed_days,
                self.project.runs.keep_failed_days,
                90,
            ),
        }
    }

    /// Whether a default subscription covers `playbook`: both files'
    /// `playbooks` filters pass it.
    pub fn covers(&self, playbook: &PlaybookKey) -> bool {
        self.machine.notify.covers(playbook) && self.project.notify.covers(playbook)
    }

    /// Whether this machine watches `playbook`'s health: both files'
    /// `health.playbooks` pass it (the project narrows).
    pub fn health_watches(&self, playbook: &PlaybookKey) -> bool {
        self.machine.health.watches(playbook) && self.project.health.watches(playbook)
    }

    /// The least attended successes before any playbook runs alone in a
    /// project here, with the file that set it: the larger of the two
    /// files' values, a project only raising the machine's. `None` when
    /// neither file asks for one.
    pub fn probation_floor(&self) -> Option<(u32, PolicySource)> {
        match (
            self.machine.unattended.after_attended_successes,
            self.project.unattended.after_attended_successes,
        ) {
            (None, None) => None,
            (Some(m), None) => Some((m, PolicySource::Machine)),
            (None, Some(p)) => Some((p, PolicySource::Project)),
            (Some(m), Some(p)) => {
                if p > m {
                    Some((p, PolicySource::Project))
                } else {
                    Some((m, PolicySource::Machine))
                }
            }
        }
    }

    /// Whether an agent may approve the scripts an import or an update
    /// wrote: the machine's `trust.agent_script_approval` (`deny` when it
    /// sets none), narrowed by the project's (the stricter wins, so a
    /// project's `allow` changes nothing).
    pub fn agent_script_approval(&self) -> AgentScriptApproval {
        let base = self
            .machine
            .trust
            .agent_script_approval
            .unwrap_or(AgentScriptApproval::Deny);
        self.project
            .trust
            .agent_script_approval
            .map_or(base, |p| p.max(base))
    }

    /// Whether this machine waives probation: the machine file's flag only
    /// (a project file that sets it does not read).
    pub fn waives_probation(&self) -> bool {
        self.machine.unattended.waive_probation
    }

    /// The machine's `finished` filter narrowed by the project's.
    pub fn finished(&self) -> Vec<FinishOutcome> {
        let project = self.project.notify.finished();
        self.machine
            .notify
            .finished()
            .into_iter()
            .filter(|o| project.contains(o))
            .collect()
    }

    /// The reminder cadence in force: the machine's list in milliseconds,
    /// empty when the project file says `remind: []` or the machine sets
    /// none.
    pub fn remind_ms(&self) -> Vec<u64> {
        if self
            .project
            .notify
            .remind
            .as_ref()
            .is_some_and(Vec::is_empty)
        {
            return Vec::new();
        }
        self.machine
            .notify
            .remind
            .as_ref()
            .map(|list| {
                list.iter()
                    .filter_map(|v| crate::duration::parse_duration_str(v))
                    .map(|secs| secs.saturating_mul(1000))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// [`Policies::agent_script_approval`] for an agent working in the
/// workspace at `root` (`None`: no workspace), under this machine's file.
/// Every caller is an agent's channel (a person's approval never reads the
/// setting), so a config dir redirected away from the default one
/// (`APB_CONFIG_DIR`, `XDG_CONFIG_HOME` or `HOME`,
/// [`crate::config::config_dir_redirected`]) is held to the default one's
/// file too, as the launch check holds a redirected agent channel: the
/// stricter of the two holds, so `allow` there counts only when the default
/// config dir's file allows it as well, and a default dir that cannot be
/// named or a file there that does not read denies. A variable is not how
/// this setting is changed.
pub fn agent_script_approval(root: Option<&Path>) -> AgentScriptApproval {
    let here = agent_script_approval_with(root, machine_path().as_deref());
    if !crate::config::config_dir_redirected() {
        return here;
    }
    match crate::config::default_config_dir() {
        Some(default) => here.max(agent_script_approval_with(
            root,
            Some(&default.join(POLICY_FILE)),
        )),
        None => AgentScriptApproval::Deny,
    }
}

/// [`agent_script_approval`] with the machine file read from `machine`
/// (`None`: none). Each file is read on its own, and one that is present
/// and does not read denies, since it may have said so.
pub fn agent_script_approval_with(
    root: Option<&Path>,
    machine: Option<&Path>,
) -> AgentScriptApproval {
    let machine = machine.map_or(Ok(PolicyFile::default()), |p| {
        read(p, PolicySource::Machine)
    });
    let project = root.map_or(Ok(PolicyFile::default()), |r| {
        read(&project_path(r), PolicySource::Project)
    });
    match (machine, project) {
        (Ok(machine), Ok(project)) => Policies { machine, project }.agent_script_approval(),
        _ => AgentScriptApproval::Deny,
    }
}

/// One file at `path`: absent or empty is the default; anything present
/// must read whole.
pub(crate) fn read(path: &Path, source: PolicySource) -> Result<PolicyFile, String> {
    let raw = match crate::fsutil::read_settings_file(path, crate::fsutil::SETTINGS_FILE_MAX_BYTES)
    {
        Ok(Some(raw)) => raw,
        Ok(None) => return Ok(PolicyFile::default()),
        Err(e) => return Err(format!("cannot read `{}`: {e}", path.display())),
    };
    parse_as(&raw, source).map_err(|e| format!("invalid `{}`: {e}", path.display()))
}

/// The machine file's text, checked.
pub fn parse(raw: &str) -> Result<PolicyFile, String> {
    parse_as(raw, PolicySource::Machine)
}

pub fn parse_as(raw: &str, source: PolicySource) -> Result<PolicyFile, String> {
    if raw.trim().is_empty() {
        return Ok(PolicyFile::default());
    }
    let doc: yaml_serde::Value = yaml_serde::from_str(raw).map_err(|e| e.to_string())?;
    let file: PolicyFile = match doc {
        yaml_serde::Value::Null => return Ok(PolicyFile::default()),
        yaml_serde::Value::Mapping(_) => yaml_serde::from_value(doc).map_err(|e| e.to_string())?,
        _ => return Err("the top level must be a mapping".into()),
    };
    file.notify.validate(source)?;
    file.launch.validate(source)?;
    file.runs.validate()?;
    file.health.validate()?;
    file.unattended.validate(source)?;
    Ok(file)
}

/// The doctor line: `(ok, detail)`, not ok when a present file does not
/// read. Names each file and what it sets.
pub fn doctor_line(root: &Path) -> (bool, String) {
    let mut ok = true;
    let mut parts = Vec::new();
    let files = [
        ("machine", machine_path(), PolicySource::Machine),
        ("project", Some(project_path(root)), PolicySource::Project),
    ];
    for (label, path, source) in files {
        let Some(path) = path else {
            parts.push(format!("{label}: no config dir"));
            continue;
        };
        if !path.exists() {
            parts.push(format!("{label}: absent"));
            continue;
        }
        match read(&path, source) {
            Ok(file) => parts.push(format!("{label}: {}", summary(&file))),
            Err(e) => {
                ok = false;
                parts.push(format!(
                    "{label}: {e}; no default notification subscription and no agent launch until it is fixed"
                ));
            }
        }
    }
    if ok && let Err(e) = Policies::load(root) {
        ok = false;
        parts.push(format!(
            "{e}; no default notification subscription until it is fixed"
        ));
    }
    (ok, parts.join("; "))
}

fn summary(file: &PolicyFile) -> String {
    let n = &file.notify;
    let mut sets = Vec::new();
    if let Some(f) = &n.finished {
        sets.push(format!(
            "notify.finished [{}]",
            f.iter().map(|o| o.as_str()).collect::<Vec<_>>().join(", ")
        ));
    }
    if let Some(p) = &n.playbooks {
        sets.push(format!("notify.playbooks [{}]", p.join(", ")));
    }
    let l = &file.launch;
    if let Some(a) = l.agent {
        sets.push(format!("launch.agent {a}"));
    }
    if !l.playbooks.is_empty() {
        sets.push(format!(
            "launch.playbooks [{}]",
            l.playbooks
                .iter()
                .map(|(k, v)| format!("{k}: {v}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    sets.extend(file.billing.describe());
    if let Some(d) = file.runs.start_key_days {
        sets.push(format!("runs.start_key_days {d}"));
    }
    for (key, value) in [
        ("keep_days", file.runs.keep_days),
        ("keep_last", file.runs.keep_last),
        ("keep_failed_days", file.runs.keep_failed_days),
    ] {
        if let Some(v) = value {
            sets.push(format!("runs.{key} {v}"));
        }
    }
    if let Some(p) = &file.health.playbooks {
        sets.push(format!("health.playbooks [{}]", p.join(", ")));
    }
    sets.extend(file.trust.describe());
    if sets.is_empty() {
        "valid, sets nothing".into()
    } else {
        format!("valid, {}", sets.join(", "))
    }
}

#[cfg(test)]
mod runs_tests {
    use super::*;

    /// The retention defaults are 30, 20 and 90 days; a value out of
    /// range is refused with the key named; a project file only
    /// lengthens what the machine sets.
    #[test]
    fn retention_defaults_are_30_20_90() {
        let parsed = parse("").unwrap();
        assert_eq!(parsed.runs.keep_days, None);
        assert_eq!(parsed.runs.keep_last, None);
        assert_eq!(parsed.runs.keep_failed_days, None);
        let both = |m: RunsSection, p: RunsSection| Policies {
            machine: PolicyFile {
                runs: m,
                ..Default::default()
            },
            project: PolicyFile {
                runs: p,
                ..Default::default()
            },
        };
        assert_eq!(
            both(RunsSection::default(), RunsSection::default()).retention(),
            RetentionSettings {
                keep_days: 30,
                keep_last: 20,
                keep_failed_days: 90
            }
        );
        let long = |f: u32| RunsSection {
            keep_days: Some(f),
            ..Default::default()
        };
        assert_eq!(
            both(long(60), RunsSection::default()).retention().keep_days,
            60
        );
        assert_eq!(both(long(60), long(30)).retention().keep_days, 60);
        assert_eq!(
            both(RunsSection::default(), long(60)).retention().keep_days,
            60
        );
        assert_eq!(both(long(90), long(30)).retention().keep_days, 90);
    }

    /// A project that leaves a value unset keeps the machine's shorter
    /// value: only a value the project sets lengthens it.
    #[test]
    fn an_unset_project_value_keeps_a_shorter_machine_value() {
        let p = Policies {
            machine: PolicyFile {
                runs: RunsSection {
                    keep_days: Some(7),
                    keep_last: Some(2),
                    keep_failed_days: Some(14),
                    ..Default::default()
                },
                ..Default::default()
            },
            project: PolicyFile::default(),
        };
        assert_eq!(
            p.retention(),
            RetentionSettings {
                keep_days: 7,
                keep_last: 2,
                keep_failed_days: 14
            }
        );
    }

    #[test]
    fn a_keep_value_out_of_range_is_refused() {
        for key in ["keep_days", "keep_last", "keep_failed_days"] {
            for bad in ["0", "3651"] {
                let e = parse(&format!("runs:\n  {key}: {bad}\n")).unwrap_err();
                assert!(e.contains(&format!("runs.{key}")), "{e}");
            }
        }
        assert!(parse("runs:\n  keep_days: 1\n").is_ok());
        assert!(parse("runs:\n  keep_days: 3650\n").is_ok());
    }

    /// `runs.start_key_days` reads within 1 to 365 days and names the key
    /// when it is out of range; a project file only lengthens it.
    #[test]
    fn start_key_days_is_checked_and_a_project_only_lengthens_it() {
        let ten = parse("runs:\n  start_key_days: 10\n").unwrap();
        assert_eq!(ten.runs.start_key_days, Some(10));
        for bad in ["0", "366"] {
            let e = parse(&format!("runs:\n  start_key_days: {bad}\n")).unwrap_err();
            assert!(e.contains("runs.start_key_days"), "{e}");
        }
        assert!(parse("runs:\n  other: 1\n").is_err());
        let both = |m: Option<u32>, p: Option<u32>| Policies {
            machine: PolicyFile {
                runs: RunsSection {
                    start_key_days: m,
                    ..Default::default()
                },
                ..Default::default()
            },
            project: PolicyFile {
                runs: RunsSection {
                    start_key_days: p,
                    ..Default::default()
                },
                ..Default::default()
            },
        };
        assert_eq!(both(None, None).start_key_days(), 7);
        assert_eq!(both(Some(30), Some(3)).start_key_days(), 30);
        assert_eq!(both(Some(3), Some(30)).start_key_days(), 30);
        assert_eq!(both(Some(3), None).start_key_days(), 3);
        assert_eq!(both(None, Some(3)).start_key_days(), 7);
        assert!(summary(&ten).contains("runs.start_key_days 10"));
    }
}

#[cfg(test)]
mod health_tests {
    use super::*;

    fn both(machine: &str, project: &str) -> Policies {
        Policies {
            machine: parse(machine).unwrap(),
            project: parse_as(project, PolicySource::Project).unwrap(),
        }
    }

    const DIGEST: PlaybookKey<'static> = PlaybookKey {
        id: "digest",
        global: false,
    };

    #[test]
    fn an_empty_list_is_valid_and_watches_nothing() {
        let p = both("health:\n  playbooks: []\n", "");
        assert!(!p.health_watches(&DIGEST));
    }

    #[test]
    fn an_absent_list_watches_every_playbook() {
        assert!(both("", "").health_watches(&DIGEST));
        assert!(both("health: {}\n", "").health_watches(&DIGEST));
    }

    #[test]
    fn the_project_narrows() {
        let p = both(
            "health:\n  playbooks: [digest, crm]\n",
            "health:\n  playbooks: [crm]\n",
        );
        assert!(!p.health_watches(&DIGEST));
        assert!(p.health_watches(&PlaybookKey {
            id: "crm",
            global: false
        }));
        let p = both("", "health:\n  playbooks: [crm]\n");
        assert!(!p.health_watches(&DIGEST));
    }

    #[test]
    fn an_unknown_health_key_is_refused() {
        let e = parse("health:\n  rules: 3\n").unwrap_err();
        assert!(e.contains("rules"), "{e}");
        let e = parse("health:\n  playbooks: [\"../x\"]\n").unwrap_err();
        assert!(e.contains("health.playbooks"), "{e}");
    }

    #[test]
    fn a_global_entry_matches_a_global_playbook() {
        let p = both("health:\n  playbooks: [\"global:digest\"]\n", "");
        assert!(!p.health_watches(&DIGEST));
        assert!(p.health_watches(&PlaybookKey {
            id: "digest",
            global: true
        }));
        assert!(
            summary(&p.machine).contains("health.playbooks [global:digest]"),
            "{}",
            summary(&p.machine)
        );
    }
}

#[cfg(test)]
mod trust_tests {
    use super::*;

    fn file(value: Option<AgentScriptApproval>) -> PolicyFile {
        PolicyFile {
            trust: trust::TrustSection {
                agent_script_approval: value,
            },
            ..PolicyFile::default()
        }
    }

    fn both(m: Option<AgentScriptApproval>, p: Option<AgentScriptApproval>) -> AgentScriptApproval {
        Policies {
            machine: file(m),
            project: file(p),
        }
        .agent_script_approval()
    }

    #[test]
    fn the_default_is_deny_and_a_project_only_narrows() {
        use AgentScriptApproval::{Allow, Deny};
        assert_eq!(both(None, None), Deny);
        assert_eq!(both(Some(Allow), None), Allow);
        assert_eq!(both(Some(Allow), Some(Deny)), Deny);
        // A project's `allow` never loosens the machine's setting.
        assert_eq!(both(None, Some(Allow)), Deny);
        assert_eq!(both(Some(Deny), Some(Allow)), Deny);
    }

    #[test]
    fn the_section_reads_strictly_and_a_damaged_file_denies() {
        let parsed = parse("trust:\n  agent_script_approval: allow\n").unwrap();
        assert_eq!(
            parsed.trust.agent_script_approval,
            Some(AgentScriptApproval::Allow)
        );
        // The doctor's policy line names it.
        assert!(
            summary(&parsed).contains("trust.agent_script_approval allow"),
            "{}",
            summary(&parsed)
        );
        assert!(parse("trust:\n  agent_script_approval: ask\n").is_err());
        assert!(parse("trust:\n  agent_scripts: allow\n").is_err());

        let dir = tempfile::tempdir().unwrap();
        let machine = dir.path().join("policy.yaml");
        std::fs::write(&machine, "trust:\n  agent_script_approval: allow\n").unwrap();
        let project = dir.path().join("p");
        std::fs::create_dir_all(project.join(".apb")).unwrap();
        assert_eq!(
            agent_script_approval_with(Some(&project), Some(&machine)),
            AgentScriptApproval::Allow
        );
        std::fs::write(project.join(".apb/policy.yaml"), "trust: [").unwrap();
        assert_eq!(
            agent_script_approval_with(Some(&project), Some(&machine)),
            AgentScriptApproval::Deny,
            "a project file that does not read denies"
        );
        std::fs::write(&machine, "trust:\n  unknown: 1\n").unwrap();
        assert_eq!(
            agent_script_approval_with(None, Some(&machine)),
            AgentScriptApproval::Deny,
            "a machine file that does not read denies"
        );
    }

    /// Points the default config dir (a test build's
    /// `APB_TEST_DEFAULT_CONFIG_DIR`) at `dir` until drop.
    struct DefaultDir(Option<std::ffi::OsString>);

    impl DefaultDir {
        fn at(dir: &Path) -> Self {
            let prior = std::env::var_os("APB_TEST_DEFAULT_CONFIG_DIR");
            // SAFETY: under the env test lock the caller holds.
            unsafe { std::env::set_var("APB_TEST_DEFAULT_CONFIG_DIR", dir) };
            DefaultDir(prior)
        }
    }

    impl Drop for DefaultDir {
        fn drop(&mut self) {
            // SAFETY: still under the caller's env test lock.
            unsafe {
                match &self.0 {
                    Some(v) => std::env::set_var("APB_TEST_DEFAULT_CONFIG_DIR", v),
                    None => std::env::remove_var("APB_TEST_DEFAULT_CONFIG_DIR"),
                }
            }
        }
    }

    /// A config dir redirected away from the default one is held to the
    /// default one's file too: its `allow` counts only where the default
    /// one allows as well, and a default file that does not read denies.
    /// Without a redirect the config dir's own file decides.
    #[test]
    fn a_redirected_config_dir_is_held_to_the_default_ones_setting() {
        use AgentScriptApproval::{Allow, Deny};
        const ALLOW: &str = "trust:\n  agent_script_approval: allow\n";
        let _cfg = crate::test_config();
        let here = machine_path().unwrap();
        let default = tempfile::tempdir().unwrap();
        let default_file = default.path().join(POLICY_FILE);
        let _default = DefaultDir::at(default.path());
        assert!(crate::config::config_dir_redirected());

        std::fs::write(&here, ALLOW).unwrap();
        assert_eq!(
            agent_script_approval(None),
            Deny,
            "the default config dir sets nothing"
        );
        std::fs::write(&default_file, "trust: [").unwrap();
        assert_eq!(
            agent_script_approval(None),
            Deny,
            "a default file that does not read denies"
        );
        std::fs::write(&default_file, ALLOW).unwrap();
        assert_eq!(agent_script_approval(None), Allow, "both allow");
        std::fs::write(&here, "trust:\n  agent_script_approval: deny\n").unwrap();
        assert_eq!(
            agent_script_approval(None),
            Deny,
            "the redirected dir only narrows"
        );

        // The default config dir itself: its own file decides.
        drop(_default);
        let _default = DefaultDir::at(here.parent().unwrap());
        assert!(!crate::config::config_dir_redirected());
        std::fs::write(&here, ALLOW).unwrap();
        assert_eq!(agent_script_approval(None), Allow);
    }
}
