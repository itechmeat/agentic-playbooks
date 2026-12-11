//! Descriptor-relative file access beneath one anchor directory, for reads
//! and writes alike: the anchor is opened once, and every path is walked
//! component by component from the previous directory descriptor with
//! `O_NOFOLLOW | O_DIRECTORY`, so a component swapped for a link at any time
//! is refused. Result snapshots read their sources and write their store
//! through it.
//!
//! Reads look at the last component without following it and refuse
//! anything but a regular file with one link before opening it, then open
//! it with `O_NOFOLLOW | O_NONBLOCK`, check that the opened file is the one
//! looked at, and read at most a cap. Writes create directories 0700 with
//! `mkdirat`, create the temp file 0600 with `O_CREAT | O_EXCL | O_NOFOLLOW`
//! in the target directory's descriptor, fsync it, `renameat` it within that
//! descriptor and fsync the directory; every write first passes
//! `process_mode::guard_write`. Every descriptor is opened close-on-exec, so
//! a lock held here is never inherited by a program the process starts.
//!
//! Paths given to this module are relative, `/`-separated, with no empty,
//! `.` or `..` segment.
//!
//! Off unix there is no `openat`: each component is checked with
//! `symlink_metadata` before use, which refuses a link present at the time
//! of the check but not one swapped in between the check and the use.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// An open anchor directory.
#[derive(Debug)]
pub struct Beneath {
    anchor: PathBuf,
    #[cfg(unix)]
    dir: std::os::fd::OwnedFd,
}

/// The file opened for reading and appending, with the directory it was
/// opened from: the directory the append syncs, the one that holds the
/// file, never a path reopened after the walk.
#[cfg(unix)]
#[derive(Debug)]
pub struct OpenedAppend {
    /// The file, opened for reading and appending.
    pub file: std::fs::File,
    /// The parent directory, as the walk reached it.
    dir: std::os::fd::OwnedFd,
}

#[cfg(unix)]
impl OpenedAppend {
    /// Syncs the directory the file was opened from: the one that holds
    /// it, as the walk reached it. A directory swapped in at that path
    /// meanwhile is never synced in place of it.
    pub fn sync_dir(&self) -> io::Result<()> {
        use std::os::fd::AsFd;
        sys::fsync(self.dir.as_fd())
    }
}

/// The file opened for reading and appending, with the directory it was
/// opened from: the portable twin of the descriptor-relative
/// [`OpenedAppend`], which has no directory descriptor to sync.
#[cfg(not(unix))]
#[derive(Debug)]
pub struct OpenedAppend {
    /// The file, opened for reading and appending.
    pub file: std::fs::File,
}

#[cfg(not(unix))]
impl OpenedAppend {
    /// Syncs the directory the file was opened from. The platform has no
    /// directory sync (`fsutil::sync_dir` is a no-op off unix), so this
    /// answers `Ok`.
    pub fn sync_dir(&self) -> io::Result<()> {
        Ok(())
    }
}

/// A bounded read of one regular file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CappedRead {
    /// The whole file, at most the cap, with `sha256:<hex>` of its bytes.
    Read { bytes: Vec<u8>, digest: String },
    /// The file was not read.
    Refused(ReadRefusal),
}

/// A regular file's length and its last modification, taken without
/// following a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub modified: SystemTime,
}

/// Why a file was not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadRefusal {
    /// No entry at the path.
    Missing,
    /// A link at the entry itself.
    Link,
    /// A link at a component of the path, named: the component is not a
    /// directory, so nothing below it was reached.
    LinkAt { component: String },
    /// A FIFO, device, socket or directory.
    NotRegular,
    /// A regular file with more than one hard link.
    HardLink,
    /// Larger than the cap; nothing past the size check was read.
    TooLarge { size: u64 },
}

/// What one directory entry is, as listed without following it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Link,
    Other,
}

/// One listed directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedEntry {
    pub name: OsString,
    pub kind: EntryKind,
}

/// The number of directory entries a capture may still examine, shared by
/// every listing of one settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListBudget {
    pub remaining: usize,
}

/// One directory level, and whether the budget ran out before its end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    pub entries: Vec<ListedEntry>,
    pub exhausted: bool,
}

/// Whether a lock file beneath the anchor is held by someone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    /// No lock file.
    Absent,
    /// The file is there and nobody holds it.
    Free,
    /// Another open handle holds it.
    Held,
}

/// The time between two attempts at a held lock.
const LOCK_STEP: std::time::Duration = std::time::Duration::from_millis(25);

/// The segments of a relative path; `""` is the anchor itself.
fn segments(rel: &str) -> io::Result<Vec<&str>> {
    if rel.is_empty() {
        return Ok(Vec::new());
    }
    rel.split('/')
        .map(|s| {
            if s.is_empty() || s == "." || s == ".." || s.contains('\0') {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("`{rel}` is not a plain relative path"),
                ))
            } else {
                Ok(s)
            }
        })
        .collect()
}

/// The parent segments and the last one of a path naming an entry.
fn split_leaf(rel: &str) -> io::Result<(Vec<&str>, &str)> {
    let mut segs = segments(rel)?;
    let leaf = segs.pop().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "the anchor itself is no entry")
    })?;
    Ok((segs, leaf))
}

fn link_error(rel: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("`{rel}` goes through a link"),
    )
}

/// A temp name unique per write in this process and across processes.
fn temp_name() -> String {
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!(".tmp-{}-{n}-{}", std::process::id(), &random[..12])
}

#[cfg(unix)]
mod sys {
    //! The descriptor calls, each wrapped once.

    use std::ffi::{CStr, CString, OsStr, OsString};
    use std::io;
    use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;

    use super::EntryKind;

    pub(super) fn cstr(name: &str) -> io::Result<CString> {
        CString::new(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
    }

    pub(super) fn openat(
        dir: BorrowedFd<'_>,
        name: &CStr,
        flags: libc::c_int,
        mode: libc::c_uint,
    ) -> io::Result<OwnedFd> {
        // SAFETY: `dir` is an open descriptor for the whole call and `name`
        // a NUL-terminated string; the result is owned by nothing else.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC,
                mode,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a fresh descriptor nothing else owns.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// The directory `name` inside `dir`, never through a link.
    pub(super) fn open_dir(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
        openat(
            dir,
            name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            0,
        )
    }

    /// `fstatat` without following a link at `name`.
    pub(super) fn lstat_at(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<libc::stat> {
        // SAFETY: an all-zero `stat` is a valid value to be overwritten.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: valid descriptor, NUL-terminated name, writable `st`.
        let rc = unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }

    pub(super) fn fstat(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
        // SAFETY: as in `lstat_at`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: valid descriptor, writable `st`.
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }

    pub(super) fn kind_of(st: &libc::stat) -> EntryKind {
        match st.st_mode as libc::mode_t & libc::S_IFMT {
            libc::S_IFREG => EntryKind::File,
            libc::S_IFDIR => EntryKind::Dir,
            libc::S_IFLNK => EntryKind::Link,
            _ => EntryKind::Other,
        }
    }

    // `st_nlink` is `u16` on macOS.
    #[allow(clippy::unnecessary_cast)]
    pub(super) fn nlink(st: &libc::stat) -> u64 {
        st.st_nlink as u64
    }

    pub(super) fn same_file(a: &libc::stat, b: &libc::stat) -> bool {
        a.st_dev == b.st_dev && a.st_ino == b.st_ino
    }

    pub(super) fn mkdirat(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<()> {
        // SAFETY: valid descriptor and NUL-terminated name.
        if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn renameat(
        from_dir: BorrowedFd<'_>,
        from: &CStr,
        to_dir: BorrowedFd<'_>,
        to: &CStr,
    ) -> io::Result<()> {
        // SAFETY: valid descriptors and NUL-terminated names.
        let rc = unsafe {
            libc::renameat(
                from_dir.as_raw_fd(),
                from.as_ptr(),
                to_dir.as_raw_fd(),
                to.as_ptr(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn unlinkat(dir: BorrowedFd<'_>, name: &CStr, is_dir: bool) -> io::Result<()> {
        let flags = if is_dir { libc::AT_REMOVEDIR } else { 0 };
        // SAFETY: valid descriptor and NUL-terminated name.
        if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn fsync(fd: BorrowedFd<'_>) -> io::Result<()> {
        // SAFETY: valid descriptor.
        if unsafe { libc::fsync(fd.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Listed names with the kind their entry reported, if it did.
    pub(super) type Names = Vec<(OsString, Option<EntryKind>)>;

    /// Every name of the directory `dir` (without `.` and `..`) with the
    /// kind its entry reports, read through a duplicate of the descriptor,
    /// stopping once `take` says no.
    pub(super) fn read_dir(
        dir: BorrowedFd<'_>,
        mut take: impl FnMut() -> bool,
    ) -> io::Result<(Names, bool)> {
        // SAFETY: valid descriptor; the duplicate is owned by the stream
        // below and closed by `closedir`.
        let dup: RawFd = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `dup` is a directory descriptor nothing else owns.
        let stream = unsafe { libc::fdopendir(dup) };
        if stream.is_null() {
            let e = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed, so `dup` is still ours to close.
            unsafe { libc::close(dup) };
            return Err(e);
        }
        // `rewinddir`: a duplicate shares its offset with the original.
        // SAFETY: `stream` is a live directory stream.
        unsafe { libc::rewinddir(stream) };
        let mut out = Vec::new();
        let mut stopped = false;
        loop {
            // SAFETY: `stream` is live; the entry is read before the next
            // call.
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                break;
            }
            // SAFETY: `readdir` returned a valid entry with a NUL-terminated
            // name.
            let (name, d_type) = unsafe {
                (
                    CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes().to_vec(),
                    (*entry).d_type,
                )
            };
            if name == b"." || name == b".." {
                continue;
            }
            if !take() {
                stopped = true;
                break;
            }
            let kind = match d_type {
                libc::DT_REG => Some(EntryKind::File),
                libc::DT_DIR => Some(EntryKind::Dir),
                libc::DT_LNK => Some(EntryKind::Link),
                libc::DT_UNKNOWN => None,
                _ => Some(EntryKind::Other),
            };
            out.push((OsStr::from_bytes(&name).to_os_string(), kind));
        }
        // SAFETY: `stream` is live and closed exactly once.
        unsafe { libc::closedir(stream) };
        Ok((out, stopped))
    }
}

#[cfg(unix)]
impl Beneath {
    /// Opens `anchor` once; it must be a directory and not a link.
    pub fn open(anchor: &Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(anchor)?;
        Ok(Beneath {
            anchor: anchor.to_path_buf(),
            dir: file.into(),
        })
    }

    /// The directory at `segs`, walked from the anchor.
    fn walk(&self, segs: &[&str]) -> Result<std::os::fd::OwnedFd, Walk> {
        use std::os::fd::AsFd;
        let mut cur = self.dir.try_clone().map_err(Walk::Io)?;
        let mut component = String::new();
        for seg in segs {
            let name = sys::cstr(seg).map_err(Walk::Io)?;
            component.push_str(seg);
            component.push('/');
            cur = match sys::open_dir(cur.as_fd(), &name) {
                Ok(fd) => fd,
                Err(e) => return Err(Walk::classify(cur.as_fd(), &name, e, &component)),
            };
        }
        Ok(cur)
    }

    /// [`Beneath::walk`] as an I/O error for a write or a listing.
    fn walk_io(&self, segs: &[&str], rel: &str) -> io::Result<std::os::fd::OwnedFd> {
        self.walk(segs).map_err(|w| w.into_io(rel))
    }

    /// Reads the regular file at `rel`, at most `cap` bytes.
    pub fn read_regular_capped(&self, rel: &str, cap: u64) -> io::Result<CappedRead> {
        self.read_regular(rel, cap, false)
    }

    /// Reads the first `cap` bytes of the regular file at `rel` (all of
    /// it when shorter): a larger file is read up to the cap, never
    /// refused for its size. Every other refusal of
    /// [`Beneath::read_regular_capped`] holds.
    pub fn read_regular_head(&self, rel: &str, cap: u64) -> io::Result<CappedRead> {
        self.read_regular(rel, cap, true)
    }

    /// The read of [`Beneath::read_regular_capped`], or of its head only.
    fn read_regular(&self, rel: &str, cap: u64, head: bool) -> io::Result<CappedRead> {
        use std::io::Read as _;
        use std::os::fd::AsFd;
        let size_cap = if head { u64::MAX } else { cap };
        let (parents, leaf) = split_leaf(rel)?;
        let dir = match self.walk(&parents) {
            Ok(fd) => fd,
            Err(Walk::Missing | Walk::NotDir) => {
                return Ok(CappedRead::Refused(ReadRefusal::Missing));
            }
            Err(Walk::Link(component)) => {
                let component = component.trim_end_matches('/').to_string();
                return Ok(CappedRead::Refused(ReadRefusal::LinkAt { component }));
            }
            Err(Walk::Io(e)) => return Err(e),
        };
        let name = sys::cstr(leaf)?;
        // Looked at before it is opened: a FIFO or a device is never opened.
        let seen = match sys::lstat_at(dir.as_fd(), &name) {
            Ok(st) => st,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(CappedRead::Refused(ReadRefusal::Missing));
            }
            Err(e) => return Err(e),
        };
        if let Some(refusal) = refusal_of(&seen, size_cap) {
            return Ok(CappedRead::Refused(refusal));
        }
        #[cfg(test)]
        tests::between_look_and_open();
        let fd = match sys::openat(
            dir.as_fd(),
            &name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY,
            0,
        ) {
            Ok(fd) => fd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(CappedRead::Refused(ReadRefusal::Missing));
            }
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                return Ok(CappedRead::Refused(ReadRefusal::Link));
            }
            Err(e) => return Err(e),
        };
        // The entry may have been swapped between the look and the open.
        let opened = sys::fstat(fd.as_fd())?;
        if let Some(refusal) = refusal_of(&opened, size_cap) {
            return Ok(CappedRead::Refused(refusal));
        }
        if !sys::same_file(&seen, &opened) {
            return Ok(CappedRead::Refused(ReadRefusal::Missing));
        }
        let mut bytes = Vec::new();
        std::fs::File::from(fd)
            .take(cap.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if head {
            bytes.truncate(usize::try_from(cap).unwrap_or(usize::MAX));
        }
        Ok(finish_read(bytes, cap))
    }

    /// Lists the directory at `rel` (`""` for the anchor), one level,
    /// counting every entry examined against `budget`.
    pub fn list_dir(&self, rel: &str, budget: &mut ListBudget) -> io::Result<Listing> {
        use std::os::fd::AsFd;
        let segs = segments(rel)?;
        let dir = self.walk_io(&segs, rel)?;
        let (raw, exhausted) = sys::read_dir(dir.as_fd(), || {
            if budget.remaining == 0 {
                return false;
            }
            budget.remaining -= 1;
            true
        })?;
        let mut entries = Vec::with_capacity(raw.len());
        for (name, kind) in raw {
            let kind = match kind {
                Some(k) => k,
                None => {
                    use std::os::unix::ffi::OsStrExt;
                    let c = std::ffi::CString::new(name.as_bytes())
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    match sys::lstat_at(dir.as_fd(), &c) {
                        Ok(st) => sys::kind_of(&st),
                        // Gone since the listing: nothing to report.
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e),
                    }
                }
            };
            entries.push(ListedEntry { name, kind });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Listing { entries, exhausted })
    }

    /// What the entry at `rel` is, without following it; `None` when there
    /// is none (or a component on the way is not a directory).
    pub fn kind(&self, rel: &str) -> io::Result<Option<EntryKind>> {
        use std::os::fd::AsFd;
        let (parents, leaf) = split_leaf(rel)?;
        let dir = match self.walk(&parents) {
            Ok(fd) => fd,
            Err(Walk::Missing | Walk::NotDir) => return Ok(None),
            Err(Walk::Link(component)) => {
                return Err(link_error(component.trim_end_matches('/')));
            }
            Err(Walk::Io(e)) => return Err(e),
        };
        match sys::lstat_at(dir.as_fd(), &sys::cstr(leaf)?) {
            Ok(st) => Ok(Some(sys::kind_of(&st))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The size of the regular file at `rel`, without following it;
    /// `None` when there is none or it is something else.
    pub fn file_size(&self, rel: &str) -> io::Result<Option<u64>> {
        use std::os::fd::AsFd;
        let (parents, leaf) = split_leaf(rel)?;
        let dir = match self.walk(&parents) {
            Ok(fd) => fd,
            Err(Walk::Missing | Walk::NotDir) => return Ok(None),
            Err(Walk::Link(component)) => {
                return Err(link_error(component.trim_end_matches('/')));
            }
            Err(Walk::Io(e)) => return Err(e),
        };
        match sys::lstat_at(dir.as_fd(), &sys::cstr(leaf)?) {
            Ok(st) if sys::kind_of(&st) == EntryKind::File => Ok(Some(st.st_size.max(0) as u64)),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The length and last modification of the regular file at `rel`,
    /// without following it; `None` when there is none or it is something
    /// else. The same body as [`Beneath::file_size`], with the `stat`'s
    /// modification time.
    pub fn file_stamp(&self, rel: &str) -> io::Result<Option<FileStamp>> {
        use std::os::fd::AsFd;
        let (parents, leaf) = split_leaf(rel)?;
        let dir = match self.walk(&parents) {
            Ok(fd) => fd,
            Err(Walk::Missing | Walk::NotDir) => return Ok(None),
            Err(Walk::Link(component)) => {
                return Err(link_error(component.trim_end_matches('/')));
            }
            Err(Walk::Io(e)) => return Err(e),
        };
        match sys::lstat_at(dir.as_fd(), &sys::cstr(leaf)?) {
            Ok(st) if sys::kind_of(&st) == EntryKind::File => Ok(Some(FileStamp {
                len: st.st_size.max(0) as u64,
                modified: st_time(st.st_mtime, st.st_mtime_nsec),
            })),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Creates every missing directory of `rel`, mode 0700.
    pub fn mkdir_all(&self, rel: &str) -> io::Result<()> {
        use std::os::fd::AsFd;
        crate::process_mode::guard_write(&self.anchor.join(rel))?;
        let segs = segments(rel)?;
        let mut cur = self.dir.try_clone()?;
        for seg in segs {
            let name = sys::cstr(seg)?;
            let next = match sys::open_dir(cur.as_fd(), &name) {
                Ok(fd) => fd,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    match sys::mkdirat(cur.as_fd(), &name) {
                        Ok(()) => {}
                        // Created by someone else meanwhile.
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e),
                    }
                    sys::open_dir(cur.as_fd(), &name)
                        .map_err(|e| Walk::classify(cur.as_fd(), &name, e, seg).into_io(rel))?
                }
                Err(e) => return Err(Walk::classify(cur.as_fd(), &name, e, seg).into_io(rel)),
            };
            cur = next;
        }
        Ok(())
    }

    /// Writes `bytes` as the new file `name` in the directory `dir_rel`:
    /// a 0600 temp file, fsync, rename within the directory, directory
    /// fsync. An existing `name` is replaced as a whole.
    pub fn write_new(&self, dir_rel: &str, name: &str, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write as _;
        use std::os::fd::AsFd;
        let segs = segments(dir_rel)?;
        let leaf = one_segment(name)?;
        crate::process_mode::guard_write(&self.anchor.join(dir_rel).join(leaf))?;
        let dir = self.walk_io(&segs, dir_rel)?;
        #[cfg(test)]
        tests::between_steps();
        let tmp = sys::cstr(&temp_name())?;
        let fd = sys::openat(
            dir.as_fd(),
            &tmp,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            0o600,
        )?;
        let mut file = std::fs::File::from(fd);
        let written = file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| sys::renameat(dir.as_fd(), &tmp, dir.as_fd(), &sys::cstr(leaf)?));
        if let Err(e) = written {
            let _ = sys::unlinkat(dir.as_fd(), &tmp, false);
            return Err(e);
        }
        sys::fsync(dir.as_fd())
    }

    /// Syncs the directory at `rel` (or the anchor for `""`) through the
    /// descriptor walk: no link followed at any component, nothing opened
    /// that is not a directory. A link or a non-directory at a walked
    /// component is refused, never opened.
    pub fn sync_dir(&self, rel: &str) -> io::Result<()> {
        use std::os::fd::AsFd;
        let segs = segments(rel)?;
        let dir = self.walk_io(&segs, rel)?;
        sys::fsync(dir.as_fd())
    }

    /// Opens the regular file at `rel` for reading and appending, creating
    /// it 0600 when missing, never following a link at any component on the
    /// way: the one descriptor a torn tail is repaired through and appended
    /// to, so the bytes that were read are the bytes that are written. An
    /// existing entry that is not a regular file with one link is refused,
    /// as is a link at any directory on the way. The answer carries the
    /// directory the file was opened from, so the caller syncs that one
    /// and never a path reopened after the walk.
    pub fn open_read_append(&self, rel: &str) -> io::Result<OpenedAppend> {
        use std::os::fd::AsFd;
        let (parents, leaf) = split_leaf(rel)?;
        crate::process_mode::guard_write(&self.anchor.join(rel))?;
        let dir = self.walk_io(&parents, rel)?;
        let name = sys::cstr(leaf)?;
        #[cfg(test)]
        tests::between_steps();
        let fd = sys::openat(
            dir.as_fd(),
            &name,
            libc::O_RDWR
                | libc::O_APPEND
                | libc::O_CREAT
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC,
            0o600,
        )?;
        let file = std::fs::File::from(fd);
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{rel}` is not a regular file"),
            ));
        }
        // A hard link shares its mode with a file elsewhere: writing
        // through it would write that file too.
        if sys::nlink(&sys::fstat(file.as_fd())?) > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{rel}` has more than one link"),
            ));
        }
        super::narrow_open(&file);
        Ok(OpenedAppend { file, dir })
    }

    /// Creates `name` in the directory `dir_rel` exclusively (D7): the file
    /// must not exist, and a link at the name is never followed, so an
    /// existing file or link is answered `AlreadyExists` and whatever it
    /// holds stays untouched. The bytes land through the walked descriptor
    /// with `O_EXCL | O_NOFOLLOW`, mode 0600; the file and its directory are
    /// fsynced.
    pub fn create_exclusive(&self, dir_rel: &str, name: &str, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write as _;
        use std::os::fd::AsFd;
        let segs = segments(dir_rel)?;
        let leaf = one_segment(name)?;
        crate::process_mode::guard_write(&self.anchor.join(dir_rel).join(leaf))?;
        let dir = self.walk_io(&segs, dir_rel)?;
        #[cfg(test)]
        tests::between_steps();
        let fd = sys::openat(
            dir.as_fd(),
            &sys::cstr(leaf)?,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            0o600,
        )?;
        let mut file = std::fs::File::from(fd);
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        if let Err(e) = written {
            // A partial write must not leave a half file behind.
            let _ = sys::unlinkat(dir.as_fd(), &sys::cstr(leaf)?, false);
            return Err(e);
        }
        sys::fsync(dir.as_fd())
    }

    /// Moves `from_rel` to `to_rel`, both beneath the anchor.
    pub fn rename_within(&self, from_rel: &str, to_rel: &str) -> io::Result<()> {
        use std::os::fd::AsFd;
        crate::process_mode::guard_write(&self.anchor.join(from_rel))?;
        crate::process_mode::guard_write(&self.anchor.join(to_rel))?;
        let (from_parents, from_leaf) = split_leaf(from_rel)?;
        let (to_parents, to_leaf) = split_leaf(to_rel)?;
        let from_dir = self.walk_io(&from_parents, from_rel)?;
        let to_dir = self.walk_io(&to_parents, to_rel)?;
        sys::renameat(
            from_dir.as_fd(),
            &sys::cstr(from_leaf)?,
            to_dir.as_fd(),
            &sys::cstr(to_leaf)?,
        )?;
        sys::fsync(to_dir.as_fd())?;
        if from_parents != to_parents {
            sys::fsync(from_dir.as_fd())?;
        }
        Ok(())
    }

    /// Removes the file, link or empty directory at `rel` (a link itself,
    /// never what it points at). A missing entry is no error.
    pub fn remove(&self, rel: &str) -> io::Result<()> {
        use std::os::fd::AsFd;
        crate::process_mode::guard_write(&self.anchor.join(rel))?;
        let (parents, leaf) = split_leaf(rel)?;
        let dir = match self.walk(&parents) {
            Ok(fd) => fd,
            Err(Walk::Missing | Walk::NotDir) => return Ok(()),
            Err(w) => return Err(w.into_io(rel)),
        };
        let name = sys::cstr(leaf)?;
        let is_dir = match sys::lstat_at(dir.as_fd(), &name) {
            Ok(st) => sys::kind_of(&st) == EntryKind::Dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        match sys::unlinkat(dir.as_fd(), &name, is_dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Holds the lock file `name` in the directory `dir_rel` (created 0600
    /// when missing), waiting up to `wait` while another handle holds it;
    /// then a `WouldBlock` error. The kernel releases it when the holder's
    /// process ends, however it ends.
    pub fn hold_lock(
        &self,
        dir_rel: &str,
        name: &str,
        wait: std::time::Duration,
    ) -> io::Result<super::HeldLock> {
        use std::os::fd::AsFd;
        let segs = segments(dir_rel)?;
        let leaf = one_segment(name)?;
        crate::process_mode::guard_write(&self.anchor.join(dir_rel).join(leaf))?;
        let dir = self.walk_io(&segs, dir_rel)?;
        let fd = sys::openat(
            dir.as_fd(),
            &sys::cstr(leaf)?,
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0o600,
        )?;
        let file = std::fs::File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{dir_rel}/{leaf}` is not a regular file"),
            ));
        }
        #[cfg(test)]
        tests::after_lock_file(&self.anchor.join(dir_rel).join(leaf));
        let deadline = std::time::Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(super::HeldLock { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(LOCK_STEP);
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!("`{dir_rel}/{leaf}` is held by a live owner; try again"),
                    ));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    /// Whether the lock file `rel` is held, without creating or holding
    /// it: writes nothing.
    pub fn probe_lock(&self, rel: &str) -> io::Result<LockState> {
        use std::os::fd::AsFd;
        let (parents, leaf) = split_leaf(rel)?;
        let dir = match self.walk(&parents) {
            Ok(fd) => fd,
            Err(Walk::Missing | Walk::NotDir) => return Ok(LockState::Absent),
            Err(w) => return Err(w.into_io(rel)),
        };
        let fd = match sys::openat(
            dir.as_fd(),
            &sys::cstr(leaf)?,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        ) {
            Ok(fd) => fd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(LockState::Absent),
            Err(e) => return Err(e),
        };
        let file = std::fs::File::from(fd);
        match file.try_lock_shared() {
            Ok(()) => Ok(LockState::Free),
            Err(std::fs::TryLockError::WouldBlock) => Ok(LockState::Held),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

/// How walking to a directory failed.
#[cfg(unix)]
enum Walk {
    Missing,
    /// A link at a component of the path, named.
    Link(String),
    NotDir,
    Io(io::Error),
}

#[cfg(unix)]
impl Walk {
    /// The failed open of `name` in `dir`, told apart by looking at the
    /// entry without following it (`ELOOP`, `ENOTDIR` and `EMLINK` mean a
    /// link on some systems and a file on others). `component` is the path
    /// of the component that was opened, so the refusal names it.
    fn classify(
        dir: std::os::fd::BorrowedFd<'_>,
        name: &std::ffi::CStr,
        e: io::Error,
        component: &str,
    ) -> Walk {
        if e.kind() == io::ErrorKind::NotFound {
            return Walk::Missing;
        }
        match sys::lstat_at(dir, name) {
            Ok(st) if sys::kind_of(&st) == EntryKind::Link => Walk::Link(component.to_string()),
            Ok(st) if sys::kind_of(&st) != EntryKind::Dir => Walk::NotDir,
            Err(e2) if e2.kind() == io::ErrorKind::NotFound => Walk::Missing,
            _ => Walk::Io(e),
        }
    }

    fn into_io(self, rel: &str) -> io::Error {
        match self {
            Walk::Missing => {
                io::Error::new(io::ErrorKind::NotFound, format!("`{rel}` does not exist"))
            }
            Walk::Link(component) => link_error(component.trim_end_matches('/')),
            Walk::NotDir => io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{rel}` goes through something that is not a directory"),
            ),
            Walk::Io(e) => e,
        }
    }
}

/// Why the file `st` describes is not read under `cap`, if it is not.
#[cfg(unix)]
fn refusal_of(st: &libc::stat, cap: u64) -> Option<ReadRefusal> {
    match sys::kind_of(st) {
        EntryKind::File => {}
        EntryKind::Link => return Some(ReadRefusal::Link),
        EntryKind::Dir | EntryKind::Other => return Some(ReadRefusal::NotRegular),
    }
    if sys::nlink(st) > 1 {
        return Some(ReadRefusal::HardLink);
    }
    let size = st.st_size.max(0) as u64;
    (size > cap).then_some(ReadRefusal::TooLarge { size })
}

/// The bytes read with one byte of room past the cap: a file that grew
/// past the cap after its size was checked is refused, never cut.
fn finish_read(bytes: Vec<u8>, cap: u64) -> CappedRead {
    if bytes.len() as u64 > cap {
        return CappedRead::Refused(ReadRefusal::TooLarge {
            size: bytes.len() as u64,
        });
    }
    let digest = crate::content::sha256_hex(&bytes);
    CappedRead::Read { bytes, digest }
}

/// A `stat`'s seconds and nanoseconds since the epoch as a `SystemTime`;
/// the seconds may predate it.
#[cfg(unix)]
fn st_time(secs: i64, nsecs: i64) -> SystemTime {
    if secs >= 0 {
        std::time::UNIX_EPOCH + std::time::Duration::new(secs.unsigned_abs(), nsecs.max(0) as u32)
    } else if nsecs > 0 {
        std::time::UNIX_EPOCH
            - std::time::Duration::new((secs + 1).unsigned_abs(), (1_000_000_000 - nsecs) as u32)
    } else {
        std::time::UNIX_EPOCH - std::time::Duration::new(secs.unsigned_abs(), 0)
    }
}

fn one_segment(name: &str) -> io::Result<&str> {
    match segments(name)?.as_slice() {
        [one] => Ok(one),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{name}` is not one path segment"),
        )),
    }
}

#[cfg(not(unix))]
impl Beneath {
    /// Opens `anchor` once; it must be a directory and not a link.
    pub fn open(anchor: &Path) -> io::Result<Self> {
        let meta = std::fs::symlink_metadata(anchor)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a directory", anchor.display()),
            ));
        }
        Ok(Beneath {
            anchor: anchor.to_path_buf(),
        })
    }

    /// The path of `segs`, every component checked not to be a link.
    fn checked(&self, segs: &[&str], rel: &str) -> io::Result<PathBuf> {
        let mut cur = self.anchor.clone();
        for seg in segs {
            cur.push(seg);
            match std::fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_symlink() => return Err(link_error(rel)),
                _ => {}
            }
        }
        Ok(cur)
    }

    /// The path of the component of `segs` that is a link, if any: the
    /// refusal names it, so the remedy can name it too.
    fn link_component(&self, segs: &[&str]) -> Option<String> {
        let mut cur = self.anchor.clone();
        let mut component = String::new();
        for seg in segs {
            cur.push(seg);
            component.push_str(seg);
            component.push('/');
            if std::fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
                return Some(component);
            }
        }
        None
    }

    /// Reads the regular file at `rel`, at most `cap` bytes.
    pub fn read_regular_capped(&self, rel: &str, cap: u64) -> io::Result<CappedRead> {
        self.read_regular(rel, cap, false)
    }

    /// Reads the first `cap` bytes of the regular file at `rel` (all of
    /// it when shorter): a larger file is read up to the cap, never
    /// refused for its size. Every other refusal of
    /// [`Beneath::read_regular_capped`] holds.
    pub fn read_regular_head(&self, rel: &str, cap: u64) -> io::Result<CappedRead> {
        self.read_regular(rel, cap, true)
    }

    /// The read of [`Beneath::read_regular_capped`], or of its head only.
    fn read_regular(&self, rel: &str, cap: u64, head: bool) -> io::Result<CappedRead> {
        use std::io::Read as _;
        let segs = segments(rel)?;
        // A link at a parent component is named as that component; a link
        // at the last component is the entry itself, like the unix twin
        // answers, so the remedy never calls the file a directory.
        let (parents, _) = segs.split_at(segs.len().saturating_sub(1));
        if let Some(component) = self.link_component(parents) {
            return Ok(CappedRead::Refused(ReadRefusal::LinkAt {
                component: component.trim_end_matches('/').to_string(),
            }));
        }
        let path = match self.checked(&segs, rel) {
            Ok(p) => p,
            Err(_) => return Ok(CappedRead::Refused(ReadRefusal::Link)),
        };
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(CappedRead::Refused(ReadRefusal::Missing));
            }
            Err(e) => return Err(e),
        };
        if !meta.is_file() {
            return Ok(CappedRead::Refused(ReadRefusal::NotRegular));
        }
        if !head && meta.len() > cap {
            return Ok(CappedRead::Refused(ReadRefusal::TooLarge {
                size: meta.len(),
            }));
        }
        let mut bytes = Vec::new();
        std::fs::File::open(&path)?
            .take(cap.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if head {
            bytes.truncate(usize::try_from(cap).unwrap_or(usize::MAX));
        }
        Ok(finish_read(bytes, cap))
    }

    /// Lists the directory at `rel` (`""` for the anchor), one level,
    /// counting every entry examined against `budget`.
    pub fn list_dir(&self, rel: &str, budget: &mut ListBudget) -> io::Result<Listing> {
        let path = self.checked(&segments(rel)?, rel)?;
        let mut listing = Listing::default();
        for entry in std::fs::read_dir(&path)? {
            if budget.remaining == 0 {
                listing.exhausted = true;
                break;
            }
            budget.remaining -= 1;
            let entry = entry?;
            let ft = entry.file_type()?;
            let kind = if ft.is_symlink() {
                EntryKind::Link
            } else if ft.is_dir() {
                EntryKind::Dir
            } else if ft.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            };
            listing.entries.push(ListedEntry {
                name: entry.file_name(),
                kind,
            });
        }
        listing.entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(listing)
    }

    /// What the entry at `rel` is, without following it.
    pub fn kind(&self, rel: &str) -> io::Result<Option<EntryKind>> {
        let path = self.checked(&segments(rel)?, rel)?;
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_symlink() => Ok(Some(EntryKind::Link)),
            Ok(m) if m.is_dir() => Ok(Some(EntryKind::Dir)),
            Ok(m) if m.is_file() => Ok(Some(EntryKind::File)),
            Ok(_) => Ok(Some(EntryKind::Other)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The size of the regular file at `rel`, without following it.
    pub fn file_size(&self, rel: &str) -> io::Result<Option<u64>> {
        let path = self.checked(&segments(rel)?, rel)?;
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => Ok(Some(m.len())),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The length and last modification of the regular file at `rel`,
    /// without following it; the portable twin of the descriptor-relative
    /// [`Beneath::file_stamp`].
    pub fn file_stamp(&self, rel: &str) -> io::Result<Option<FileStamp>> {
        let path = self.checked(&segments(rel)?, rel)?;
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => Ok(Some(FileStamp {
                len: m.len(),
                modified: m.modified()?,
            })),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Creates every missing directory of `rel`.
    pub fn mkdir_all(&self, rel: &str) -> io::Result<()> {
        crate::process_mode::guard_write(&self.anchor.join(rel))?;
        let path = self.checked(&segments(rel)?, rel)?;
        std::fs::create_dir_all(path)
    }

    /// Writes `bytes` as the new file `name` in the directory `dir_rel`.
    pub fn write_new(&self, dir_rel: &str, name: &str, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write as _;
        let leaf = one_segment(name)?;
        crate::process_mode::guard_write(&self.anchor.join(dir_rel).join(leaf))?;
        let dir = self.checked(&segments(dir_rel)?, dir_rel)?;
        let tmp = dir.join(temp_name());
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let written = file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| std::fs::rename(&tmp, dir.join(leaf)));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }

    /// Syncs the directory at `rel` (or the anchor for `""`). The portable
    /// twin of the descriptor-relative [`Beneath::sync_dir`]: the checked
    /// path walk refuses a link, and the platform has no directory sync
    /// (`fsutil::sync_dir` is a no-op off unix), so the walk is all there
    /// is to do.
    pub fn sync_dir(&self, rel: &str) -> io::Result<()> {
        let _ = self.checked(&segments(rel)?, rel)?;
        Ok(())
    }

    /// Opens the regular file at `rel` for reading and appending, creating
    /// it when missing, every component checked not to be a link. A link at
    /// the leaf, a non-regular entry and (on unix) a second hard link are
    /// refused. The portable twin of the descriptor-relative unix
    /// [`Beneath::open_read_append`]: a checked path walk without the
    /// descriptor guarantees (a link swapped in between the check and the
    /// open would be followed), like every reader of this half.
    pub fn open_read_append(&self, rel: &str) -> io::Result<OpenedAppend> {
        let path = self.checked(&segments(rel)?, rel)?;
        crate::process_mode::guard_write(&path)?;
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut options = std::fs::OpenOptions::new();
                options.read(true).append(true).create(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                return options.open(&path).map(|file| OpenedAppend { file });
            }
            Err(e) => return Err(e),
        };
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{rel}` is a symlink"),
            ));
        }
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{rel}` is not a regular file"),
            ));
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)?;
        Ok(OpenedAppend { file })
    }

    /// Creates `name` in the directory `dir_rel` exclusively (D7): the file
    /// must not exist, and `create_new` refuses an existing file or link
    /// with `AlreadyExists` without following it.
    pub fn create_exclusive(&self, dir_rel: &str, name: &str, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write as _;
        let leaf = one_segment(name)?;
        crate::process_mode::guard_write(&self.anchor.join(dir_rel).join(leaf))?;
        let dir = self.checked(&segments(dir_rel)?, dir_rel)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(leaf))?;
        file.write_all(bytes)?;
        file.sync_all()
    }

    /// Moves `from_rel` to `to_rel`, both beneath the anchor.
    pub fn rename_within(&self, from_rel: &str, to_rel: &str) -> io::Result<()> {
        crate::process_mode::guard_write(&self.anchor.join(from_rel))?;
        crate::process_mode::guard_write(&self.anchor.join(to_rel))?;
        let from = self.checked(&segments(from_rel)?, from_rel)?;
        let to = self.checked(&segments(to_rel)?, to_rel)?;
        std::fs::rename(from, to)
    }

    /// Removes the file, link or empty directory at `rel`.
    pub fn remove(&self, rel: &str) -> io::Result<()> {
        crate::process_mode::guard_write(&self.anchor.join(rel))?;
        let path = self.checked(&segments(rel)?, rel)?;
        let removed = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => std::fs::remove_dir(&path),
            Ok(_) => std::fs::remove_file(&path),
            Err(e) => Err(e),
        };
        match removed {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Holds the lock file `name` in the directory `dir_rel`.
    pub fn hold_lock(
        &self,
        dir_rel: &str,
        name: &str,
        wait: std::time::Duration,
    ) -> io::Result<super::HeldLock> {
        let leaf = one_segment(name)?;
        crate::process_mode::guard_write(&self.anchor.join(dir_rel).join(leaf))?;
        let dir = self.checked(&segments(dir_rel)?, dir_rel)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(leaf))?;
        let deadline = std::time::Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(super::HeldLock { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(LOCK_STEP);
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!("`{dir_rel}/{leaf}` is held by a live owner; try again"),
                    ));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    /// Whether the lock file `rel` is held, without creating or holding it.
    pub fn probe_lock(&self, rel: &str) -> io::Result<LockState> {
        let path = self.checked(&segments(rel)?, rel)?;
        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(LockState::Absent),
            Err(e) => return Err(e),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(LockState::Free),
            Err(std::fs::TryLockError::WouldBlock) => Ok(LockState::Held),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

impl Beneath {
    /// The anchor this was opened on.
    pub fn anchor(&self) -> &Path {
        &self.anchor
    }
}

#[cfg(unix)]
impl Beneath {
    /// Removes the tree at `rel` (a file, a link or a directory with
    /// everything in it), never following a link. A missing entry is no
    /// error. Every entry is removed by its raw name through its parent's
    /// descriptor, so a name that is not UTF-8 goes too, and the walk keeps
    /// its own stack, so a deep tree needs no deep recursion.
    pub fn remove_tree(&self, rel: &str) -> io::Result<()> {
        use std::os::fd::{AsFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;
        crate::process_mode::guard_write(&self.anchor.join(rel))?;
        let (parents, leaf) = split_leaf(rel)?;
        let parent = match self.walk(&parents) {
            Ok(fd) => fd,
            Err(Walk::Missing | Walk::NotDir) => return Ok(()),
            Err(w) => return Err(w.into_io(rel)),
        };
        let name = sys::cstr(leaf)?;
        let gone = |r: io::Result<()>| match r {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        match sys::lstat_at(parent.as_fd(), &name) {
            Ok(st) if sys::kind_of(&st) == EntryKind::Dir => {}
            Ok(_) => return gone(sys::unlinkat(parent.as_fd(), &name, false)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
        // Each level: its parent's descriptor, its name there, its own.
        let top = sys::open_dir(parent.as_fd(), &name)?;
        let mut stack: Vec<(OwnedFd, std::ffi::CString, OwnedFd)> = vec![(parent, name, top)];
        while let Some(depth) = stack.len().checked_sub(1) {
            let (names, _) = sys::read_dir(stack[depth].2.as_fd(), || true)?;
            let mut child = None;
            for (raw, kind) in names {
                let c = std::ffi::CString::new(raw.as_bytes())
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                let dir = stack[depth].2.as_fd();
                let kind = match kind {
                    Some(k) => k,
                    None => match sys::lstat_at(dir, &c) {
                        Ok(st) => sys::kind_of(&st),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e),
                    },
                };
                if kind == EntryKind::Dir {
                    match sys::open_dir(dir, &c) {
                        Ok(fd) => {
                            child = Some((c, fd));
                            break;
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        // Swapped for a link or a file since the listing:
                        // the entry itself goes.
                        Err(_) => gone(sys::unlinkat(dir, &c, false))?,
                    }
                } else {
                    gone(sys::unlinkat(dir, &c, false))?;
                }
            }
            match child {
                Some((c, fd)) => {
                    let parent = stack[depth].2.try_clone()?;
                    stack.push((parent, c, fd));
                }
                None => {
                    let (parent, name, dir) = stack.pop().expect("a level");
                    drop(dir);
                    gone(sys::unlinkat(parent.as_fd(), &name, true))?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
/// Whether `e` says the process or the system ran out of descriptors: a
/// walk that hits it fails instead of skipping what it could not open.
fn out_of_descriptors(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE))
}

#[cfg(unix)]
impl Beneath {
    /// Gives the directory at `rel` and every directory below it mode 0700
    /// (so a tree a step made read-only can be removed), each through its
    /// own descriptor, never following a link: a link is left as it is and
    /// what it points at is never changed. A directory that cannot be
    /// opened is left as it is (its removal then reports it). `rel` itself
    /// must be a directory reached without a link.
    pub fn make_dirs_private(&self, rel: &str) -> io::Result<()> {
        use std::os::fd::{AsFd, AsRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;
        crate::process_mode::guard_write(&self.anchor.join(rel))?;
        let top = self.walk_io(&segments(rel)?, rel)?;
        let chmod = |fd: &OwnedFd| {
            // SAFETY: fchmod(2) on a descriptor this walk owns.
            unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) };
        };
        chmod(&top);
        // The subdirectory names of one open directory, read after its
        // mode was repaired.
        // A listing that fails for want of a descriptor fails the walk;
        // any other failed listing leaves that directory's children as
        // they are (their removal then reports them).
        let subdirs = |dir: &OwnedFd| -> io::Result<Vec<std::ffi::CString>> {
            let names = match sys::read_dir(dir.as_fd(), || true) {
                Ok((names, _)) => names,
                Err(e) if out_of_descriptors(&e) => return Err(e),
                Err(_) => return Ok(Vec::new()),
            };
            Ok(names
                .into_iter()
                .filter_map(|(raw, kind)| {
                    let c = std::ffi::CString::new(raw.as_bytes()).ok()?;
                    let kind = match kind {
                        Some(k) => k,
                        None => sys::kind_of(&sys::lstat_at(dir.as_fd(), &c).ok()?),
                    };
                    (kind == EntryKind::Dir).then_some(c)
                })
                .collect())
        };
        // Depth first, one child at a time: the walk holds one descriptor
        // per level, never one per sibling.
        let names = subdirs(&top)?;
        let mut stack: Vec<(OwnedFd, Vec<std::ffi::CString>)> = vec![(top, names)];
        while let Some((dir, names)) = stack.last_mut() {
            // `O_NOFOLLOW`: an entry swapped for a link is not opened.
            let opened = names.pop().map(|c| sys::open_dir(dir.as_fd(), &c));
            match opened {
                None => {
                    stack.pop();
                }
                Some(Ok(fd)) => {
                    chmod(&fd);
                    let names = subdirs(&fd)?;
                    stack.push((fd, names));
                }
                // Out of descriptors is a failure, never a skipped directory.
                Some(Err(e)) if out_of_descriptors(&e) => {
                    return Err(e);
                }
                Some(Err(_)) => {}
            }
        }
        Ok(())
    }
}

#[cfg(not(unix))]
impl Beneath {
    /// Directory modes are not changed off unix.
    pub fn make_dirs_private(&self, rel: &str) -> io::Result<()> {
        self.kind(rel).map(|_| ())
    }

    /// Removes the tree at `rel` (a file, a link or a directory with
    /// everything in it), never following a link. A missing entry is no
    /// error.
    pub fn remove_tree(&self, rel: &str) -> io::Result<()> {
        if self.kind(rel)? == Some(EntryKind::Dir) {
            let mut budget = ListBudget {
                remaining: usize::MAX,
            };
            for entry in self.list_dir(rel, &mut budget)?.entries {
                let name = entry.name.to_str().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "a name that is not UTF-8")
                })?;
                self.remove_tree(&format!("{rel}/{name}"))?;
            }
        }
        self.remove(rel)
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        /// What runs inside [`Beneath::write_new`] after the directory
        /// descriptor is open and before the temp file is created, on this
        /// thread (a test's swap).
        static BETWEEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    thread_local! {
        /// What runs inside [`Beneath::read_regular_capped`] after the
        /// entry was looked at and before it is opened, on this thread.
        static AFTER_LOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// A step planted after a lock file exists; `true` once it ran.
    type LockStep = Box<dyn FnMut(&Path) -> bool>;

    thread_local! {
        /// What runs inside [`Beneath::hold_lock`] after the lock file
        /// exists and before it is locked, on this thread, with its path;
        /// it stays planted until it answers that it ran.
        static AFTER_LOCK_FILE: std::cell::RefCell<Option<LockStep>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn after_lock_file(path: &Path) {
        if let Some(mut step) = AFTER_LOCK_FILE.with(|b| b.borrow_mut().take())
            && !step(path)
        {
            AFTER_LOCK_FILE.with(|b| *b.borrow_mut() = Some(step));
        }
    }

    /// Plants a step for the next [`Beneath::hold_lock`] calls on this
    /// thread, until one answers `true`.
    pub(crate) fn plant_after_lock_file(step: impl FnMut(&Path) -> bool + 'static) {
        AFTER_LOCK_FILE.with(|b| *b.borrow_mut() = Some(Box::new(step)));
    }

    /// Runs the swap a test planted, once.
    pub(super) fn between_steps() {
        if let Some(swap) = BETWEEN.with(|b| b.borrow_mut().take()) {
            swap();
        }
    }

    /// Plants a swap for the next [`Beneath::write_new`] on this thread.
    pub(crate) fn plant_between(swap: impl FnOnce() + 'static) {
        BETWEEN.with(|b| *b.borrow_mut() = Some(Box::new(swap)));
    }

    pub(super) fn between_look_and_open() {
        if let Some(swap) = AFTER_LOOK.with(|b| b.borrow_mut().take()) {
            swap();
        }
    }

    fn plant_after_look(swap: impl FnOnce() + 'static) {
        AFTER_LOOK.with(|b| *b.borrow_mut() = Some(Box::new(swap)));
    }

    /// A head read takes the first bytes of a file larger than the cap,
    /// where the capped read refuses it; a short file is read whole.
    #[test]
    fn a_head_read_takes_the_first_bytes_of_a_larger_file() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("big.md"), b"0123456789").unwrap();
        std::fs::write(t.path().join("small.md"), b"abc").unwrap();
        let b = Beneath::open(t.path()).unwrap();
        assert!(matches!(
            b.read_regular_capped("big.md", 4).unwrap(),
            CappedRead::Refused(ReadRefusal::TooLarge { size: 10 })
        ));
        match b.read_regular_head("big.md", 4).unwrap() {
            CappedRead::Read { bytes, .. } => assert_eq!(bytes, b"0123"),
            other => panic!("{other:?}"),
        }
        match b.read_regular_head("small.md", 4).unwrap() {
            CappedRead::Read { bytes, .. } => assert_eq!(bytes, b"abc"),
            other => panic!("{other:?}"),
        }
    }

    /// A head read keeps every other refusal: a link at a parent
    /// component, a hard-linked file.
    #[test]
    fn a_head_read_refuses_a_parent_link_and_a_hard_link() {
        let t = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("SKILL.md"), b"outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), t.path().join("skill")).unwrap();
        std::fs::write(t.path().join("one.md"), b"one").unwrap();
        std::fs::hard_link(t.path().join("one.md"), t.path().join("two.md")).unwrap();
        let b = Beneath::open(t.path()).unwrap();
        assert!(matches!(
            b.read_regular_head("skill/SKILL.md", 1024).unwrap(),
            CappedRead::Refused(ReadRefusal::LinkAt { .. })
        ));
        assert!(matches!(
            b.read_regular_head("two.md", 1024).unwrap(),
            CappedRead::Refused(ReadRefusal::HardLink)
        ));
    }

    /// A regular file with one link is looked at, then swapped for a hard
    /// link of another file before it is opened: the open file is checked
    /// again and refused, its bytes never read.
    #[test]
    fn a_swap_to_a_hard_link_after_the_look_is_refused() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("report.md"), b"plain").unwrap();
        std::fs::write(t.path().join("secret"), b"other file").unwrap();
        let (dir, report) = (t.path().to_path_buf(), t.path().join("report.md"));
        plant_after_look(move || {
            std::fs::remove_file(&report).unwrap();
            std::fs::hard_link(dir.join("secret"), &report).unwrap();
        });
        let b = Beneath::open(t.path()).unwrap();
        assert!(matches!(
            b.read_regular_capped("report.md", 1024).unwrap(),
            CappedRead::Refused(ReadRefusal::HardLink)
        ));
    }

    /// A FIFO swapped in after the look is opened without blocking and
    /// refused as not regular.
    #[test]
    fn a_swap_to_a_fifo_after_the_look_is_refused_without_blocking() {
        let t = tempfile::tempdir().unwrap();
        let report = t.path().join("report.md");
        std::fs::write(&report, b"plain").unwrap();
        let path = t.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        // On its own thread, so a blocking open shows as a timeout here.
        std::thread::spawn(move || {
            plant_after_look(move || {
                std::fs::remove_file(&report).unwrap();
                let c = std::ffi::CString::new(report.as_os_str().as_encoded_bytes()).unwrap();
                // SAFETY: a NUL-terminated path.
                assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            });
            let b = Beneath::open(&path).unwrap();
            let _ = tx.send(b.read_regular_capped("report.md", 1024).unwrap());
        });
        let read = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the read never blocks");
        assert!(matches!(read, CappedRead::Refused(ReadRefusal::NotRegular)));
    }

    /// Another regular file renamed over the entry after the look is
    /// refused: what was looked at is not what was opened.
    #[test]
    fn a_swap_to_another_file_after_the_look_is_refused() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("report.md"), b"plain").unwrap();
        std::fs::write(t.path().join("other"), b"other bytes").unwrap();
        let dir = t.path().to_path_buf();
        plant_after_look(move || {
            std::fs::rename(dir.join("other"), dir.join("report.md")).unwrap();
        });
        let b = Beneath::open(t.path()).unwrap();
        assert!(matches!(
            b.read_regular_capped("report.md", 1024).unwrap(),
            CappedRead::Refused(_)
        ));
    }

    /// The permission walk opens every directory without following a
    /// link, so a link's target keeps its mode.
    #[test]
    fn make_dirs_private_never_follows_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let outside = t.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o555)).unwrap();
        let root = t.path().join("root");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("a/link")).unwrap();
        std::fs::set_permissions(root.join("a/b"), std::fs::Permissions::from_mode(0o555)).unwrap();
        std::fs::set_permissions(root.join("a"), std::fs::Permissions::from_mode(0o555)).unwrap();
        let b = Beneath::open(&root).unwrap();
        b.make_dirs_private("a").unwrap();
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root.join("a")), 0o700);
        assert_eq!(mode(&root.join("a/b")), 0o700);
        assert_eq!(mode(&outside), 0o555, "the link's target was not changed");
        // A link at the start is refused, never followed.
        assert!(b.make_dirs_private("a/link").is_err());
        b.remove_tree("a").unwrap();
        assert!(!root.join("a").exists());
        assert!(outside.is_dir(), "the link was unlinked, its target kept");
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Running out of descriptors is told apart from every other failure
    /// of an open or a listing, which only leaves a directory as it is.
    #[test]
    fn only_descriptor_exhaustion_fails_the_permission_walk() {
        use super::out_of_descriptors;
        assert!(out_of_descriptors(&io::Error::from_raw_os_error(
            libc::EMFILE
        )));
        assert!(out_of_descriptors(&io::Error::from_raw_os_error(
            libc::ENFILE
        )));
        assert!(!out_of_descriptors(&io::Error::from_raw_os_error(
            libc::EACCES
        )));
        assert!(!out_of_descriptors(&io::Error::from_raw_os_error(
            libc::ELOOP
        )));
        assert!(!out_of_descriptors(&io::Error::other("other")));
    }

    /// A wide tree is repaired whole: every sibling and its children get
    /// 0700, walked one child at a time.
    #[test]
    fn make_dirs_private_repairs_a_wide_tree() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("root");
        for i in 0..64 {
            let d = root.join(format!("a/s{i}/inner"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("f"), b"x").unwrap();
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o555)).unwrap();
            std::fs::set_permissions(d.parent().unwrap(), std::fs::Permissions::from_mode(0o555))
                .unwrap();
        }
        let b = Beneath::open(&root).unwrap();
        b.make_dirs_private("a").unwrap();
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        for i in 0..64 {
            assert_eq!(mode(&root.join(format!("a/s{i}"))), 0o700);
            assert_eq!(mode(&root.join(format!("a/s{i}/inner"))), 0o700);
        }
        b.remove_tree("a").unwrap();
        assert!(!root.join("a").exists());
    }

    /// A name that is not UTF-8 and a deep chain of directories are
    /// removed whole.
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "APFS refuses a file name that is not UTF-8"
    )]
    fn remove_tree_removes_names_that_are_not_utf8_and_deep_trees() {
        use std::os::unix::ffi::OsStrExt;
        let t = tempfile::tempdir().unwrap();
        let top = t.path().join("results/staging/tok");
        std::fs::create_dir_all(&top).unwrap();
        std::fs::write(top.join(std::ffi::OsStr::from_bytes(b"bad\xff")), b"x").unwrap();
        let mut deep = top.clone();
        for _ in 0..200 {
            deep.push("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("leaf"), b"y").unwrap();
        let b = Beneath::open(t.path()).unwrap();
        b.remove_tree("results/staging/tok").unwrap();
        assert!(!top.exists());
        assert!(t.path().join("results/staging").exists());
    }

    /// The target directory is swapped for a link after its descriptor was
    /// opened and before the temp file is created: the file lands in the
    /// directory that was opened (now moved aside), never where the link
    /// points.
    #[test]
    fn a_directory_swapped_inside_a_write_is_never_gone_through() {
        let t = tempfile::tempdir().unwrap();
        let run = t.path().join("run");
        let outside = t.path().join("outside");
        std::fs::create_dir_all(run.join("results/staging")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let b = Beneath::open(&run).unwrap();
        let (staging, aside, target) = (
            run.join("results/staging"),
            run.join("results/aside"),
            outside.clone(),
        );
        BETWEEN.with(|s| {
            *s.borrow_mut() = Some(Box::new(move || {
                std::fs::rename(&staging, &aside).unwrap();
                std::os::unix::fs::symlink(&target, &staging).unwrap();
            }))
        });
        b.write_new("results/staging", "txn.json", b"{}").unwrap();
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
        assert_eq!(
            std::fs::read(run.join("results/aside/txn.json")).unwrap(),
            b"{}"
        );
    }

    /// An existing name is answered `AlreadyExists` and its bytes stay
    /// exactly as they were: a save that finds a file never replaces it.
    #[test]
    fn create_exclusive_answers_already_exists_and_keeps_the_old_bytes() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("att/7")).unwrap();
        std::fs::write(t.path().join("att/7/a.txt"), b"first bytes").unwrap();
        let b = Beneath::open(t.path()).unwrap();
        let err = b
            .create_exclusive("att/7", "a.txt", b"replacement")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(
            std::fs::read(t.path().join("att/7/a.txt")).unwrap(),
            b"first bytes"
        );
        // A fresh name writes, and only that name.
        b.create_exclusive("att/7", "b.txt", b"second").unwrap();
        assert_eq!(
            std::fs::read(t.path().join("att/7/b.txt")).unwrap(),
            b"second"
        );
        assert_eq!(
            std::fs::read_dir(t.path().join("att/7")).unwrap().count(),
            2
        );
    }

    /// A link at the name is never followed: `O_EXCL | O_NOFOLLOW` refuses
    /// it, and the file it points at keeps its bytes.
    #[test]
    fn create_exclusive_never_follows_a_link_at_the_name() {
        let t = tempfile::tempdir().unwrap();
        let outside = t.path().join("outside");
        std::fs::create_dir_all(t.path().join("att/7")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("target.txt"), b"outside bytes").unwrap();
        std::os::unix::fs::symlink(outside.join("target.txt"), t.path().join("att/7/name.txt"))
            .unwrap();
        let b = Beneath::open(t.path()).unwrap();
        let err = b
            .create_exclusive("att/7", "name.txt", b"evil")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(
            std::fs::read(outside.join("target.txt")).unwrap(),
            b"outside bytes"
        );
        // Nothing new appeared outside.
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    }

    /// The target directory is swapped for a link after its descriptor was
    /// opened and before the file is created: the file lands in the
    /// directory that was opened (now moved aside), never where the link
    /// points.
    #[test]
    fn create_exclusive_refuses_a_directory_swapped_for_a_link() {
        let t = tempfile::tempdir().unwrap();
        let run = t.path().join("run");
        let outside = t.path().join("outside");
        std::fs::create_dir_all(run.join("attachments/staging")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let b = Beneath::open(&run).unwrap();
        let (staging, aside, target) = (
            run.join("attachments/staging"),
            run.join("attachments/aside"),
            outside.clone(),
        );
        BETWEEN.with(|s| {
            *s.borrow_mut() = Some(Box::new(move || {
                std::fs::rename(&staging, &aside).unwrap();
                std::os::unix::fs::symlink(&target, &staging).unwrap();
            }))
        });
        b.create_exclusive("attachments/staging", "a.txt", b"{}")
            .unwrap();
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
        assert_eq!(
            std::fs::read(run.join("attachments/aside/a.txt")).unwrap(),
            b"{}"
        );
    }

    /// `file_stamp` reads a regular file's length and time without
    /// following a link, like `file_size`: a link at the leaf is `None`, a
    /// directory link on the way an error.
    #[test]
    fn file_stamp_reads_a_regular_file_without_following_links() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("reports")).unwrap();
        std::fs::write(t.path().join("reports/junit.xml"), b"0123456789").unwrap();
        let b = Beneath::open(t.path()).unwrap();
        let stamp = b.file_stamp("reports/junit.xml").unwrap().unwrap();
        assert_eq!(stamp.len, 10);
        let meta = std::fs::metadata(t.path().join("reports/junit.xml")).unwrap();
        assert_eq!(stamp.modified, meta.modified().unwrap());
        // A link at the leaf: None, never what it points at.
        std::os::unix::fs::symlink(
            t.path().join("elsewhere.xml"),
            t.path().join("reports/link.xml"),
        )
        .unwrap();
        assert_eq!(b.file_stamp("reports/link.xml").unwrap(), None);
        // A directory link on the way: an error, as `file_size` gives.
        std::os::unix::fs::symlink(t.path().join("outside"), t.path().join("loop")).unwrap();
        assert!(b.file_stamp("loop/reports/junit.xml").is_err());
        // Nothing at the path: None.
        assert_eq!(b.file_stamp("reports/absent.xml").unwrap(), None);
    }

    crate::read_only_test! {
        /// Every write is refused in a read-only process; reads are not.
        fn guard_refuses_in_read_only_child() before t = {
            let t = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(t.path().join("results")).unwrap();
            std::fs::write(t.path().join("results/a"), b"x").unwrap();
            t
        } then {
            let b = Beneath::open(t.path()).unwrap();
            assert!(b.mkdir_all("results/objects").is_err());
            assert!(b.write_new("results", "b", b"y").is_err());
            assert!(b.create_exclusive("results", "d", b"z").is_err());
            assert!(b.rename_within("results/a", "results/c").is_err());
            assert!(b.remove("results/a").is_err());
            assert!(b.hold_lock("results", ".lock", std::time::Duration::ZERO).is_err());
            assert!(matches!(
                b.read_regular_capped("results/a", 10).unwrap(),
                CappedRead::Read { .. }
            ));
            assert!(!t.path().join("results/objects").exists());
            assert!(!t.path().join("results/b").exists());
            assert!(!t.path().join("results/.lock").exists());
        }
    }

    /// A directory and the anchor itself sync through their descriptors.
    #[test]
    fn sync_dir_syncs_a_walked_directory_and_the_anchor() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("a/b")).unwrap();
        let b = Beneath::open(t.path()).unwrap();
        b.sync_dir("a/b").unwrap();
        b.sync_dir("a").unwrap();
        b.sync_dir("").unwrap();
    }

    /// A link at a walked component is refused, never opened: the sync of
    /// the directory it names does not happen.
    #[test]
    fn sync_dir_refuses_a_link_at_a_component() {
        let t = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("a/real")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("elsewhere"), t.path().join("a/b")).unwrap();
        let b = Beneath::open(t.path()).unwrap();
        assert!(b.sync_dir("a/b").is_err());
        assert!(b.sync_dir("a/real").is_ok());
    }

    /// A FIFO at the walked path is refused without ever being opened: a
    /// sync that opened by path would block until a writer appears.
    #[test]
    fn sync_dir_never_opens_a_fifo() {
        let t = tempfile::tempdir().unwrap();
        let fifo = t.path().join("pipe");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let path = t.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        // On its own thread, so a blocking open shows as a timeout here.
        std::thread::spawn(move || {
            let b = Beneath::open(&path).unwrap();
            let _ = tx.send(b.sync_dir("pipe"));
        });
        let synced = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the sync never opens the FIFO");
        assert!(synced.is_err());
    }
}
