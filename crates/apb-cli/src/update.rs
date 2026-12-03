//! `apb update`: a new version of an existing playbook from a YAML file,
//! through the one update entry MCP `playbook_update` uses
//! ([`apb_mcp::tools::playbook::update`]). Refused inside a run step; at an
//! interactive terminal it comes through the `terminal` channel, otherwise
//! through `cli_unattended`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use apb_core::versioning::UpdateVia;
use apb_mcp::tools::{UpdateRequest, UpdateScripts};

use crate::util::{StepCaller, parse_scope, print_json, sanitize_for_terminal};

/// The arguments of `apb update`.
pub(crate) struct UpdateArgs {
    pub id: String,
    pub file: PathBuf,
    pub scope: String,
    pub scripts_dir: Option<PathBuf>,
    pub json: bool,
}

/// Writes `args.file` as the new version of `args.id` in `args.scope`, the
/// scripts of `--scripts-dir` (the whole new tree) when given, and prints
/// the version written, or that nothing changed; for a version that waits
/// for a digest approval, its scripts and the one `apb trust approve`
/// command. A write that found `current` moved prints the version it kept.
/// Exit 0 written or unchanged, 2 on any refusal or conflict.
pub(crate) fn update_cmd(root: &Path, args: &UpdateArgs) -> ExitCode {
    // The CLI runs in its caller's process: a run step does not change a
    // playbook through it.
    if let Some(why) = StepCaller::from_env().refusal("`apb update`") {
        eprintln!("{why}");
        return ExitCode::from(2);
    }
    let scope = match parse_scope(&args.scope) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let yaml = match std::fs::read_to_string(&args.file) {
        Ok(y) => y,
        Err(e) => {
            eprintln!(
                "update failed: cannot read {}: {}",
                sanitize_for_terminal(&args.file.display().to_string(), 512),
                sanitize_for_terminal(&e.to_string(), 512)
            );
            return ExitCode::from(2);
        }
    };
    let scripts = match &args.scripts_dir {
        None => UpdateScripts::Keep,
        Some(dir) => match apb_core::bundle::read_scripts_dir(dir) {
            Ok(tree) => UpdateScripts::Tree(tree),
            Err(e) => {
                eprintln!(
                    "update refused: --scripts-dir: {}",
                    sanitize_for_terminal(&e.to_string(), 1024)
                );
                return ExitCode::from(2);
            }
        },
    };
    let via = if crate::launch::at_terminal() {
        UpdateVia::Terminal
    } else {
        UpdateVia::CliUnattended
    };
    let answer = apb_mcp::tools::update(
        root,
        &UpdateRequest {
            id: &args.id,
            yaml: &yaml,
            scope: Some(scope.as_str()),
            scripts,
            via,
        },
    );
    let out = match answer {
        Ok(out) => out,
        Err(e) => {
            eprintln!(
                "update refused: {}",
                sanitize_for_terminal(&e.to_string(), 2048)
            );
            return ExitCode::from(2);
        }
    };
    if args.json {
        print_json(&out);
    }
    let id = sanitize_for_terminal(&args.id, 128);
    let version = out["version"].as_str().unwrap_or_default();
    let shown = sanitize_for_terminal(version, 64);
    let detail = sanitize_for_terminal(out["detail"].as_str().unwrap_or_default(), 2048);
    match out["error"].as_str() {
        None if args.json => return ExitCode::SUCCESS,
        None if out["unchanged"] == true => {
            println!("{id} ({}): unchanged at {shown}", scope.as_str());
        }
        None => println!("updated {id} ({}) to {shown}", scope.as_str()),
        Some(_) if args.json => return ExitCode::from(2),
        Some("conflict") => {
            eprintln!("update conflict: {detail}");
            eprintln!(
                "{id} ({}) {shown} was written and kept, and is not current",
                scope.as_str()
            );
        }
        Some(_) => {
            eprintln!("update refused: {detail}");
            return ExitCode::from(2);
        }
    }
    print_approval(root, scope, &args.id, version, &out);
    if out.get("error").is_some() {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    }
}

/// The approval part of an update's answer `out` for `version` of `id`:
/// the scripts and the `apb trust approve` command of a version that waits
/// for a digest approval, or that its state could not be read.
fn print_approval(
    root: &Path,
    scope: apb_core::scope::Scope,
    id: &str,
    version: &str,
    out: &serde_json::Value,
) {
    match out["approval"].as_str() {
        Some("digest_required") => {
            println!("its scripts:");
            for s in out["scripts"].as_array().into_iter().flatten() {
                println!(
                    "  {}  {}  {} bytes",
                    sanitize_for_terminal(s["path"].as_str().unwrap_or_default(), 200),
                    sanitize_for_terminal(s["sha256"].as_str().unwrap_or_default(), 80),
                    s["bytes"]
                );
            }
            let parent = match scope {
                apb_core::scope::Scope::Project => root.join(".apb"),
                apb_core::scope::Scope::Global => {
                    apb_core::store::global_playbooks_parent().unwrap_or_default()
                }
            };
            crate::import_preview::print_approval_hint(
                &parent.join("playbooks").join(id),
                scope,
                id,
                version,
            );
        }
        Some("unknown") => eprintln!(
            "whether it waits for an approval could not be read: {}",
            sanitize_for_terminal(out["approval_error"].as_str().unwrap_or_default(), 1024)
        ),
        _ => {}
    }
}
