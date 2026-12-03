use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::event::{AccessKind, AccessMode, EventKind};
use notify::{Config, Event, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::broadcast;

/// The three `.apb` subdirectories whose changes the dashboard reacts to.
const WATCHED_SUBDIRS: [&str; 3] = ["playbooks", "profiles", "runs"];

/// How often the global watcher re-scans the project registry to pick up
/// projects (and their `.apb/runs`) that appeared after startup.
const RESCAN_INTERVAL: Duration = Duration::from_secs(5);

const RUNS_CHANGED: &str = r#"{"type":"runs_changed"}"#;
const PLAYBOOKS_CHANGED: &str = r#"{"type":"playbooks_changed"}"#;

/// The backend settings of both watchers: notify's default event kinds
/// without opens. The dashboard's own reads open files in the watched
/// stores, and a recursive watch opens every directory it registers; with
/// the opens filtered by the backend (in the kernel's mask on inotify) none
/// of them is queued, so they can neither reach [`is_change`] nor overflow
/// the queue into a rescan. A close after a write still arrives.
fn watcher_config() -> Config {
    Config::default().with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE)
}

/// Classifies a filesystem event into the change message the frontend listens
/// for. Changes under `.apb/runs` are run updates; everything else is a
/// definition change. We match the adjacent (`.apb`, `runs`) component pair
/// rather than any `runs` component, so a playbook/profile named `runs` or an
/// ancestor directory of that name does not falsely register as a run change.
fn change_message(event: &Event) -> &'static str {
    let is_run = event.paths.iter().any(|p| {
        let comps: Vec<_> = p
            .components()
            .map(|c| c.as_os_str().to_os_string())
            .collect();
        comps.windows(2).any(|w| w[0] == ".apb" && w[1] == "runs")
    });
    if is_run {
        RUNS_CHANGED
    } else {
        PLAYBOOKS_CHANGED
    }
}

/// Whether an event may have changed what the dashboard shows. The event
/// mask of [`watcher_config`] keeps opens and read-closes away, but an
/// access the backend cannot classify (`Access(Read)`, `Access(Any)`, a
/// close of an unknown mode) still passes it, and the dashboard's own GETs
/// cause such events: broadcasting them made every open list or playbook
/// view reload, read again and reload again, twice a second, forever. A
/// write that closes (`Access(Close(Write))`) still counts.
///
/// A playbook's pointer lock is no change either: reading the history of
/// `current` takes it, so its file comes and goes on every such read, and
/// counting it made an open playbook page reload itself forever.
fn is_change(event: &Event) -> bool {
    let only_the_pointer_lock = !event.paths.is_empty()
        && event.paths.iter().all(|p| {
            p.file_name()
                .is_some_and(|n| n == apb_core::candidate_pointer::CANDIDATE_LOCK_FILE)
        });
    if only_the_pointer_lock {
        return false;
    }
    match event.kind {
        EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        EventKind::Access(_) => false,
        _ => true,
    }
}

/// The messages a project watcher sends for an event. A rescan says the
/// backend lost events without saying which (an inotify queue overflow,
/// FSEvents dropping events, often reported at an ancestor of every watch
/// or with no path at all), so it sends every message, and every open view
/// reloads.
fn project_messages(event: &Event) -> Vec<&'static str> {
    if event.need_rescan() {
        vec![RUNS_CHANGED, PLAYBOOKS_CHANGED]
    } else if is_change(event) {
        vec![change_message(event)]
    } else {
        Vec::new()
    }
}

/// The messages the global watcher sends for an event: every message for a
/// rescan, as in [`project_messages`], else the one [`global_message`]
/// picks.
fn global_messages(event: &Event, cfg: Option<&Path>) -> Vec<&'static str> {
    if event.need_rescan() {
        vec![RUNS_CHANGED, PLAYBOOKS_CHANGED, CONFIG_CHANGED]
    } else if is_change(event) {
        global_message(event, cfg).into_iter().collect()
    } else {
        Vec::new()
    }
}

/// Project-scoped watcher over a single `<root>/.apb` (test harness / pinned
/// root). Kept for the single-project test server.
pub fn spawn_watcher(
    root: PathBuf,
    tx: broadcast::Sender<String>,
) -> notify::Result<RecommendedWatcher> {
    let handler = move |res: notify::Result<Event>| {
        if let Ok(event) = res {
            for msg in project_messages(&event) {
                // Ignore the send error: no subscribers means nothing to send.
                let _ = tx.send(msg.to_string());
            }
        }
    };
    let mut watcher = RecommendedWatcher::new(handler, watcher_config())?;
    for sub in WATCHED_SUBDIRS {
        let p = root.join(".apb").join(sub);
        if p.is_dir() {
            watcher.watch(&p, RecursiveMode::Recursive)?;
        }
    }
    Ok(watcher)
}

/// The global config store entries the machine-wide dashboard shows:
/// global profiles, installed connectors and connector accounts (watched
/// recursively), plus the files directly in `config_dir` whose change is
/// visible in the UI (trust decisions, the agent config, the decision-model
/// config).
const GLOBAL_SUBDIRS: [&str; 3] = ["profiles", "connectors", "connector-config"];
const GLOBAL_FILES: [&str; 3] = [
    "trust.json",
    "config.yaml",
    apb_core::decisions::DECISIONS_FILE,
];

const CONFIG_CHANGED: &str = r#"{"type":"config_changed"}"#;

/// The message for an event under the global config dir `cfg`, or `None`
/// when it touches nothing the dashboard shows (the server's own lock,
/// `projects.json`, detection caches, temp files of an atomic write).
fn config_message(event: &Event, cfg: &Path) -> Option<&'static str> {
    let relevant = event.paths.iter().any(|p| {
        let Ok(rel) = p.strip_prefix(cfg) else {
            return false;
        };
        let mut comps = rel.components();
        let Some(first) = comps.next() else {
            return false;
        };
        let first = first.as_os_str();
        let nested = comps.next().is_some();
        if nested {
            GLOBAL_SUBDIRS.iter().any(|d| first == *d)
        } else {
            GLOBAL_SUBDIRS
                .iter()
                .chain(GLOBAL_FILES.iter())
                .any(|f| first == *f)
        }
    });
    relevant.then_some(CONFIG_CHANGED)
}

/// The message for an event seen by the global watcher: a config message
/// for a path under the global config dir `cfg` (unless it lies in a
/// project kept there), a project change message otherwise. notify reports
/// each event under the spelling its watch was registered with (notify 8's
/// FSEvents backend reported the resolved path instead, `/private/var/...`
/// for a watch on `/var/...`), and the watches come from the config dir and
/// from the project registry, which may spell one directory differently
/// (through a symlink, or `/var` and `/private/var` on macOS), so both
/// spellings of `cfg` count as the config dir.
fn global_message(event: &Event, cfg: Option<&Path>) -> Option<&'static str> {
    let Some(cfg) = cfg else {
        return Some(change_message(event));
    };
    let canonical = std::fs::canonicalize(cfg).ok();
    let roots = std::iter::once(cfg).chain(canonical.as_deref());
    for root in roots {
        let under = |p: &&PathBuf| p.starts_with(root);
        if event.paths.iter().filter(under).any(|p| in_project(p)) {
            // A project kept inside the config dir (the keyless demo).
            return Some(change_message(event));
        }
        if event.paths.iter().any(|p| p.starts_with(root)) {
            return config_message(event, root);
        }
    }
    Some(change_message(event))
}

/// Whether `p` lies in a project's watched store: a `.apb` component
/// followed by one of [`WATCHED_SUBDIRS`].
fn in_project(p: &Path) -> bool {
    let comps: Vec<_> = p.components().map(|c| c.as_os_str()).collect();
    comps
        .windows(2)
        .any(|w| w[0] == ".apb" && WATCHED_SUBDIRS.iter().any(|d| w[1] == *d))
}

/// The running global watcher. Dropping it stops the rescan thread (within
/// one rescan interval) and releases every watch.
pub struct GlobalWatcher {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for GlobalWatcher {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Global watcher for the machine-wide dashboard: watches every reachable
/// project's `.apb/{playbooks,profiles,runs}` and the global config store
/// (`profiles/`, `connectors/`, `connector-config/`, `trust.json`,
/// `config.yaml`) and broadcasts a change ping on the shared channel, so run
/// progress and definition, profile, connector and trust edits made from any
/// surface stream to the UI in real time. A background thread owns the
/// watcher and re-scans the registry every few seconds, so projects (and
/// runs) that appear after startup start streaming without a server restart.
/// Real-time updates are best-effort: a watch that cannot be established is
/// skipped, never fatal.
pub fn spawn_global_watcher(tx: broadcast::Sender<String>) -> notify::Result<GlobalWatcher> {
    let cfg = apb_core::config::config_dir();
    let cfg_for_events = cfg.clone();
    let handler = move |res: notify::Result<Event>| {
        if let Ok(event) = res {
            for msg in global_messages(&event, cfg_for_events.as_deref()) {
                let _ = tx.send(msg.to_string());
            }
        }
    };
    let mut watcher = RecommendedWatcher::new(handler, watcher_config())?;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_thread = stop.clone();
    std::thread::spawn(move || {
        let mut watched: HashSet<(PathBuf, bool)> = HashSet::new();
        while !stop_thread.load(std::sync::atomic::Ordering::Relaxed) {
            // The current desired set of existing watch targets, each with
            // whether it is watched recursively.
            let mut desired: HashSet<(PathBuf, bool)> = HashSet::new();
            for entry in apb_core::projects::list_reachable() {
                let apb = PathBuf::from(&entry.path).join(".apb");
                for sub in WATCHED_SUBDIRS {
                    let p = apb.join(sub);
                    if p.is_dir() {
                        desired.insert((p, true));
                    }
                }
            }
            if let Some(c) = &cfg {
                if c.is_dir() {
                    // Non-recursive: the files directly in config_dir, and a
                    // watched subdir appearing for the first time.
                    desired.insert((c.clone(), false));
                }
                for sub in GLOBAL_SUBDIRS {
                    let p = c.join(sub);
                    if p.is_dir() {
                        desired.insert((p, true));
                    }
                }
            }
            // Drop watches for projects/dirs that disappeared, so removed or
            // unreachable projects do not leak file descriptors over time.
            for t in watched.difference(&desired).cloned().collect::<Vec<_>>() {
                let _ = watcher.unwatch(&t.0);
                watched.remove(&t);
            }
            // Register newly-appeared targets.
            for t in &desired {
                let mode = if t.1 {
                    RecursiveMode::Recursive
                } else {
                    RecursiveMode::NonRecursive
                };
                if !watched.contains(t) && watcher.watch(&t.0, mode).is_ok() {
                    watched.insert(t.clone());
                }
            }
            std::thread::sleep(RESCAN_INTERVAL);
        }
    });
    Ok(GlobalWatcher { stop })
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, DataChange, EventKind, Flag, ModifyKind};

    fn event(path: PathBuf) -> Event {
        Event::new(EventKind::Create(CreateKind::File)).add_path(path)
    }

    /// The backend drops opens and read-closes before they are queued; a
    /// close after a write, every core change and a rescan (`Other`) still
    /// arrive.
    #[test]
    fn the_backend_mask_drops_opens_and_read_closes_only() {
        let mask = watcher_config().event_kinds();
        for kind in [
            EventKind::Access(AccessKind::Open(AccessMode::Any)),
            EventKind::Access(AccessKind::Close(AccessMode::Read)),
        ] {
            assert!(!mask.matches(&kind), "{kind:?}");
        }
        for kind in [
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            EventKind::Remove(notify::event::RemoveKind::File),
            EventKind::Other,
        ] {
            assert!(mask.matches(&kind), "{kind:?}");
        }
    }

    /// A rescan names no change, or only a path that holds none (FSEvents
    /// reports it at an ancestor of every watch, inotify with no path): it
    /// sends every message, where classifying its path sent one or none.
    #[test]
    fn a_rescan_sends_every_message() {
        let cfg = tempfile::tempdir().unwrap();
        let cfg = cfg.path();
        let at = |p: &Path| {
            Event::new(EventKind::Other)
                .set_flag(Flag::Rescan)
                .add_path(p.into())
        };
        let bare = Event::new(EventKind::Other).set_flag(Flag::Rescan);

        assert_eq!(global_message(&at(cfg), Some(cfg)), None);
        for rescan in [at(cfg), at(Path::new("/")), bare.clone()] {
            assert_eq!(
                global_messages(&rescan, Some(cfg)),
                [RUNS_CHANGED, PLAYBOOKS_CHANGED, CONFIG_CHANGED]
            );
        }
        assert_eq!(project_messages(&bare), [RUNS_CHANGED, PLAYBOOKS_CHANGED]);
        assert_eq!(
            project_messages(&event(PathBuf::from("/p/.apb/runs/r/events.jsonl"))),
            [RUNS_CHANGED]
        );
    }

    /// A config dir reached through a symlink: an event path in the resolved
    /// spelling must still read as a config change. macOS reaches every temp
    /// dir that way (`/var` -> `/private/var`).
    #[cfg(unix)]
    #[test]
    fn a_resolved_event_path_under_a_symlinked_config_dir_is_a_config_change() {
        let real = tempfile::tempdir().unwrap();
        let links = tempfile::tempdir().unwrap();
        let cfg = links.path().join("apb");
        std::os::unix::fs::symlink(real.path(), &cfg).unwrap();
        let resolved = std::fs::canonicalize(real.path()).unwrap();

        let profile = event(resolved.join("profiles/p/profile.yaml"));
        assert_eq!(global_message(&profile, Some(&cfg)), Some(CONFIG_CHANGED));
        let registry = event(resolved.join("projects.json"));
        assert_eq!(global_message(&registry, Some(&cfg)), None);
        let as_watched = event(cfg.join("trust.json"));
        assert_eq!(
            global_message(&as_watched, Some(&cfg)),
            Some(CONFIG_CHANGED)
        );
    }

    /// A project inside the config dir (the keyless demo lives in
    /// `<config dir>/demo`) is a project like any other: its run and
    /// playbook changes stream to the dashboard.
    #[test]
    fn a_project_inside_the_config_dir_streams_its_changes() {
        let cfg = tempfile::tempdir().unwrap();
        let cfg = cfg.path();
        let run = event(cfg.join("demo/.apb/runs/r1/events.jsonl"));
        assert_eq!(global_message(&run, Some(cfg)), Some(RUNS_CHANGED));
        let playbook = event(cfg.join("demo/.apb/playbooks/demo-report/current"));
        assert_eq!(
            global_message(&playbook, Some(cfg)),
            Some(PLAYBOOKS_CHANGED)
        );
        // The store's own files stay as they were.
        assert_eq!(
            global_message(&event(cfg.join("demo/x.tmp")), Some(cfg)),
            None
        );
    }

    /// Reading a playbook's `current` history takes its pointer lock, whose
    /// file comes and goes on every read. Counting that as a change made an
    /// open playbook page reload, read the history again and reload again,
    /// forever.
    #[test]
    fn the_pointer_lock_coming_and_going_is_no_change() {
        let lock =
            Path::new("/p/.apb/playbooks/x").join(apb_core::candidate_pointer::CANDIDATE_LOCK_FILE);
        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Remove(notify::event::RemoveKind::File),
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
        ] {
            assert!(
                !is_change(&Event::new(kind).add_path(lock.clone())),
                "{kind:?}"
            );
        }
        let current = event(PathBuf::from("/p/.apb/playbooks/x/current"));
        assert!(is_change(&current));
        let both = current.add_path(lock);
        assert!(is_change(&both));
    }
}
