//! Playbook minor-version machinery: the single point where the core emits
//! a version number (spec 10.2). Version folders are immutable; each change creates
//! a new version via atomic rename from a temporary folder.
//!
//! Note on YAML: `create_version` serializes the playbook back through
//! serde (canonical YAML), not preserving the original text verbatim, so
//! comments and formatting of the input YAML do not survive writing. For
//! the editor this is expected (source of truth - model), but hand edits with
//! comments will lose formatting.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::content::TreeFile;
use crate::fsutil::atomic_write;
use crate::launch::floor::{self, FloorKey, SaveAuthority, SaveChannel};
use crate::profile_store::PlaybookOrigin;
use crate::registry::{Registry, is_frozen_dir, is_safe_segment, list_versions, parse_version};
use crate::schema::{Playbook, SchemaError};
use crate::validate::{Issue, Severity, ValidationContext, validate};

pub mod approval;
pub mod current;
mod diff;
mod error;
mod imported;
mod sidecar;

pub use crate::candidate::policy::{PromotePolicy, promote_policy};
pub use diff::{EdgeCorrespondence, EdgeOrderChange, VersionDiff, diff_definitions, line_diff};
pub use error::VersioningError;
pub use imported::{
    BundleOrigin, ImportProvenance, MAX_FILE_NAME, ScriptEntry, UpdateOrigin, UpdateVia,
    sanitize_file_name,
};
pub use sidecar::read_current_pointer;
pub(crate) use sidecar::written_digest;
pub(crate) use sidecar::{CREATED_BY_IMPORT, ImportRecord, import_record_in};
pub use sidecar::{
    TrialRecord, VersionProvenance, read_provenance_in, supersede_candidate_locked, update_trial_in,
};

const MAX_RENAME_ATTEMPTS: u32 = 100;

/// A playbook store: the parent of its `playbooks/` directory and the
/// origin its definitions are validated and floored as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybookStore {
    pub parent: PathBuf,
    pub origin: PlaybookOrigin,
}

impl PlaybookStore {
    /// The store of the project at `root`: `<root>/.apb`.
    pub fn project(root: &Path) -> Self {
        PlaybookStore {
            parent: root.join(".apb"),
            origin: PlaybookOrigin::Project,
        }
    }

    /// The global store at `parent` (the caller passes
    /// [`crate::store::global_playbooks_parent`]).
    pub fn global(parent: PathBuf) -> Self {
        PlaybookStore {
            parent,
            origin: PlaybookOrigin::Global,
        }
    }

    /// The directory holding the store's playbooks: `<parent>/playbooks`.
    pub fn playbooks_dir(&self) -> PathBuf {
        self.parent.join("playbooks")
    }
}

/// What a save does with the scripts of the version it writes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveScripts {
    /// Carry the base version's scripts (every ordinary save).
    Carry,
    /// Write the version without scripts, and without an import record.
    None,
}

/// One save of a playbook definition through [`save_definition_in`].
#[derive(Debug, Clone, Copy)]
pub struct SaveRequest<'a> {
    pub yaml: &'a str,
    /// The version the write is pinned to (an update passes the `current`
    /// it read): the playbook and this version must exist, the new version
    /// is numbered from it and carries its scripts and layout, `current`
    /// moves only while it still names it, and "unchanged" compares with
    /// it. `None` writes on whatever `current` names.
    pub base_version: Option<&'a str>,
    pub version_override: Option<&'a str>,
    pub make_current: bool,
    pub channel: SaveChannel,
    pub scripts: SaveScripts,
}

fn advance_minor_pair(major: u32, minor: u32) -> Result<(u32, u32), ()> {
    match minor.checked_add(1) {
        Some(next_minor) => Ok((major, next_minor)),
        None => major
            .checked_add(1)
            .map(|next_major| (next_major, 0))
            .ok_or(()),
    }
}

/// Next available minor version from `base` = `X.Y.Z`: candidate `X.(Y+1).0`,
/// if collision with `existing` minor, increment, patch reset to 0.
/// Invalid `base` (not three numeric segments) yields safe default `1.0.0`.
/// If minor is exhausted, major is incremented (explicit safeguard against looping on `u32::MAX`).
pub fn next_minor_version(base: &str, existing: &[String]) -> String {
    let Some((mut major, minor, _)) = parse_version(base) else {
        return "1.0.0".to_string();
    };
    let taken: HashSet<&str> = existing.iter().map(String::as_str).collect();
    let Ok((next_major, mut next_minor)) = advance_minor_pair(major, minor) else {
        return format!("{major}.{minor}.0");
    };
    major = next_major;
    loop {
        let candidate = format!("{major}.{next_minor}.0");
        if !taken.contains(candidate.as_str()) {
            return candidate;
        }
        let Ok((next_major, next)) = advance_minor_pair(major, next_minor) else {
            return candidate;
        };
        major = next_major;
        next_minor = next;
    }
}

/// Next available patch version from `base` = `X.Y.Z`: candidate `X.Y.(Z+1)`.
/// Invalid `base` yields safe default `1.0.0`; create_patch_version
/// separately rejects such base before creating the version.
pub fn next_patch_version(base: &str, existing: &[String]) -> String {
    let Some((major, minor, patch)) = parse_version(base) else {
        return "1.0.0".to_string();
    };
    let taken: HashSet<&str> = existing.iter().map(String::as_str).collect();
    let Some(mut next_patch) = patch.checked_add(1) else {
        return next_minor_version(base, existing);
    };

    loop {
        let candidate = format!("{major}.{minor}.{next_patch}");
        if !taken.contains(candidate.as_str()) {
            return candidate;
        }
        let Some(next) = next_patch.checked_add(1) else {
            return next_minor_version(base, existing);
        };
        next_patch = next;
    }
}

/// Creates a new immutable minor version of a playbook: validation, temp build, atomic rename.
pub fn create_version(
    root: &Path,
    id: &str,
    new_yaml: &str,
    base_version: Option<&str>,
    make_current: bool,
) -> Result<String, VersioningError> {
    create_version_with_override(root, id, new_yaml, base_version, None, make_current)
}

/// Same as `create_version`, but when `version_override` is `Some`, that exact
/// `major.minor.patch` is used instead of the computed next minor version,
/// provided it is free. A `version_override` that is not valid semver, or
/// that already exists for this playbook, is rejected with
/// `VersioningError::Conflict` naming the problem. `version_override: None`
/// keeps today's auto-assign behavior unchanged.
pub fn create_version_with_override(
    root: &Path,
    id: &str,
    new_yaml: &str,
    base_version: Option<&str>,
    version_override: Option<&str>,
    make_current: bool,
) -> Result<String, VersioningError> {
    create_version_impl(
        &PlaybookStore::project(root),
        id,
        &NewVersion {
            yaml: new_yaml,
            base_version,
            version_override,
            make_current,
            imported_scripts: None,
            imported: None,
            channel: SaveChannel::Person,
        },
    )?
    .into_result()
}

/// What [`create_version_impl`] writes. `imported_scripts` is `Some` only for
/// an import of a format-2 bundle (see [`crate::bundle`]): those files (maybe
/// none) become the new version's `scripts/` and the base version's scripts
/// are not carried. `None` carries the base's scripts along, as every
/// ordinary save does. `imported` is `Some` for every import: the version
/// is then recorded as `created_by: import` with that provenance, its
/// `digest` set to the trust digest of the version written.
struct NewVersion<'a> {
    yaml: &'a str,
    /// A pinned base (see [`SaveRequest::base_version`]).
    base_version: Option<&'a str>,
    version_override: Option<&'a str>,
    make_current: bool,
    imported_scripts: Option<&'a [TreeFile]>,
    imported: Option<&'a ImportProvenance>,
    /// The channel the version comes through (its launch floor check).
    channel: SaveChannel,
}

/// What [`create_version_impl`] wrote: the version, and the conflict of a
/// pinned write whose base stopped being `current` while it wrote (the
/// version is kept, not current).
struct Created {
    version: String,
    conflict: Option<VersioningError>,
}

impl Created {
    fn into_result(self) -> Result<String, VersioningError> {
        match self.conflict {
            Some(e) => Err(e),
            None => Ok(self.version),
        }
    }

    fn into_saved(self) -> Result<Saved, VersioningError> {
        Ok(Saved {
            version: self.into_result()?,
            unchanged: false,
        })
    }
}

fn create_version_impl(
    store: &PlaybookStore,
    id: &str,
    req: &NewVersion<'_>,
) -> Result<Created, VersioningError> {
    if !is_safe_segment(id) {
        return Err(VersioningError::NotFound(id.to_string()));
    }

    let playbook_dir = store.playbooks_dir().join(id);
    // A pinned write never creates a playbook: its playbook and its base
    // must be there when it starts.
    if let Some(base) = req.base_version {
        require_pinned_base(&playbook_dir, id, base)?;
    }
    let is_new = !playbook_dir.is_dir();
    if is_new {
        crate::bundled::refuse_reserved_id(id)?;
    }

    // A frozen playbook refuses every new version. A brand-new playbook cannot
    // be frozen (it does not exist yet), so only guard existing ones.
    if !is_new && is_frozen_dir(&playbook_dir) {
        return Err(VersioningError::Frozen(id.to_string()));
    }

    let base = if is_new {
        None
    } else if let Some(v) = req.base_version {
        Some(v.to_string())
    } else {
        Some(read_current(&playbook_dir)?)
    };

    let existing = if is_new {
        Vec::new()
    } else {
        list_versions(&playbook_dir)?
    };

    let (mut version, bump) = if let Some(v) = req.version_override {
        if !is_safe_segment(v) {
            return Err(VersioningError::NotFound(format!("{id}@{v}")));
        }
        if parse_version(v).is_none() {
            return Err(VersioningError::Conflict(format!("invalid version `{v}`")));
        }
        if existing.iter().any(|e| e.as_str() == v) {
            return Err(VersioningError::Conflict(format!(
                "version `{v}` already exists for playbook `{id}`"
            )));
        }
        (v.to_string(), VersionBump::Fixed)
    } else if is_new {
        ("1.0.0".to_string(), VersionBump::Minor)
    } else {
        (
            next_minor_version(base.as_deref().unwrap_or("1.0.0"), &existing),
            VersionBump::Minor,
        )
    };

    let mut playbook = Playbook::from_yaml(req.yaml).map_err(schema_err)?;
    playbook.version = version.clone();
    playbook.id = id.to_string();

    validate_in(&store.parent, store.origin, &playbook)?;

    let authority = SaveAuthority {
        key: floor_key_in(&store.parent, store.origin, id)?,
        channel: req.channel,
    };

    if is_new {
        fs::create_dir_all(&playbook_dir)?;
    }

    let scripts = match req.imported_scripts {
        Some(files) => VersionScripts::Imported(files),
        None => VersionScripts::CarryFrom(base.as_deref()),
    };
    // Scripts carried from a base an import wrote, and nobody approved yet,
    // are still that import's code: the new version keeps its record, so
    // the approval by digest stays required (a save is no way around it).
    let inherited = match req.imported_scripts {
        None => inherited_import(&playbook_dir, base.as_deref())?,
        Some(_) => None,
    };
    let imported = match req.imported {
        Some(own) if own.scripts.is_empty() => Some(ImportProvenance {
            scripts: inherited.map(|i| i.scripts).unwrap_or_default(),
            ..own.clone()
        }),
        Some(own) => Some(own.clone()),
        None => inherited,
    };
    let provenance = VersionProvenance {
        created_by: if req.imported.is_some() {
            CREATED_BY_IMPORT
        } else {
            "user"
        }
        .to_string(),
        ..Default::default()
    };
    // A version that carries an import record is published only after the
    // record is in place: no crash leaves its scripts without it.
    let record = import_record(&provenance, imported.as_ref());
    let version_path = match commit_version_dir(
        &playbook_dir,
        &version,
        &playbook,
        scripts,
        bump,
        &authority,
        record.as_ref(),
    ) {
        Ok(path) => path,
        Err(e) => {
            // A playbook this call created has no version and no `current`:
            // leave nothing, so the next attempt starts it afresh.
            if is_new {
                discard_new_playbook_dir(&playbook_dir);
            }
            return Err(e);
        }
    };
    version = version_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    if let Err(e) = finish_version(store, id, &version, base.as_deref(), provenance, imported) {
        discard_version(&playbook_dir, &version_path, &version, record.is_some());
        if is_new {
            discard_new_playbook_dir(&playbook_dir);
        }
        return Err(e);
    }

    // A version a person writes ends the trial of a forward patch made from
    // an older line: promoting that candidate later would undo this one.
    // Made current, the move ends it itself and its history line says so.
    if is_new || req.make_current {
        let mut moved = current::MoveCurrent::created(&version);
        // A pinned write moves `current` only while it still names the base.
        moved.expected_from = req.base_version.map(Some);
        match current::move_current(&playbook_dir, &moved) {
            Ok(_) => {}
            Err(current::MoveError::Stale { actual }) if req.base_version.is_some() => {
                supersede_candidate(&playbook_dir, None, &format!("a person created {version}"))?;
                let base = req.base_version.unwrap_or_default();
                let conflict = VersioningError::CurrentMoved {
                    detail: format!(
                        "{} while {version} was written: {version} was kept and is not current",
                        moved_from(id, base, actual.as_deref())
                    ),
                    kept: version.clone(),
                };
                return Ok(Created {
                    version,
                    conflict: Some(conflict),
                });
            }
            Err(e) => {
                if is_new {
                    discard_new_playbook_dir(&playbook_dir);
                }
                return Err(e.into_versioning(id));
            }
        }
    } else {
        supersede_candidate(&playbook_dir, None, &format!("a person created {version}"))?;
    }

    Ok(Created {
        version,
        conflict: None,
    })
}

/// The record a version carrying `imported` is published with: its
/// `provenance` with that import record, the digest still empty until
/// [`finish_version`] stamps it. `None` without an import record.
fn import_record(
    provenance: &VersionProvenance,
    imported: Option<&ImportProvenance>,
) -> Option<VersionProvenance> {
    imported.map(|i| VersionProvenance {
        imported: Some(i.clone()),
        ..provenance.clone()
    })
}

/// Removes a committed version whose finishing failed, and the import
/// record its publication wrote first (`recorded`): no record outlives its
/// version through a failure (a crash can leave one; it only holds).
fn discard_version(playbook_dir: &Path, version_path: &Path, version: &str, recorded: bool) {
    let _ = remove_dir_all(version_path);
    if recorded {
        let _ = fs::remove_file(sidecar_path(playbook_dir, version));
    }
}

/// Refuses a write pinned to `base` unless the playbook of `playbook_dir`
/// and its version `base` exist: `NotFound(<id>@<base>)`.
fn require_pinned_base(playbook_dir: &Path, id: &str, base: &str) -> Result<(), VersioningError> {
    let there = is_safe_segment(id)
        && is_safe_segment(base)
        && playbook_dir.is_dir()
        && playbook_dir.join(base).is_dir();
    if there {
        Ok(())
    } else {
        Err(VersioningError::NotFound(format!("{id}@{base}")))
    }
}

/// The words of a pinned write whose base stopped being `current`.
fn moved_from(id: &str, base: &str, actual: Option<&str>) -> String {
    format!(
        "the current version of `{id}` moved from {base} to {}",
        actual.unwrap_or("none")
    )
}

/// The import record of `base` (a version of the playbook in
/// `playbook_dir`) that a version carrying its scripts keeps: the base was
/// imported with scripts (or kept such a record itself) and its content is
/// not approved. A base whose digest cannot be read counts as not approved.
/// A base whose record cannot be told ([`ImportRecord::Unknown`]) and is not
/// approved refuses the save: the new version would carry no record, so it
/// would run without the approval the base waits for.
pub(crate) fn inherited_import(
    playbook_dir: &Path,
    base: Option<&str>,
) -> Result<Option<ImportProvenance>, VersioningError> {
    let Some(base) = base else {
        return Ok(None);
    };
    let record = import_record_in(playbook_dir, base);
    if !record.holds() {
        return Ok(None);
    }
    let approved = written_digest(&playbook_dir.join(base))
        .is_ok_and(|d| crate::trust::TrustStore::load().is_approved(&d));
    match record {
        _ if approved => Ok(None),
        ImportRecord::Recorded(imported) => Ok(Some(*imported)),
        _ => Err(VersioningError::Conflict(format!(
            "the provenance of version {base} (meta/{base}.yaml) does not read, or names an import without its record, and its content is not approved: a version saved on top of it would run without the approval it waits for; approve version {base} by its digest first (`apb trust approve` at an interactive terminal names it), then save again"
        ))),
    }
}

/// Everything a committed `version` gets after its directory: the layout
/// of `base`, and its provenance with `imported` (see [`write_with_import`]).
/// On a failure the caller removes the version: one whose import record
/// did not land would run without the approval it needs.
fn finish_version(
    store: &PlaybookStore,
    id: &str,
    version: &str,
    base: Option<&str>,
    provenance: VersionProvenance,
    imported: Option<ImportProvenance>,
) -> Result<(), VersioningError> {
    let playbook_dir = store.playbooks_dir().join(id);
    if let Some(base) = base {
        copy_parent_layout(&playbook_dir, base, version)?;
    }
    write_with_import(&playbook_dir, version, provenance, imported)
}

/// Writes `provenance` for the committed `version` of the playbook in
/// `playbook_dir`, with `imported` (when there is one) stamped with the
/// trust digest of the version written: what an approval of it must name.
fn write_with_import(
    playbook_dir: &Path,
    version: &str,
    mut provenance: VersionProvenance,
    imported: Option<ImportProvenance>,
) -> Result<(), VersioningError> {
    if let Some(imported) = imported {
        let digest = written_digest(&playbook_dir.join(version))?;
        provenance.imported = Some(ImportProvenance { digest, ..imported });
    }
    write_provenance_in(playbook_dir, version, &provenance)
}

/// The one save path for a playbook definition written through apb: MCP
/// `playbook_create` / `playbook_update`, the dashboard editor, and
/// `apb import`. Creates the new version exactly like
/// [`create_version_with_override`] and then applies the one trust rule for
/// saves: a definition saved through apb is a user-authorized local write,
/// so the digest of the version it wrote is approved (`LocallyApproved`,
/// spec 3.1 and the profiles spec 9.4: auto-approve is trust in the result of
/// an authorized operation). Content that changes outside apb - a hand edit,
/// a `git pull`, a copied directory - never passes here and stays untrusted.
///
/// The save writes the YAML, not the scripts: the new version carries the
/// base version's `scripts/` along. So the result is approved only when that
/// carried code was already approved - the new version has no scripts, or the
/// base version's own digest is approved and the scripts are unchanged. A save
/// on top of scripts nobody approved (a repository update, a cloned project)
/// leaves the new version untrusted like its base.
///
/// Approval is best effort: the version is already committed when it runs,
/// so a trust-store write failure is reported on stderr rather than turning
/// a completed save into an error (the playbook then runs only with an
/// explicit acknowledge, like any untrusted one).
///
/// A save whose definition equals the current version's (issue #67 item 9:
/// compared in the stored, normalized form with the `version:` field set
/// aside, so a re-sent copy or a bare version bump counts as no change)
/// writes nothing: no version is created and the current one is returned
/// with [`Saved::unchanged`] set. Trust is untouched, because nothing new was
/// written. An explicit `version_override` always creates that version.
pub fn save_definition(
    root: &Path,
    id: &str,
    yaml: &str,
    version_override: Option<&str>,
    make_current: bool,
) -> Result<Saved, VersioningError> {
    save_definition_by(
        root,
        id,
        yaml,
        version_override,
        make_current,
        SaveChannel::Person,
    )
}

/// [`save_definition`] through `channel`: an agent channel may not declare
/// a looser `agent_launch` than the playbook's launch floor
/// (`launch_policy_loosened`), and the dashboard editor's save lowers the
/// floor only to a lowering the person confirmed (see
/// [`crate::launch::floor`]).
pub fn save_definition_by(
    root: &Path,
    id: &str,
    yaml: &str,
    version_override: Option<&str>,
    make_current: bool,
    channel: SaveChannel,
) -> Result<Saved, VersioningError> {
    save_definition_in(
        &PlaybookStore::project(root),
        id,
        &SaveRequest {
            yaml,
            base_version: None,
            version_override,
            make_current,
            channel,
            scripts: SaveScripts::Carry,
        },
    )
}

/// [`save_definition_by`] over any store (a project's or the global one):
/// the store's validation origin and launch floor, the move of its
/// `current` with its history line, and the approval of the written digest
/// when its scripts are vouched. A pinned `base_version` writes on that
/// version (see [`SaveRequest::base_version`]); `SaveScripts::None` writes
/// the version without scripts, and an otherwise equal definition is
/// "unchanged" only when the compared version holds no script either.
pub fn save_definition_in(
    store: &PlaybookStore,
    id: &str,
    req: &SaveRequest<'_>,
) -> Result<Saved, VersioningError> {
    let playbook_dir = store.playbooks_dir().join(id);
    let no_scripts = req.scripts == SaveScripts::None;
    if req.version_override.is_none()
        && let Some(version) = unchanged_against(&playbook_dir, id, req.base_version, |v| {
            same_definition(&playbook_dir, v, id, req.yaml)
                && (!no_scripts || same_scripts(&playbook_dir.join(v), &[]))
        })?
    {
        return Ok(Saved {
            version,
            unchanged: true,
        });
    }
    let base = match req.base_version {
        Some(base) => Some(base.to_string()),
        None if is_safe_segment(id) => read_current_pointer(&playbook_dir),
        None => None,
    };
    let created = create_version_impl(
        store,
        id,
        &NewVersion {
            yaml: req.yaml,
            base_version: req.base_version,
            version_override: req.version_override,
            make_current: req.make_current,
            imported_scripts: match req.scripts {
                SaveScripts::Carry => None,
                SaveScripts::None => Some(&[]),
            },
            imported: None,
            channel: req.channel,
        },
    )?;
    // A pinned write that lost `current` keeps its version and records no
    // approval: nobody asked for that version as it stands.
    if created.conflict.is_none() {
        approve_written(store, id, &created.version, base.as_deref(), "saved");
    }
    created.into_saved()
}

/// The version a write that `same` finds equal answers `unchanged` with:
/// the pinned `base` while it is still `current` (equal while `current`
/// names another version is a conflict, nothing written), else `current`.
/// A pinned write of a missing playbook or base is not found.
fn unchanged_against(
    playbook_dir: &Path,
    id: &str,
    base: Option<&str>,
    same: impl Fn(&str) -> bool,
) -> Result<Option<String>, VersioningError> {
    let Some(base) = base else {
        if !is_safe_segment(id) {
            return Ok(None);
        }
        return Ok(read_current_pointer(playbook_dir).filter(|current| same(current)));
    };
    require_pinned_base(playbook_dir, id, base)?;
    if !same(base) {
        return Ok(None);
    }
    match read_current_pointer(playbook_dir) {
        Some(current) if current == base => Ok(Some(current)),
        actual => Err(VersioningError::Conflict(format!(
            "{} while this update was prepared: nothing was written",
            moved_from(id, base, actual.as_deref())
        ))),
    }
}

/// What [`save_definition`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    /// The version the definition now lives in: the new one, or the current
    /// one when nothing changed.
    pub version: String,
    /// The definition equaled the current version's, so no version was
    /// created.
    pub unchanged: bool,
}

impl Saved {
    /// The answer every save surface (MCP, HTTP) gives for playbook `id`: the
    /// version, plus `unchanged: true` when nothing was written.
    pub fn answer(&self, id: &str) -> serde_json::Value {
        if self.unchanged {
            serde_json::json!({ "id": id, "version": self.version, "unchanged": true })
        } else {
            serde_json::json!({ "id": id, "version": self.version })
        }
    }
}

/// Where the scripts of an imported version come from.
#[derive(Debug, Clone, Copy)]
pub enum ImportedScripts<'a> {
    /// A format-2 bundle is authoritative: these files, and only these,
    /// become the version's `scripts/` (an empty list means none).
    Bundle(&'a [TreeFile]),
    /// A format-1 bundle has no notion of scripts: the current version's
    /// `scripts/` is carried along, as an ordinary save does.
    CarryCurrent,
}

/// A new playbook `id` written by a person together with its own
/// `scripts` (relative to the version's `scripts/`), as `version` made
/// current, through the same publication as every save (`apb demo`). It is
/// neither marked imported nor approved: a start of it asks for the same
/// acknowledgement as any playbook nobody approved.
pub fn create_with_scripts(
    root: &Path,
    id: &str,
    yaml: &str,
    version: &str,
    scripts: &[TreeFile],
) -> Result<String, VersioningError> {
    create_version_impl(
        &PlaybookStore::project(root),
        id,
        &NewVersion {
            yaml,
            base_version: None,
            version_override: Some(version),
            make_current: true,
            imported_scripts: Some(scripts),
            imported: None,
            channel: SaveChannel::Person,
        },
    )?
    .into_result()
}

/// The import path behind `apb import` (see [`crate::bundle`]). Creates the
/// YAML and its scripts as ONE new version: the scripts are written into the
/// version's staging `scripts/` directory and the directory is committed by
/// the usual atomic rename, so the definition digest that trust later binds
/// to ([`crate::scope::definition_digest`]) is computed over the final
/// content of a complete version, never over a YAML written first and
/// patched with scripts afterwards.
///
/// Trust: an imported version is never auto-approved, with or without
/// scripts. A bundle is a file from elsewhere that the local user did not
/// write, so nothing here vouches for it; the version stays untrusted until
/// the normal approval (MCP `playbook_approve` or an explicit acknowledge at
/// run start).
///
/// An import equal to the current version (the same definition, compared as
/// [`save_definition`] does, and for a format-2 bundle the same scripts)
/// writes nothing and returns the current version with [`Saved::unchanged`]
/// set; its trust is untouched. That holds when the bundle names no version
/// or names the current one (the same bundle imported again); any other
/// `version_override` creates that version.
///
/// The `scripts` paths must already be validated by the caller (the bundle's
/// shared script path check and its size limits); this function writes what
/// it is given.
pub fn save_imported(
    root: &Path,
    id: &str,
    yaml: &str,
    version_override: Option<&str>,
    make_current: bool,
    scripts: ImportedScripts<'_>,
    provenance: &ImportProvenance,
) -> Result<Saved, VersioningError> {
    save_imported_in(
        &PlaybookStore::project(root),
        id,
        yaml,
        None,
        version_override,
        make_current,
        scripts,
        provenance,
        SaveChannel::Person,
    )
}

/// [`save_imported`] over any store, through `channel`, and optionally
/// pinned to `base_version` (see [`SaveRequest::base_version`]): the import
/// path an update with changed scripts writes through
/// ([`crate::bundle::update_with_scripts`]). Never approved by the write.
#[allow(clippy::too_many_arguments)]
pub fn save_imported_in(
    store: &PlaybookStore,
    id: &str,
    yaml: &str,
    base_version: Option<&str>,
    version_override: Option<&str>,
    make_current: bool,
    scripts: ImportedScripts<'_>,
    provenance: &ImportProvenance,
    channel: SaveChannel,
) -> Result<Saved, VersioningError> {
    if let Some(current) =
        unchanged_import(store, id, yaml, base_version, version_override, scripts)?
    {
        return Ok(Saved {
            version: current,
            unchanged: true,
        });
    }
    // No approve_written here, by design: an import cannot vouch for a
    // definition it did not produce.
    create_version_impl(
        store,
        id,
        &NewVersion {
            yaml,
            base_version,
            version_override,
            make_current,
            imported_scripts: match scripts {
                ImportedScripts::Bundle(files) => Some(files),
                ImportedScripts::CarryCurrent => None,
            },
            imported: Some(provenance),
            channel,
        },
    )?
    .into_saved()
}

/// The version of playbook `id` in `store` an import of `yaml` with
/// `scripts` as `version_override` answers `unchanged` with, writing
/// nothing: no other version is named, the same definition (compared as
/// [`save_definition`] does) and, for a format-2 bundle, the same scripts,
/// compared with the pinned `base` or else `current` (see
/// [`unchanged_against`]). Shared by the import and its preview, so both
/// say the same.
pub(crate) fn unchanged_import(
    store: &PlaybookStore,
    id: &str,
    yaml: &str,
    base: Option<&str>,
    version_override: Option<&str>,
    scripts: ImportedScripts<'_>,
) -> Result<Option<String>, VersioningError> {
    let playbook_dir = store.playbooks_dir().join(id);
    unchanged_against(&playbook_dir, id, base, |version| {
        version_override.is_none_or(|v| v == version)
            && same_definition(&playbook_dir, version, id, yaml)
            && match scripts {
                ImportedScripts::CarryCurrent => true,
                ImportedScripts::Bundle(files) => same_scripts(&playbook_dir.join(version), files),
            }
    })
}

/// Whether the `scripts/` of `version_dir` holds exactly `files` (paths,
/// bytes and executable bits). A missing `scripts/` holds nothing; a tree
/// that cannot be read is never the same.
pub(crate) fn same_scripts(version_dir: &Path, files: &[TreeFile]) -> bool {
    let scripts_dir = version_dir.join("scripts");
    let mut have = if scripts_dir.is_dir() {
        match crate::content::read_tree_files(&scripts_dir, &crate::content::TreeLimits::default())
        {
            Ok((have, _)) => have,
            Err(_) => return false,
        }
    } else {
        Vec::new()
    };
    let mut want = files.to_vec();
    have.sort_by(|a, b| a.rel.cmp(&b.rel));
    want.sort_by(|a, b| a.rel.cmp(&b.rel));
    have == want
}

/// Whether `yaml`, stored as playbook `id`, would be the same definition as
/// `<playbook_dir>/<version>`: both sides go through the exact serialization
/// a save writes, with the version field and the id pinned, so formatting,
/// comments and the version number do not count as a change. Anything that
/// does not parse is a change (the save then reports its own error).
pub(crate) fn same_definition(playbook_dir: &Path, version: &str, id: &str, yaml: &str) -> bool {
    let normalized = |text: &str| canonical_definition(text, id, version).ok();
    let Ok(stored) = fs::read_to_string(playbook_dir.join(version).join("playbook.yaml")) else {
        return false;
    };
    match (normalized(&stored), normalized(yaml)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// `yaml` as a save writes it for playbook `id` at `version`: parsed and
/// serialized again with the id and the version pinned. What an export
/// carries, so the digest it records is the one the import computes.
pub(crate) fn canonical_definition(
    yaml: &str,
    id: &str,
    version: &str,
) -> Result<String, VersioningError> {
    let mut playbook = Playbook::from_yaml(yaml).map_err(schema_err)?;
    playbook.id = id.to_string();
    playbook_yaml_for_version(&playbook, version)
}

/// The trust half of a write through apb: approves the digest of
/// `<id>/<version>` (its YAML plus its scripts, see
/// [`crate::scope::definition_digest`]) as `LocallyApproved`, because the
/// user asked for that write. Shared by [`save_definition`] and
/// [`restore_from_trash`]. A version with scripts is approved only when they
/// were carried unchanged from `base`, a version whose own digest is already
/// approved; the write never produced them, so it cannot vouch for them.
/// A failure to record trust does not undo the write (the definition is on
/// disk either way); it is reported and the playbook stays untrusted.
/// Scripts an import or an update wrote are never approved here: the save
/// names no digest, which [`approval::scripts_verdict`] asks of their
/// approval.
fn approve_written(store: &PlaybookStore, id: &str, version: &str, base: Option<&str>, what: &str) {
    let playbook_dir = store.playbooks_dir().join(id);
    let digest_of = |v: &str, yaml_of: &str| -> io::Result<(String, String)> {
        let yaml = fs::read_to_string(playbook_dir.join(yaml_of).join("playbook.yaml"))?;
        let d = crate::scope::definition_digest(&yaml, &playbook_dir.join(v))
            .map_err(io::Error::other)?;
        Ok((yaml, d))
    };
    let approved = digest_of(version, version).and_then(|(yaml, digest)| {
        let trust = crate::trust::TrustStore::load();
        if approval::scripts_verdict(
            &playbook_dir,
            version,
            &digest,
            &trust,
            approval::ScriptsAsk::Save,
        ) != approval::ScriptsVerdict::Clear
        {
            return Ok(());
        }
        let scripts_vouched = digest == crate::scope::digest_str(&yaml)
            || base.is_some_and(|b| {
                // The base's YAML digested over the NEW version's scripts equals
                // the base's approved digest exactly when the scripts are the
                // ones that approval covered.
                matches!(
                    (digest_of(b, b), digest_of(version, b)),
                    (Ok((_, base_digest)), Ok((_, carried)))
                        if carried == base_digest && trust.is_approved(&base_digest)
                )
            });
        if !scripts_vouched {
            return Ok(());
        }
        crate::trust::TrustStore::load().approve(
            &digest,
            id,
            crate::trust::OriginKind::LocallyApproved,
        )
    });
    if let Err(e) = approved {
        eprintln!("apb: {what} `{id}` {version} but could not record its trust: {e}");
    }
}

/// Creates immutable patch version from base version without changing current.
pub fn create_patch_version(
    root: &Path,
    id: &str,
    base_version: &str,
    new_yaml: &str,
    run_id: &str,
    classification: &str,
) -> Result<String, VersioningError> {
    create_run_patch_version(
        root,
        id,
        base_version,
        new_yaml,
        run_id,
        classification,
        false,
    )
}

/// [`create_patch_version`] for a run that processes external data or not:
/// a flagged run's version records the run in
/// [`VersionProvenance::external_data_run`], which fences it off from
/// `current`, candidates and other runs.
pub fn create_run_patch_version(
    root: &Path,
    id: &str,
    base_version: &str,
    new_yaml: &str,
    run_id: &str,
    classification: &str,
    external_data: bool,
) -> Result<String, VersioningError> {
    create_patch_version_with(
        root,
        id,
        base_version,
        new_yaml,
        VersionProvenance {
            created_by: "supervisor".to_string(),
            run_id: Some(run_id.to_string()),
            classification: Some(classification.to_string()),
            external_data_run: external_data.then(|| run_id.to_string()),
            ..Default::default()
        },
    )
}

/// [`create_patch_version`] with the provenance the caller composed: the
/// supervisor's in-run patch and its forward patch (`crate::candidate`)
/// share every step but the sidecar.
pub(crate) fn create_patch_version_with(
    root: &Path,
    id: &str,
    base_version: &str,
    new_yaml: &str,
    provenance: VersionProvenance,
) -> Result<String, VersioningError> {
    let classification = provenance.classification.as_deref().unwrap_or_default();
    if !is_safe_segment(id) {
        return Err(VersioningError::NotFound(id.to_string()));
    }
    if !is_safe_segment(base_version) {
        return Err(VersioningError::NotFound(format!("{id}@{base_version}")));
    }
    if !matches!(classification, "improvement" | "workaround") {
        return Err(VersioningError::Validation(vec![Issue::new::<String>(
            "classification",
            Severity::Error,
            None,
            format!("classification `{classification}` must be `improvement` or `workaround`"),
        )]));
    }
    if parse_version(base_version).is_none() {
        return Err(VersioningError::Conflict(format!(
            "invalid version `{base_version}`"
        )));
    }

    let playbook_dir = playbooks_dir(root).join(id);
    if !playbook_dir.is_dir() || !playbook_dir.join(base_version).is_dir() {
        return Err(VersioningError::NotFound(format!("{id}@{base_version}")));
    }
    // Frozen playbooks reject supervisor patches too: the supervisor may only
    // intervene within the current run, never fork the definition.
    if is_frozen_dir(&playbook_dir) {
        return Err(VersioningError::Frozen(id.to_string()));
    }

    let existing = list_versions(&playbook_dir)?;
    let version = next_patch_version(base_version, &existing);
    let mut playbook = Playbook::from_yaml(new_yaml).map_err(schema_err)?;
    playbook.version = version.clone();
    playbook.id = id.to_string();
    validate_playbook(root, &playbook)?;

    // A patch is always an agent's (the supervisor, the forward patch).
    let authority = SaveAuthority {
        key: FloorKey::project_of(root, id)?,
        channel: SaveChannel::Agent,
    };
    let imported = match provenance.imported.clone() {
        Some(own) => Some(own),
        None => inherited_import(&playbook_dir, Some(base_version))?,
    };
    let record = import_record(&provenance, imported.as_ref());
    let version_path = commit_version_dir(
        &playbook_dir,
        &version,
        &playbook,
        VersionScripts::CarryFrom(Some(base_version)),
        VersionBump::Patch,
        &authority,
        record.as_ref(),
    )?;
    let version = version_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let store = PlaybookStore::project(root);
    if let Err(e) = finish_version(
        &store,
        id,
        &version,
        Some(base_version),
        provenance,
        imported,
    ) {
        discard_version(&playbook_dir, &version_path, &version, record.is_some());
        return Err(e);
    }

    Ok(version)
}

/// Writes the provenance of a version outside the immutable version folder.
pub fn write_provenance(
    root: &Path,
    id: &str,
    version: &str,
    provenance: &VersionProvenance,
) -> Result<(), VersioningError> {
    write_provenance_in(
        &playbook_version_dir(root, id, version)?,
        version,
        provenance,
    )
}

/// [`supersede_candidate_locked`] under the playbook's candidate lock.
pub fn supersede_candidate(
    playbook_dir: &Path,
    keep: Option<&str>,
    reason: &str,
) -> Result<Option<String>, VersioningError> {
    if crate::candidate_pointer::read_candidate(playbook_dir).is_none() {
        return Ok(None);
    }
    let lock =
        crate::fsutil::lock_dir(playbook_dir, crate::candidate_pointer::CANDIDATE_LOCK_FILE)?;
    supersede_candidate_locked(playbook_dir, keep, reason, &lock)
}

/// Returns provenance of version if sidecar already exists.
pub fn read_provenance(
    root: &Path,
    id: &str,
    version: &str,
) -> Result<Option<VersionProvenance>, VersioningError> {
    read_provenance_file(&provenance_path(root, id, version)?)
}

/// The sidecar at `path`: none when there is no file, an error when it
/// does not read.
fn read_provenance_file(path: &Path) -> Result<Option<VersionProvenance>, VersioningError> {
    if !path.is_file() {
        return Ok(None);
    }
    let yaml = fs::read_to_string(path)?;
    let provenance =
        yaml_serde::from_str(&yaml).map_err(|e| VersioningError::Schema(e.to_string()))?;
    Ok(Some(provenance))
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
pub struct VersionInfo {
    pub version: String,
    /// Whether `current` points at this version: the one source for "in use"
    /// (promoted) and the only one the listings report.
    pub is_current: bool,
    /// Whether the `candidate` pointer names this version: a forward patch
    /// on trial in the next runs (issue #192, see `crate::candidate`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub is_candidate: bool,
    /// An import wrote this version with scripts and its content is not
    /// approved: it runs only after an approval naming its digest
    /// ([`approval`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub awaiting_approval: bool,
    pub provenance: Option<VersionProvenance>,
}

/// Lists playbook versions with provenance and current marker.
/// Oldest first in semver order, like every version listing
/// ([`crate::registry::list_versions`]).
pub fn list_versions_with_provenance(
    root: &Path,
    id: &str,
) -> Result<Vec<VersionInfo>, VersioningError> {
    list_versions_with_provenance_in(&PlaybookStore::project(root), id)
}

/// [`list_versions_with_provenance`] of a playbook of any store (a
/// project's or the global one).
pub fn list_versions_with_provenance_in(
    store: &PlaybookStore,
    id: &str,
) -> Result<Vec<VersionInfo>, VersioningError> {
    if !is_safe_segment(id) {
        return Err(VersioningError::NotFound(id.to_string()));
    }
    let playbook_dir = store.playbooks_dir().join(id);
    if !playbook_dir.is_dir() {
        return Err(VersioningError::NotFound(id.to_string()));
    }
    let current = fs::read_to_string(playbook_dir.join("current"))
        .ok()
        .map(|s| s.trim().to_string());
    let candidate = crate::candidate_pointer::read_candidate(&playbook_dir);
    let trust = crate::trust::TrustStore::load();
    let registry = crate::registry::Registry::open_dir(&store.parent);
    let mut out = Vec::new();
    for version in list_versions(&playbook_dir)? {
        let is_current = current.as_deref() == Some(version.as_str());
        let is_candidate = candidate.as_deref() == Some(version.as_str());
        let provenance = read_provenance_file(&sidecar_path(&playbook_dir, &version))?;
        let digest = registry
            .as_ref()
            .map_err(|e| e.to_string())
            .and_then(|reg| reg.load(id, Some(&version)).map_err(|e| e.to_string()))
            .and_then(|loaded| loaded.trust_digest().map_err(|e| e.to_string()));
        // The rule of the run gate; a version whose digest cannot be read
        // and that holds scripts an import or an update wrote waits too.
        let awaiting_approval = match digest {
            Ok(digest) => {
                approval::pending_import(&playbook_dir, &version, &digest, &trust).is_some()
            }
            Err(_) => import_record_in(&playbook_dir, &version).holds(),
        };
        out.push(VersionInfo {
            version,
            is_current,
            is_candidate,
            awaiting_approval,
            provenance,
        });
    }
    Ok(out)
}

/// Soft deletion of playbook: moves `.apb/playbooks/<id>` to
/// `.apb/trash/<id>-<ts_millis>`. Runs are not affected.
pub fn delete_playbook(root: &Path, id: &str, ts_millis: u128) -> Result<PathBuf, VersioningError> {
    if !is_safe_segment(id) {
        return Err(VersioningError::NotFound(id.to_string()));
    }
    if !playbooks_dir(root).join(id).is_dir() {
        return Err(VersioningError::NotFound(id.to_string()));
    }
    delete_in(
        &root.join(".apb"),
        &FloorKey::project_of(root, id)?,
        id,
        ts_millis,
    )
}

/// [`delete_playbook`] of a global playbook: moves
/// `<config_dir>/playbooks/<id>` to `<config_dir>/trash/<id>-<ts_millis>`,
/// where the launch floor's scan finds it.
pub fn delete_global_playbook(id: &str, ts_millis: u128) -> Result<PathBuf, VersioningError> {
    if !is_safe_segment(id) {
        return Err(VersioningError::NotFound(id.to_string()));
    }
    let parent = crate::store::global_playbooks_parent()
        .ok_or_else(|| VersioningError::NotFound(id.to_string()))?;
    delete_in(&parent, &FloorKey::global(id), id, ts_millis)
}

/// Moves `<parent>/playbooks/<id>` to `<parent>/trash/<id>-<ts_millis>`,
/// keeping `key`'s floor first.
fn delete_in(
    parent: &Path,
    key: &FloorKey,
    id: &str,
    ts_millis: u128,
) -> Result<PathBuf, VersioningError> {
    let src = parent.join("playbooks").join(id);
    if !src.is_dir() {
        return Err(VersioningError::NotFound(id.to_string()));
    }

    let trash = parent.join("trash");
    fs::create_dir_all(&trash)?;

    let trash_name = format!("{id}-{ts_millis}");
    let dst = trash.join(&trash_name);
    if dst.exists() {
        return Err(VersioningError::Conflict(format!(
            "trash entry `{trash_name}` already exists"
        )));
    }

    // The floor outlives the store directory: a recreate of the id meets it.
    floor::keep_before_removal(key, &src)?;
    fs::rename(&src, &dst)?;
    Ok(dst)
}

/// One deleted playbook in `.apb/trash/`, as every surface lists it
/// (dashboard, `apb trash list`, MCP `playbook_trash_list`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TrashEntry {
    /// The trash folder name `<id>-<deleted_at_ms>`: the exact handle a
    /// restore takes when one id was deleted more than once.
    pub name: String,
    /// The playbook id it restores to.
    pub id: String,
    /// When it was deleted, in Unix milliseconds.
    pub deleted_at_ms: u128,
    /// Its versions in semver order; a restore brings all of them back.
    pub versions: Vec<String>,
    /// The version its `current` pointer names, if any.
    pub current: Option<String>,
    /// A playbook with this id exists again, so a restore would be refused
    /// until that one is deleted.
    pub conflict: bool,
}

/// What a restore brought back.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct RestoredPlaybook {
    pub id: String,
    /// The trash entry it came from.
    pub name: String,
    /// The restored `current` version (its digest is now approved).
    pub current: Option<String>,
    pub versions: Vec<String>,
}

/// The deleted playbooks of the project at `root`, newest deletion first.
/// Folders whose name is not `<id>-<millis>` (nothing apb wrote) are skipped.
/// No trash directory - empty list.
pub fn list_trash(root: &Path) -> Result<Vec<TrashEntry>, VersioningError> {
    let trash = trash_dir(root);
    if !trash.is_dir() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    for entry in fs::read_dir(&trash)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let Some((id, deleted_at_ms)) = parse_trash_name(&name) else {
            continue;
        };
        let dir = entry.path();
        out.push(TrashEntry {
            conflict: playbooks_dir(root).join(&id).exists(),
            versions: list_versions(&dir)?,
            current: read_current_pointer(&dir),
            name,
            id,
            deleted_at_ms,
        });
    }
    out.sort_by(|a, b| {
        b.deleted_at_ms
            .cmp(&a.deleted_at_ms)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(out)
}

/// Saves canvas layout for version. Layout is mutable: overwriting
/// existing `layouts/<version>.yaml` is allowed (unlike version folders).
pub fn save_layout(
    root: &Path,
    id: &str,
    version: &str,
    layout_yaml: &str,
) -> Result<(), VersioningError> {
    if !is_safe_segment(id) {
        return Err(VersioningError::NotFound(id.to_string()));
    }
    if !is_safe_segment(version) {
        return Err(VersioningError::NotFound(format!("{id}@{version}")));
    }

    let playbook_dir = playbooks_dir(root).join(id);
    if !playbook_dir.is_dir() {
        return Err(VersioningError::NotFound(id.to_string()));
    }

    let _: yaml_serde::Value =
        yaml_serde::from_str(layout_yaml).map_err(|e| VersioningError::Schema(e.to_string()))?;

    let path = playbook_dir.join("layouts").join(format!("{version}.yaml"));
    atomic_write(&path, layout_yaml.as_bytes())?;
    Ok(())
}

/// Compares two versions: structurally (nodes/edges) and line by line (YAML).
pub fn version_diff(
    root: &Path,
    id: &str,
    from: &str,
    to: &str,
) -> Result<VersionDiff, VersioningError> {
    if !is_safe_segment(id) {
        return Err(VersioningError::NotFound(id.to_string()));
    }
    if !is_safe_segment(from) {
        return Err(VersioningError::NotFound(format!("{id}@{from}")));
    }
    if !is_safe_segment(to) {
        return Err(VersioningError::NotFound(format!("{id}@{to}")));
    }

    let base = playbooks_dir(root).join(id);
    if !base.is_dir() {
        return Err(VersioningError::NotFound(id.to_string()));
    }

    let from_yaml = read_version_yaml(&base, id, from)?;
    let to_yaml = read_version_yaml(&base, id, to)?;

    diff_definitions(&from_yaml, &to_yaml)
}

fn read_version_yaml(base: &Path, id: &str, version: &str) -> Result<String, VersioningError> {
    let path = base.join(version).join("playbook.yaml");
    if !path.is_file() {
        return Err(VersioningError::NotFound(format!("{id}@{version}")));
    }
    Ok(fs::read_to_string(path)?)
}

/// Restores a deleted playbook: the one path behind the dashboard's Restore,
/// `apb trash restore` and MCP `playbook_trash_restore`.
///
/// `name` is a trash entry name (`<id>-<millis>`) or a playbook id; an id
/// picks its most recent deletion. The whole folder moves back to
/// `.apb/playbooks/<id>`, so every version, the `current` pointer, layouts
/// and provenance come back as they were (runs never moved). The restored
/// current definition then gets the trust of any other write through apb
/// (see [`save_definition`]): its digest is approved as `LocallyApproved`
/// when it has no scripts. A definition with scripts keeps whatever approval
/// its digest already had, since a restore cannot vouch for code it did not
/// write.
///
/// Errors: `NotFound` when nothing in the trash matches, `Conflict` when a
/// playbook with that id exists again (nothing is moved then).
pub fn restore_from_trash(root: &Path, name: &str) -> Result<RestoredPlaybook, VersioningError> {
    restore_from_trash_by(root, name, SaveChannel::Person)
}

/// [`restore_from_trash`] through `channel`: the restored copy is published
/// like a save (see [`crate::launch::floor::publish`]); an agent channel may
/// not bring back a `current` that declares looser than the floor.
pub fn restore_from_trash_by(
    root: &Path,
    name: &str,
    channel: SaveChannel,
) -> Result<RestoredPlaybook, VersioningError> {
    if !is_safe_segment(name) {
        return Err(VersioningError::NotFound(format!("`{name}` in trash")));
    }
    let entries = list_trash(root)?;
    let entry = entries
        .iter()
        .find(|e| e.name == name)
        // Newest first, so the first match by id is its latest deletion.
        .or_else(|| entries.iter().find(|e| e.id == name))
        .ok_or_else(|| VersioningError::NotFound(format!("`{name}` in trash")))?;

    let src = trash_dir(root).join(&entry.name);
    let dst = playbooks_dir(root).join(&entry.id);
    fs::create_dir_all(playbooks_dir(root))?;
    let conflict = || {
        VersioningError::Conflict(format!(
            "a playbook `{}` exists again; delete or rename it, then restore `{}`",
            entry.id, entry.name
        ))
    };
    if dst.exists() {
        return Err(conflict());
    }
    // A playbook created with the same id between the check and the move
    // makes the rename fail (the target is not empty), which is the same
    // conflict. The rename is a publication: the floor is checked and
    // raised from what comes back (its `current` and every version) first.
    let authority = SaveAuthority {
        key: FloorKey::project_of(root, &entry.id)?,
        channel,
    };
    let declared = entry.current.as_deref().and_then(|v| {
        fs::read_to_string(src.join(v).join("playbook.yaml"))
            .ok()
            .and_then(|y| floor::declared_of(&y))
    });
    let declared = declared.max(floor::scan(&src).filter(|_| channel != SaveChannel::Agent));
    match floor::publish(&authority, &src, declared, || fs::rename(&src, &dst))? {
        Ok(()) => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            return Err(conflict());
        }
        Err(e) => return Err(e.into()),
    }
    if let Some(current) = &entry.current {
        approve_written(
            &PlaybookStore::project(root),
            &entry.id,
            current,
            None,
            "restored",
        );
    }
    Ok(RestoredPlaybook {
        id: entry.id.clone(),
        name: entry.name.clone(),
        current: entry.current.clone(),
        versions: entry.versions.clone(),
    })
}

/// The playbook store of a project root: every surface resolves a version
/// directory through the same helper the save paths use.
pub fn playbooks_dir(root: &Path) -> PathBuf {
    root.join(".apb/playbooks")
}

/// Creates draft playbook version 1.0.0 directly in the parent directory
/// (`<parent>/playbooks/`), without binding to the project root. Point for capturing in
/// chosen scope (spec 8.3): project `.apb` or global config dir.
/// Error `Conflict` if id already exists in this scope (dedup before write).
pub fn create_draft_in(
    parent: &Path,
    id: &str,
    yaml: &str,
    origin: crate::profile_store::PlaybookOrigin,
) -> Result<String, VersioningError> {
    create_draft_in_by(parent, id, yaml, origin, SaveChannel::Person)
}

/// [`create_draft_in`] through `channel` (see [`save_definition_by`]). The
/// floor key follows `origin`: the global store's machine-wide key, or the
/// project that owns `parent` (`<root>/.apb`).
pub fn create_draft_in_by(
    parent: &Path,
    id: &str,
    yaml: &str,
    origin: crate::profile_store::PlaybookOrigin,
    channel: SaveChannel,
) -> Result<String, VersioningError> {
    if !is_safe_segment(id) {
        return Err(VersioningError::NotFound(id.to_string()));
    }
    crate::bundled::refuse_reserved_id(id)?;
    fs::create_dir_all(parent.join("playbooks"))?;
    let playbook_dir = parent.join("playbooks").join(id);
    let mut playbook = Playbook::from_yaml(yaml).map_err(schema_err)?;
    playbook.version = DRAFT_VERSION.to_string();
    playbook.id = id.to_string();

    // Origin is passed explicitly: global draft with `scope: project` should
    // fail V14 immediately, not only at runtime.
    validate_in(parent, origin, &playbook)?;
    let authority = SaveAuthority {
        key: floor_key_in(parent, origin, id)?,
        channel,
    };
    let canonical =
        yaml_serde::to_string(&playbook).map_err(|e| VersioningError::Schema(e.to_string()))?;
    // Atomic collision check first: create the playbook folder
    // non-recursively - if it already exists, it's a duplicate (no TOCTOU
    // between exists() and write), and nothing touches the floor. An empty
    // folder runs nothing. The one exception is a creation of this very
    // draft a crash interrupted (`interrupted_draft`): the retry finishes it.
    let resumed = match fs::create_dir(&playbook_dir) {
        Ok(()) => None,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            match interrupted_draft(&playbook_dir, &canonical) {
                Some(state) => Some(state),
                None => {
                    return Err(VersioningError::Conflict(format!(
                        "playbook `{id}` already exists in this scope"
                    )));
                }
            }
        }
        Err(e) => return Err(e.into()),
    };
    if resumed != Some(DraftLeft::Published) {
        // The draft is built in a staging directory, its yaml and the
        // diagram derived from it together (people-in-the-loop D6), and
        // published by one rename: no crash leaves a version directory
        // without its diagram. The rename is the publication: the floor is
        // checked and raised first, under the floor lock (see
        // `crate::launch::floor::publish`).
        let tmp = playbook_dir.join(temp_dir_name(DRAFT_VERSION));
        let staged = stage_definition(&tmp, &canonical);
        let published = staged.map_err(VersioningError::from).and_then(|()| {
            floor::publish(&authority, &playbook_dir, playbook.agent_launch, || {
                fs::rename(&tmp, playbook_dir.join(DRAFT_VERSION))
            })
            .map_err(VersioningError::from)
        });
        let published = match published {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                Err(VersioningError::Conflict(format!(
                    "playbook `{id}` already exists in this scope"
                )))
            }
            Ok(Err(e)) => Err(e.into()),
            Err(e) => Err(e),
        };
        if let Err(e) = published {
            let _ = remove_dir_all(&tmp);
            if resumed.is_none() {
                // Refused before anything was published: the empty folder
                // this call made leaves again.
                let _ = fs::remove_dir(&playbook_dir);
            }
            return Err(e);
        }
    }
    // `move_current` gives the version its diagram again when it lacks it
    // (a draft an older apb wrote and a crash left). `current` must still
    // be unset, checked under the pointer lock: a writer that published
    // and moved `current` after a crash left this draft keeps its move
    // (`Stale`), the retry never moves `current` back.
    let mut created = current::MoveCurrent::created(DRAFT_VERSION);
    created.expected_from = Some(None);
    current::move_current(&playbook_dir, &created).map_err(|e| e.into_versioning(id))?;
    Ok(DRAFT_VERSION.to_string())
}

/// The version a draft is created at.
const DRAFT_VERSION: &str = "1.0.0";

/// What an interrupted creation of a draft left in its playbook directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DraftLeft {
    /// Nothing published: the directory is empty or holds staging
    /// leftovers only.
    Nothing,
    /// The draft version is published with exactly these bytes, and
    /// `current` was never written.
    Published,
}

/// Whether `playbook_dir` is what a crash during the creation of the
/// draft `canonical` leaves: no `current`, and no entry but hidden ones
/// (staging leftovers `.tmp-*`, the pointer lock), the pointer's intent and
/// history files (`move_current` recovers them first) and the draft
/// version holding exactly `canonical` (never a link). Anything else is
/// another playbook.
fn interrupted_draft(playbook_dir: &Path, canonical: &str) -> Option<DraftLeft> {
    let meta = fs::symlink_metadata(playbook_dir).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let mut left = DraftLeft::Nothing;
    for entry in fs::read_dir(playbook_dir).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_str()?;
        if name.starts_with('.') || name == current::INTENT_FILE || name == current::HISTORY_FILE {
            continue;
        }
        if name != DRAFT_VERSION || !entry.file_type().ok()?.is_dir() {
            return None;
        }
        let stored = fs::read(entry.path().join("playbook.yaml")).ok()?;
        if stored != canonical.as_bytes() {
            return None;
        }
        left = DraftLeft::Published;
    }
    Some(left)
}

/// Writes a version's definition into its staging directory `tmp`: the
/// yaml and the diagram derived from exactly those bytes
/// (people-in-the-loop D6). Every path that creates a version stages
/// through it and publishes by one rename, so a version is never visible
/// without its diagram; the diagram is never read back and sits outside
/// every digest and bundle by construction.
pub(crate) fn stage_definition(tmp: &Path, yaml: &str) -> io::Result<()> {
    fs::create_dir_all(tmp)?;
    atomic_write(&tmp.join("playbook.yaml"), yaml.as_bytes())?;
    crate::diagram::write_beside(tmp, yaml)
}

/// A fresh staging directory name for `version` inside a playbook
/// directory; listings skip it (`registry`).
pub(crate) fn staging_dir(playbook_dir: &Path, version: &str) -> PathBuf {
    playbook_dir.join(temp_dir_name(version))
}

/// Refuses `playbook` when it has validation errors in the store `parent`
/// (a project's `.apb` or the global config dir) of `origin`.
fn validate_in(
    parent: &Path,
    origin: crate::profile_store::PlaybookOrigin,
    playbook: &Playbook,
) -> Result<(), VersioningError> {
    let reg = Registry::open_dir(parent).map_err(|e| VersioningError::NotFound(e.to_string()))?;
    let ctx = ValidationContext::for_registry(&reg, origin);
    let errors: Vec<Issue> = validate(playbook, &ctx)
        .issues
        .into_iter()
        .filter(|i| i.severity == Severity::Error)
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(VersioningError::Validation(errors))
    }
}

/// The launch floor key of playbook `id` in the store `parent` of
/// `origin`: the global store's machine-wide key, or the project that owns
/// `parent` (`<root>/.apb`).
fn floor_key_in(
    parent: &Path,
    origin: crate::profile_store::PlaybookOrigin,
    id: &str,
) -> Result<FloorKey, VersioningError> {
    Ok(match origin {
        crate::profile_store::PlaybookOrigin::Global => FloorKey::global(id),
        crate::profile_store::PlaybookOrigin::Project => {
            let owner = parent.parent().ok_or_else(|| {
                VersioningError::NotFound(format!("the project of `{}`", parent.display()))
            })?;
            FloorKey::project_of(owner, id)?
        }
    })
}

/// A version apb writes from content it ships (see [`crate::bundled`]).
pub(crate) struct ShippedVersion<'a> {
    pub yaml: &'a str,
    /// The version the content names; taken when it is free, else the next
    /// free minor version after the newest one stored.
    pub version: &'a str,
    /// The files of the version's `scripts/`, exactly.
    pub scripts: &'a [TreeFile],
    /// The `created_by` of the version's provenance.
    pub created_by: &'a str,
}

/// Writes `req` as a new immutable version of playbook `id` in the store
/// `parent` of `origin`, through `channel`, and returns the version
/// written. Validated against that store, published under the launch floor
/// like every version, and committed by one atomic rename. It does not move
/// `current`: the caller does that through [`current::move_current`], so
/// the move has its own history line. The reserved id rule does not apply:
/// the caller is the one writer of shipped content, which is why only this
/// crate may call it.
pub(crate) fn write_version_in(
    parent: &Path,
    origin: crate::profile_store::PlaybookOrigin,
    id: &str,
    req: &ShippedVersion<'_>,
    channel: SaveChannel,
) -> Result<String, VersioningError> {
    if !is_safe_segment(id) {
        return Err(VersioningError::NotFound(id.to_string()));
    }
    let playbook_dir = parent.join("playbooks").join(id);
    let is_new = !playbook_dir.is_dir();
    if !is_new && is_frozen_dir(&playbook_dir) {
        return Err(VersioningError::Frozen(id.to_string()));
    }
    let existing = if is_new {
        Vec::new()
    } else {
        list_versions(&playbook_dir)?
    };
    let version = shipped_version_number(&existing, req.version);
    let mut playbook = Playbook::from_yaml(req.yaml).map_err(schema_err)?;
    playbook.version = version.clone();
    playbook.id = id.to_string();
    validate_in(parent, origin, &playbook)?;
    let authority = SaveAuthority {
        key: floor_key_in(parent, origin, id)?,
        channel,
    };
    fs::create_dir_all(&playbook_dir)?;
    let written = commit_version_dir(
        &playbook_dir,
        &version,
        &playbook,
        VersionScripts::Imported(req.scripts),
        VersionBump::Minor,
        &authority,
        None,
    )
    .and_then(|path| {
        let version = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let provenance = VersionProvenance {
            created_by: req.created_by.to_string(),
            shipped_version: Some(req.version.to_string()),
            ..Default::default()
        };
        match write_provenance_in(&playbook_dir, &version, &provenance) {
            Ok(()) => Ok(version),
            Err(e) => {
                let _ = remove_dir_all(&path);
                Err(e)
            }
        }
    });
    if written.is_err() && is_new {
        discard_new_playbook_dir(&playbook_dir);
    }
    written
}

/// The version number [`write_version_in`] gives shipped content numbered
/// `shipped` next to the `existing` versions: its own number while free,
/// else the next minor one.
pub(crate) fn shipped_version_number(existing: &[String], shipped: &str) -> String {
    if parse_version(shipped).is_some() && !existing.iter().any(|e| e.as_str() == shipped) {
        return shipped.to_string();
    }
    let newest = existing.last().map(String::as_str).unwrap_or("1.0.0");
    next_minor_version(newest, existing)
}

/// Writes `provenance` of `version` into `<playbook_dir>/meta/`.
fn write_provenance_in(
    playbook_dir: &Path,
    version: &str,
    provenance: &VersionProvenance,
) -> Result<(), VersioningError> {
    let yaml =
        yaml_serde::to_string(provenance).map_err(|e| VersioningError::Schema(e.to_string()))?;
    atomic_write(&sidecar_path(playbook_dir, version), yaml.as_bytes())?;
    Ok(())
}

/// The provenance sidecar of `version`: `<playbook_dir>/meta/<version>.yaml`.
fn sidecar_path(playbook_dir: &Path, version: &str) -> PathBuf {
    playbook_dir.join("meta").join(format!("{version}.yaml"))
}

/// Writes `record`, the import record of `version` about to be published,
/// as its sidecar and makes it durable (the `meta/` directory synced, and
/// the playbook directory too when this write created `meta/`), so the
/// version is never visible without it.
fn write_record_durably(
    playbook_dir: &Path,
    version: &str,
    record: &VersionProvenance,
) -> io::Result<()> {
    let meta = playbook_dir.join("meta");
    let meta_existed = meta.is_dir();
    let yaml = yaml_serde::to_string(record).map_err(io::Error::other)?;
    atomic_write(&sidecar_path(playbook_dir, version), yaml.as_bytes())?;
    crate::fsutil::sync_dir(&meta)?;
    if !meta_existed {
        crate::fsutil::sync_dir(playbook_dir)?;
    }
    Ok(())
}

fn provenance_path(root: &Path, id: &str, version: &str) -> Result<PathBuf, VersioningError> {
    let playbook_dir = playbook_version_dir(root, id, version)?;
    Ok(playbook_dir.join("meta").join(format!("{version}.yaml")))
}

fn playbook_version_dir(root: &Path, id: &str, version: &str) -> Result<PathBuf, VersioningError> {
    if !is_safe_segment(id) {
        return Err(VersioningError::NotFound(id.to_string()));
    }
    if !is_safe_segment(version) {
        return Err(VersioningError::NotFound(format!("{id}@{version}")));
    }

    let playbook_dir = playbooks_dir(root).join(id);
    if !playbook_dir.is_dir() || !playbook_dir.join(version).is_dir() {
        return Err(VersioningError::NotFound(format!("{id}@{version}")));
    }
    Ok(playbook_dir)
}

fn trash_dir(root: &Path) -> PathBuf {
    root.join(".apb/trash")
}

/// Splits a trash folder name `<id>-<ts_millis>` (at the last `-`) into the
/// id and the deletion time.
fn parse_trash_name(trash_name: &str) -> Option<(String, u128)> {
    let (id, ts) = trash_name.rsplit_once('-')?;
    if id.is_empty() || ts.is_empty() || !ts.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if !is_safe_segment(id) {
        return None;
    }
    Some((id.to_string(), ts.parse().ok()?))
}

fn schema_err(e: SchemaError) -> VersioningError {
    VersioningError::Schema(e.to_string())
}

fn validate_playbook(root: &Path, playbook: &Playbook) -> Result<(), VersioningError> {
    let issues = validation_errors(root, playbook)?;
    if issues.is_empty() {
        Ok(())
    } else {
        Err(VersioningError::Validation(issues))
    }
}

/// The errors (not warnings) that keep `playbook` from being saved in the
/// project at `root`.
pub(crate) fn validation_errors(
    root: &Path,
    playbook: &Playbook,
) -> Result<Vec<Issue>, VersioningError> {
    let reg = Registry::open(root).map_err(|e| VersioningError::NotFound(e.to_string()))?;
    let ctx = ValidationContext::for_registry(&reg, crate::profile_store::PlaybookOrigin::Project);
    Ok(validate(playbook, &ctx)
        .issues
        .into_iter()
        .filter(|issue| issue.severity == Severity::Error)
        .collect())
}

fn bump_minor(version: &str) -> Result<String, VersioningError> {
    let (major, minor, _) = parse_version(version)
        .ok_or_else(|| VersioningError::Conflict(format!("invalid version `{version}`")))?;
    let (next_major, next_minor) = advance_minor_pair(major, minor)
        .map_err(|()| VersioningError::Conflict(format!("version overflow for `{version}`")))?;
    Ok(format!("{next_major}.{next_minor}.0"))
}

fn bump_patch(version: &str) -> Result<String, VersioningError> {
    let (major, minor, patch) = parse_version(version)
        .ok_or_else(|| VersioningError::Conflict(format!("invalid version `{version}`")))?;
    let next_patch = patch
        .checked_add(1)
        .ok_or_else(|| VersioningError::Conflict(format!("version overflow for `{version}`")))?;
    Ok(format!("{major}.{minor}.{next_patch}"))
}

fn read_current(playbook_dir: &Path) -> Result<String, VersioningError> {
    let path = playbook_dir.join("current");
    if !path.is_file() {
        return Err(VersioningError::NotFound(
            playbook_dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
        ));
    }
    let current = fs::read_to_string(path)?.trim().to_string();
    if !is_safe_segment(&current) {
        return Err(VersioningError::NotFound(
            playbook_dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
        ));
    }
    Ok(current)
}

fn temp_dir_name(version: &str) -> String {
    let nanos = crate::clock::now_nanos();
    format!(".tmp-{version}-{nanos}")
}

/// Whether `name` is one of the names the creation of a draft itself writes
/// into its claimed playbook directory: its staging directory
/// (`.tmp-<DRAFT_VERSION>-<nanos>`, the name [`temp_dir_name`] builds), the
/// pointer lock (`.candidate.lock`, taken by the draft's move of `current`),
/// the publication lock (`.publish.lock`, taken by its commit) and the
/// pointer's intent and history files. Exactly these five: any other name,
/// dot or not (`.env`, `.git`), is someone's data, never debris.
pub(crate) fn is_draft_debris(name: &OsStr) -> bool {
    let Some(s) = name.to_str() else {
        return false;
    };
    if s == crate::candidate_pointer::CANDIDATE_LOCK_FILE
        || s == PUBLISH_LOCK_FILE
        || s == current::INTENT_FILE
        || s == current::HISTORY_FILE
    {
        return true;
    }
    match s.strip_prefix(&format!(".tmp-{DRAFT_VERSION}-")) {
        // The staging directory's nanos: all ASCII digits.
        Some(nanos) => !nanos.is_empty() && nanos.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

fn playbook_yaml_for_version(
    playbook: &Playbook,
    version: &str,
) -> Result<String, VersioningError> {
    let mut playbook = playbook.clone();
    playbook.version = version.to_string();
    yaml_serde::to_string(&playbook).map_err(|e| VersioningError::Schema(e.to_string()))
}

#[derive(Clone, Copy)]
enum VersionBump {
    Minor,
    Patch,
    /// The version was pinned by an explicit override (see
    /// `create_version_with_override`): a collision on rename is a hard
    /// conflict, never silently bumped to the next free number.
    Fixed,
}

/// Where the scripts of a version being committed come from.
#[derive(Clone, Copy)]
enum VersionScripts<'a> {
    /// Carry the `scripts/` of this base version along (an ordinary save);
    /// `None` starts with an empty `scripts/`.
    CarryFrom(Option<&'a str>),
    /// Files an import brought (bundle format 2), already checked by the
    /// bundle's shared path rule.
    Imported(&'a [TreeFile]),
}

/// Builds the version in a staging directory (YAML and scripts together) and
/// commits it by one atomic rename, so a version is complete from its first
/// visible moment. A `record` (a version carrying an import record) is
/// written and made durable as the version's sidecar inside the
/// publication, under the floor lock, before the rename: a taken number is
/// refused first (the record would land on another version's sidecar), and
/// a failed rename removes the record again.
fn commit_version_dir(
    playbook_dir: &Path,
    initial_version: &str,
    playbook: &Playbook,
    scripts: VersionScripts<'_>,
    bump: VersionBump,
    authority: &SaveAuthority,
    record: Option<&VersionProvenance>,
) -> Result<PathBuf, VersioningError> {
    let mut version = initial_version.to_string();

    for _ in 0..MAX_RENAME_ATTEMPTS {
        let validated_yaml = playbook_yaml_for_version(playbook, &version)?;
        let tmp = playbook_dir.join(temp_dir_name(&version));
        if tmp.exists() {
            remove_dir_all(&tmp)?;
        }
        // A failed staging step leaves no half-built directory behind.
        if let Err(e) = stage_version(playbook_dir, &tmp, &validated_yaml, scripts) {
            let _ = remove_dir_all(&tmp);
            return Err(e);
        }

        let target = playbook_dir.join(&version);
        // The rename is the publication: the launch floor is checked and
        // raised first, under the floor lock, so a stricter version is never
        // runnable before its floor is durable.
        let published = floor::publish(authority, playbook_dir, playbook.agent_launch, || {
            publish_version(playbook_dir, &tmp, &target, &version, record)
        });
        let renamed = match published {
            Ok(r) => r,
            Err(e) => {
                let _ = remove_dir_all(&tmp);
                return Err(e.into());
            }
        };
        match renamed {
            Ok(()) => return Ok(target),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                remove_dir_all(&tmp)?;
                version = match bump {
                    VersionBump::Minor => bump_minor(&version)?,
                    VersionBump::Patch => bump_patch(&version)?,
                    VersionBump::Fixed => {
                        let id = playbook_dir
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy();
                        return Err(VersioningError::Conflict(format!(
                            "version `{version}` already exists for playbook `{id}`"
                        )));
                    }
                };
                continue;
            }
            Err(e) => {
                let _ = remove_dir_all(&tmp);
                return Err(e.into());
            }
        }
    }

    Err(VersioningError::Conflict(format!(
        "failed to allocate version after {MAX_RENAME_ATTEMPTS} attempts"
    )))
}

/// The lock every version publication holds in its playbook directory,
/// from the check that its number is free to its rename.
pub(crate) const PUBLISH_LOCK_FILE: &str = ".publish.lock";

/// Publishes the staged version `tmp` as `target` (`version`): with a
/// `record`, the import record lands first (see [`commit_version_dir`]).
/// The publications of one playbook take turns under
/// [`PUBLISH_LOCK_FILE`], also where no config dir gives the floor lock:
/// a record is written only for a number no published version holds, and
/// the record a failed rename removes is this publication's own. A record
/// a crash left before its rename names no version; the next publication
/// of that number writes over it.
fn publish_version(
    playbook_dir: &Path,
    tmp: &Path,
    target: &Path,
    version: &str,
    record: Option<&VersionProvenance>,
) -> io::Result<()> {
    let _turn = crate::fsutil::lock_dir(playbook_dir, PUBLISH_LOCK_FILE)?;
    let Some(record) = record else {
        return fs::rename(tmp, target);
    };
    if target.exists() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists));
    }
    write_record_durably(playbook_dir, version, record)?;
    let renamed = fs::rename(tmp, target);
    if renamed.is_err() {
        let _ = fs::remove_file(sidecar_path(playbook_dir, version));
    }
    renamed
}

/// Removes the directory a failed first commit created, but only while it is
/// empty: [`commit_version_dir`] already removed its own staging, so anything
/// still there belongs to a concurrent writer (a version it committed) and
/// must survive.
fn discard_new_playbook_dir(playbook_dir: &Path) {
    match fs::remove_dir(playbook_dir) {
        Ok(()) => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(e) => eprintln!(
            "apb: could not remove the empty playbook directory {}: {e}",
            playbook_dir.display()
        ),
    }
}

/// Writes the YAML and the scripts of a version into its staging directory
/// `tmp`.
fn stage_version(
    playbook_dir: &Path,
    tmp: &Path,
    validated_yaml: &str,
    scripts: VersionScripts<'_>,
) -> Result<(), VersioningError> {
    fs::create_dir_all(tmp.join("scripts"))?;
    stage_definition(tmp, validated_yaml)?;
    match scripts {
        VersionScripts::Imported(files) => write_imported_scripts(&tmp.join("scripts"), files)?,
        VersionScripts::CarryFrom(Some(base)) => {
            let scripts_src = playbook_dir.join(base).join("scripts");
            if scripts_src.is_dir() {
                crate::fsutil::copy_tree(&scripts_src, &tmp.join("scripts"))?;
            }
        }
        VersionScripts::CarryFrom(None) => {}
    }
    Ok(())
}

/// Writes validated bundle scripts into a staging `scripts/` directory.
/// Every path was already checked by the shared bundle script path check
/// (safe, relative segments only), so joining it cannot escape the
/// directory. Each file goes through [`atomic_write`]; the executable bit is
/// restored on unix and ignored elsewhere.
fn write_imported_scripts(scripts_dir: &Path, scripts: &[TreeFile]) -> Result<(), VersioningError> {
    for script in scripts {
        let dst = scripts_dir.join(&script.rel);
        crate::fsutil::atomic_write_under(scripts_dir, &dst, &script.bytes)?;
        set_executable_bit(&dst, script.executable)?;
    }
    Ok(())
}

fn set_executable_bit(path: &Path, executable: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_mode(if executable { 0o755 } else { 0o644 });
        fs::set_permissions(path, perms)
    }
    #[cfg(not(unix))]
    {
        let _ = (path, executable);
        Ok(())
    }
}

fn copy_parent_layout(
    playbook_dir: &Path,
    base_version: &str,
    new_version: &str,
) -> Result<(), VersioningError> {
    let src = playbook_dir
        .join("layouts")
        .join(format!("{base_version}.yaml"));
    if !src.is_file() {
        return Ok(());
    }
    let content = fs::read_to_string(&src)?;
    let dst = playbook_dir
        .join("layouts")
        .join(format!("{new_version}.yaml"));
    atomic_write(&dst, content.as_bytes())?;
    Ok(())
}

fn remove_dir_all(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const VALID: &str = include_str!("../../tests/fixtures/valid.yaml");

    #[test]
    fn commit_version_dir_rewrites_yaml_on_collision_bump() {
        let _cfg = crate::test_config();
        let dir = tempfile::tempdir().unwrap();
        let playbook_dir = dir.path().join("apb");
        fs::create_dir_all(playbook_dir.join("1.0.0/scripts")).unwrap();
        fs::create_dir_all(playbook_dir.join("1.1.0")).unwrap();
        fs::write(playbook_dir.join("1.1.0/occupant"), "taken").unwrap();

        let mut playbook = Playbook::from_yaml(VALID).unwrap();
        playbook.id = "implement-task".into();
        playbook.version = "1.1.0".into();

        let path = commit_version_dir(
            &playbook_dir,
            "1.1.0",
            &playbook,
            VersionScripts::CarryFrom(Some("1.0.0")),
            VersionBump::Minor,
            &SaveAuthority {
                key: FloorKey::global("implement-task"),
                channel: SaveChannel::Person,
            },
            None,
        )
        .unwrap();
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "1.2.0");

        let yaml = fs::read_to_string(path.join("playbook.yaml")).unwrap();
        assert!(yaml.contains("version: 1.2.0"));
        assert!(!yaml.contains("version: 1.1.0"));
    }

    #[test]
    fn failed_first_commit_keeps_a_concurrent_writers_version() {
        let _cfg = crate::test_config();
        let dir = tempfile::tempdir().unwrap();
        let playbook_dir = dir.path().join("apb");
        fs::create_dir_all(playbook_dir.join("1.0.0")).unwrap();
        fs::write(playbook_dir.join("1.0.0/playbook.yaml"), "committed").unwrap();

        discard_new_playbook_dir(&playbook_dir);
        assert_eq!(
            fs::read_to_string(playbook_dir.join("1.0.0/playbook.yaml")).unwrap(),
            "committed"
        );

        fs::remove_dir_all(playbook_dir.join("1.0.0")).unwrap();
        discard_new_playbook_dir(&playbook_dir);
        assert!(!playbook_dir.exists());
    }

    #[test]
    fn frozen_playbook_refuses_new_versions_and_patches() {
        let _cfg = crate::test_config();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        crate::registry::init_project(root).unwrap();

        // A first version exists (this playbook is now an existing one).
        create_version(root, "implement-task", VALID, None, true).unwrap();
        let pb_dir = playbooks_dir(root).join("implement-task");
        assert!(pb_dir.join("1.0.0").is_dir());

        // Freeze it.
        fs::write(pb_dir.join(crate::registry::FROZEN_MARKER), "1").unwrap();

        // A new minor version is refused.
        let e1 = create_version(root, "implement-task", VALID, None, true).unwrap_err();
        assert!(matches!(e1, VersioningError::Frozen(_)), "got {e1:?}");

        // A supervisor patch is refused too.
        let e2 = create_patch_version(root, "implement-task", "1.0.0", VALID, "run1", "workaround")
            .unwrap_err();
        assert!(matches!(e2, VersioningError::Frozen(_)), "got {e2:?}");

        // Moving `current` is refused too.
        let e3 = current::move_current(
            &pb_dir,
            &current::MoveCurrent::new(
                "1.0.0",
                current::MovedBy::Person {
                    surface: current::Surface::Cli,
                },
            ),
        )
        .unwrap_err();
        assert!(matches!(e3, current::MoveError::Frozen), "got {e3:?}");

        // Unfreezing lets a new version through again.
        fs::remove_file(pb_dir.join(crate::registry::FROZEN_MARKER)).unwrap();
        create_version(root, "implement-task", VALID, None, true).unwrap();
    }

    /// The import record of `implement-task`'s next version: one script.
    fn import_record() -> VersionProvenance {
        let file = TreeFile {
            rel: "check.sh".to_string(),
            bytes: b"exit 0\n".to_vec(),
            executable: false,
        };
        VersionProvenance {
            created_by: "import".to_string(),
            imported: Some(ImportProvenance {
                bundle_digest: format!("sha256:{}", "1".repeat(64)),
                file_name: None,
                source_id: "implement-task".to_string(),
                source_version: String::new(),
                source: None,
                imported_at_ms: 1,
                scripts: vec![ScriptEntry::of(&file)],
                digest: String::new(),
                update: None,
            }),
            ..Default::default()
        }
    }

    /// What a crash between an import record and its rename leaves: the
    /// record of 1.1.0 and no version 1.1.0. Nothing reads it as a version,
    /// and the next version written under that number replaces it with its
    /// own sidecar.
    #[test]
    fn a_record_a_crash_left_before_its_version_names_no_version() {
        let _cfg = crate::test_config();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        crate::registry::init_project(root).unwrap();
        create_version(root, "implement-task", VALID, None, true).unwrap();
        let pb = playbooks_dir(root).join("implement-task");
        write_record_durably(&pb, "1.1.0", &import_record()).unwrap();

        assert_eq!(crate::registry::list_versions(&pb).unwrap(), ["1.0.0"]);
        let listed = list_versions_with_provenance(root, "implement-task").unwrap();
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].awaiting_approval);

        let saved = save_definition(
            root,
            "implement-task",
            &VALID.replace("name: Implement Task", "name: Saved"),
            None,
            true,
        )
        .unwrap();
        assert_eq!(saved.version, "1.1.0");
        let sidecar = read_provenance_in(&pb, "1.1.0").unwrap();
        assert_eq!(sidecar.created_by, "user");
        assert!(sidecar.imported.is_none());
    }

    /// A publication with an import record never writes over the sidecar of
    /// a version already published under its number, and a rename that
    /// fails takes its own record back.
    #[test]
    fn a_publication_writes_and_removes_only_its_own_record() {
        let _cfg = crate::test_config();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        crate::registry::init_project(root).unwrap();
        create_version(root, "implement-task", VALID, None, true).unwrap();
        let pb = playbooks_dir(root).join("implement-task");
        let before = fs::read(sidecar_path(&pb, "1.0.0")).unwrap();

        let staged = pb.join(temp_dir_name("1.0.0"));
        fs::create_dir_all(&staged).unwrap();
        let taken = publish_version(
            &pb,
            &staged,
            &pb.join("1.0.0"),
            "1.0.0",
            Some(&import_record()),
        )
        .unwrap_err();
        assert_eq!(taken.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(sidecar_path(&pb, "1.0.0")).unwrap(), before);

        let missing = pb.join(temp_dir_name("1.1.0"));
        let failed = publish_version(
            &pb,
            &missing,
            &pb.join("1.1.0"),
            "1.1.0",
            Some(&import_record()),
        );
        assert!(failed.is_err());
        assert!(!sidecar_path(&pb, "1.1.0").exists());
        assert!(!pb.join("1.1.0").exists());
        assert!(!pb.join(PUBLISH_LOCK_FILE).exists());
    }

    /// The doctor's draft-debris test and the staging name never drift: the
    /// name `temp_dir_name(DRAFT_VERSION)` writes is debris, and no other
    /// name is, dot or not (`.env`, `.git`), a version or `current`.
    #[test]
    fn a_staging_name_is_draft_debris() {
        use std::ffi::OsStr;
        assert!(is_draft_debris(OsStr::new(&temp_dir_name(DRAFT_VERSION))));
        assert!(is_draft_debris(OsStr::new(".tmp-1.0.0-123")));
        assert!(is_draft_debris(OsStr::new(
            crate::candidate_pointer::CANDIDATE_LOCK_FILE
        )));
        assert!(is_draft_debris(OsStr::new(PUBLISH_LOCK_FILE)));
        assert!(is_draft_debris(OsStr::new(current::INTENT_FILE)));
        assert!(is_draft_debris(OsStr::new(current::HISTORY_FILE)));
        assert!(!is_draft_debris(OsStr::new(".tmp-2.0.0-1")));
        assert!(!is_draft_debris(OsStr::new(".tmp-1.0.0-x")));
        assert!(!is_draft_debris(OsStr::new(".env")));
        assert!(!is_draft_debris(OsStr::new(".git")));
        assert!(!is_draft_debris(OsStr::new("1.0.0")));
        assert!(!is_draft_debris(OsStr::new("current")));
    }

    /// Shipped content goes through [`write_version_in`], into
    /// [`commit_version_dir`] like every other version write, so it leaves
    /// the derived diagram beside its `playbook.yaml` too
    /// (people-in-the-loop D6).
    #[test]
    fn shipped_content_leaves_a_diagram() {
        let _cfg = crate::test_config();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("cfg");
        fs::create_dir_all(parent.join("playbooks")).unwrap();

        let version = write_version_in(
            &parent,
            crate::profile_store::PlaybookOrigin::Global,
            "shipped-demo",
            &ShippedVersion {
                yaml: VALID,
                version: "1.0.0",
                scripts: &[],
                created_by: "setup",
            },
            SaveChannel::Person,
        )
        .unwrap();

        let vdir = parent.join("playbooks").join("shipped-demo").join(&version);
        assert!(vdir.join("playbook.yaml").is_file());
        assert_eq!(
            crate::diagram::state_of(&vdir),
            crate::diagram::DiagramState::Current,
            "a shipped version must carry a current diagram"
        );
    }
}
