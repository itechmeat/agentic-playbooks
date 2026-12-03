//! `apb trust` subcommands: the approvals in the global trust store. A thin
//! dispatch over `apb_core::trust::TrustStore::{entries, revoke}`, the same
//! path the dashboard's Trust view and the MCP trust tools use, and over
//! `apb_core::versioning::approval::approve_version` for an approval by
//! digest.

use std::path::Path;
use std::process::ExitCode;

use apb_core::trust::{Kind, TrustEntry, TrustSelector, TrustStore};
use apb_core::versioning::approval::Approver;
use clap::Subcommand;

use crate::util::{print_json, print_table, sanitize_for_terminal};

#[derive(Subcommand)]
pub(crate) enum TrustAction {
    /// List every approval: kind, id, origin, approval time and digest
    List {
        /// Only this kind: playbook, profile_bundle, connector or
        /// connector_account
        #[arg(long)]
        kind: Option<String>,
        /// Machine-readable output for scripts
        #[arg(long)]
        json: bool,
    },
    /// Revoke approvals. TARGET is a digest (`sha256:...`, exactly that
    /// approval) or an id (every approval recorded under it: all versions of
    /// a playbook, all bundles of a profile). The content then needs a new
    /// approval, or an acknowledge, to run through the MCP gate.
    /// Exit codes: 0 revoked, 2 nothing matched or error
    Revoke {
        target: String,
        /// With an id: only approvals of this kind
        #[arg(long)]
        kind: Option<String>,
        /// Machine-readable output for scripts
        #[arg(long)]
        json: bool,
    },
    /// Approve a playbook version and make it active. A version an import
    /// or an update wrote with scripts is a person's to approve: at an
    /// interactive terminal, with --digest, its exact trust digest (without
    /// it the command prints the digest and the scripts to review and exits
    /// 2), after typing the playbook's id to confirm. Without a terminal it
    /// is an agent's approval, refused unless the machine's policy.yaml sets
    /// trust.agent_script_approval: allow. Refused inside a run step.
    /// Exit codes: 0 approved, 2 refused or error
    Approve {
        id: String,
        /// The version (default: the current one)
        #[arg(long)]
        version: Option<String>,
        /// Definition scope: project (default) or global
        #[arg(long, default_value = "project")]
        scope: String,
        /// The exact trust digest being approved (`sha256:...`)
        #[arg(long)]
        digest: Option<String>,
        /// Machine-readable output for scripts
        #[arg(long)]
        json: bool,
    },
}

pub(crate) fn trust_cmd(root: &Path, action: TrustAction) -> ExitCode {
    match action {
        TrustAction::Approve {
            id,
            version,
            scope,
            digest,
            json,
        } => approve_cmd(
            root,
            &id,
            version.as_deref(),
            &scope,
            digest.as_deref(),
            json,
        ),
        TrustAction::List { kind, json } => match parse_kind(kind.as_deref()) {
            Ok(kind) => list_cmd(kind, json),
            Err(code) => code,
        },
        TrustAction::Revoke { target, kind, json } => match parse_kind(kind.as_deref()) {
            Ok(kind) => revoke_cmd(&target, kind, json),
            Err(code) => code,
        },
    }
}

fn parse_kind(kind: Option<&str>) -> Result<Option<Kind>, ExitCode> {
    match kind {
        None => Ok(None),
        Some(k) => Kind::parse(k).map(Some).ok_or_else(|| {
            eprintln!(
                "unknown kind `{k}`; use playbook, profile_bundle, connector or connector_account"
            );
            ExitCode::from(2)
        }),
    }
}

fn list_cmd(kind: Option<Kind>, as_json: bool) -> ExitCode {
    let entries: Vec<TrustEntry> = TrustStore::load()
        .entries()
        .into_iter()
        .filter(|e| kind.is_none_or(|k| k == e.kind))
        .collect();
    if as_json {
        print_json(&serde_json::to_value(&entries).unwrap_or_default());
        return ExitCode::SUCCESS;
    }
    if entries.is_empty() {
        println!("no approvals");
        return ExitCode::SUCCESS;
    }
    print_entries(&entries);
    ExitCode::SUCCESS
}

fn revoke_cmd(target: &str, kind: Option<Kind>, as_json: bool) -> ExitCode {
    let selector = TrustSelector::parse(target, kind);
    let removed = match TrustStore::load().revoke(&selector) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("trust revoke failed: {e}");
            return ExitCode::from(2);
        }
    };
    if as_json {
        print_json(&serde_json::to_value(&removed).unwrap_or_default());
    } else if !removed.is_empty() {
        println!("revoked {} approval(s):", removed.len());
        print_entries(&removed);
    }
    if removed.is_empty() {
        eprintln!("no approval matches `{target}`");
        return ExitCode::from(2);
    }
    ExitCode::SUCCESS
}

fn approve_cmd(
    root: &Path,
    id: &str,
    version: Option<&str>,
    scope: &str,
    digest: Option<&str>,
    as_json: bool,
) -> ExitCode {
    // The CLI runs in its caller's process: a run step approves nothing
    // through it.
    if let Some(why) = crate::util::StepCaller::from_env().refusal("`apb trust approve`") {
        eprintln!("{why}");
        return ExitCode::from(2);
    }
    let approver = match approver_here(root, id, version, scope, digest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    let step = crate::util::StepCaller::from_env();
    let out =
        match apb_mcp::tools::approve_playbook(root, id, version, scope, digest, approver, &step) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("trust approve failed: {e}");
                return ExitCode::from(2);
            }
        };
    if as_json {
        print_json(&out);
    } else {
        print_approval(&out);
    }
    if out.get("error").is_some() {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    }
}

/// Who this command approves as: a person at an interactive terminal, an
/// agent (under the machine's `trust.agent_script_approval`) without one.
/// For a version holding scripts an import or an update wrote, named by
/// its digest, the person first sees the scripts and types the playbook's
/// id; a terminal that cannot be asked counts as no terminal, and another
/// answer approves nothing (exit 2).
fn approver_here(
    root: &Path,
    id: &str,
    version: Option<&str>,
    scope: &str,
    digest: Option<&str>,
) -> Result<Approver, ExitCode> {
    let agent = || Approver::Agent(apb_core::policy_file::agent_script_approval(Some(root)));
    if !crate::launch::at_terminal() {
        return Ok(agent());
    }
    // Without a digest the answer asks for one; a digest that is not the
    // version's content now is refused by the approval itself.
    let need = digest.and_then(|named| {
        apb_mcp::tools::scripts_to_approve(root, id, version, scope)
            .filter(|need| need.digest == named)
    });
    let Some(need) = need else {
        return Ok(Approver::Person);
    };
    let safe_id = sanitize_for_terminal(id, 128);
    let mut lines = vec![format!(
        "playbook `{safe_id}` ({}) version {} holds scripts an import or an update wrote; approving lets them run as you:",
        sanitize_for_terminal(scope, 16),
        sanitize_for_terminal(&need.version, 64)
    )];
    lines.extend(need.scripts.iter().map(|s| {
        format!(
            "  {}  {}  {} bytes",
            sanitize_for_terminal(&s.path, 200),
            sanitize_for_terminal(&s.sha256, 80),
            s.bytes
        )
    }));
    lines.push(format!("digest {}", need.digest));
    match crate::consent::ask_typed(&lines, "Type the playbook's id to approve these scripts:") {
        None => Ok(agent()),
        Some(typed) if typed == id => Ok(Approver::Person),
        Some(_) => {
            eprintln!(
                "trust approve refused: the id typed is not `{safe_id}`; nothing was approved"
            );
            Err(ExitCode::from(2))
        }
    }
}

/// The text form of an approval answer: the approved version, or why not
/// (with the scripts to review when the digest is required or a person
/// must approve them).
fn print_approval(out: &serde_json::Value) {
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    match out["error"].as_str() {
        None => println!(
            "approved {} @ {} ({}); it is active",
            text(&out["id"]),
            text(&out["version"]),
            text(&out["digest"])
        ),
        Some("digest_required") => {
            // On stdout with the table it introduces, so a pipe keeps both.
            println!(
                "this version was imported with scripts: review them, then approve it with --digest {}",
                text(&out["digest"])
            );
            print_scripts(out);
        }
        Some(apb_mcp::tools::SCRIPT_APPROVAL_NEEDS_A_PERSON) => {
            println!(
                "trust approve refused: on this machine only a person approves the scripts of {} @ {}, at an interactive terminal: review them, then run `{}` there (an agent approves them only where the machine's policy.yaml sets trust.agent_script_approval: allow)",
                sanitize_for_terminal(&text(&out["id"]), 128),
                sanitize_for_terminal(&text(&out["version"]), 64),
                sanitize_for_terminal(&text(&out["command"]), 512)
            );
            print_scripts(out);
        }
        Some("digest_mismatch") => eprintln!(
            "trust approve refused: the version digests to {}, not {}; review it again before approving",
            text(&out["actual"]),
            text(&out["expected"])
        ),
        Some(_) => eprintln!("trust approve refused: {}", text(&out["detail"])),
    }
}

/// The scripts of an approval answer, one row each.
fn print_scripts(out: &serde_json::Value) {
    let mut rows = vec![vec![
        "SCRIPT".to_string(),
        "SHA256".to_string(),
        "BYTES".to_string(),
    ]];
    for s in out["scripts"].as_array().into_iter().flatten() {
        rows.push(vec![
            sanitize_for_terminal(s["path"].as_str().unwrap_or_default(), 200),
            sanitize_for_terminal(s["sha256"].as_str().unwrap_or_default(), 80),
            s["bytes"].to_string(),
        ]);
    }
    print_table(&rows);
}

fn print_entries(entries: &[TrustEntry]) {
    let mut rows: Vec<Vec<String>> = vec![vec![
        "KIND".to_string(),
        "ID".to_string(),
        "ORIGIN".to_string(),
        "APPROVED".to_string(),
        "DIGEST".to_string(),
    ]];
    for e in entries {
        rows.push(vec![
            e.kind.as_str().to_string(),
            e.id.clone(),
            e.origin_kind.as_str().to_string(),
            apb_core::dismiss::iso_utc(u64::try_from(e.approved_at_ms).unwrap_or(u64::MAX)),
            e.digest.clone(),
        ]);
    }
    print_table(&rows);
}
