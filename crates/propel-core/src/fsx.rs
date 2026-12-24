//! Filesystem helpers shared by every install path: permissions and atomic, durable publication.
//!
//! Portable: the Windows client (the WSL2 bridge) shares them. There, Unix modes don't exist: a
//! private mode (no group or other bits, e.g. the mirrored API token's `0600`) gives the file a
//! DACL of its owner alone instead ([`chmod`]), whatever its directory would have it inherit, and
//! any other mode is a no-op. A directory can't be fsynced ([`sync_dir`] is a no-op), `rename`
//! replaces an existing file (std uses `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` semantics; a
//! virus scanner or indexer briefly holding the new file is retried) and the locks are
//! `LockFileEx` locks through std's [`std::fs::File::lock`] family, as `flock` is on Unix.

use crate::{PropelError, Result};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Sets `p`'s Unix permission bits. Windows has none: a private `mode` (no group or other bits)
/// on a file sets its DACL to its owner alone ([`owner_only`]); anything else only checks that
/// `p` exists.
pub fn chmod(p: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
            .map_err(|e| PropelError::io("chmod", p, e))
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(p)
            .and_then(|m| {
                if is_private(mode) && m.is_file() {
                    owner_only(p)
                } else {
                    Ok(())
                }
            })
            .map_err(|e| PropelError::io("chmod", p, e))
    }
}

/// A mode with no group or other bits (`0600`, `0400`): on Windows, an owner-only file.
pub fn is_private(mode: u32) -> bool {
    mode & 0o077 == 0
}

/// The DACL [`owner_only`] gives a file, as SDDL: protected (nothing inherited), one ACE
/// granting full access to the file's owner (`OW`, Owner Rights).
pub const OWNER_ONLY_SDDL: &str = "D:P(A;;FA;;;OW)";

/// Replaces the DACL of the file at `p` with [`OWNER_ONLY_SDDL`]: other users can't read it,
/// whatever its directory lets them inherit (a `PROPEL_HOME` like `C:\propel` gives
/// Authenticated Users access).
#[cfg(windows)]
pub fn owner_only(p: &Path) -> std::io::Result<()> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: u32,
            sd: *mut *mut c_void,
            len: *mut u32,
        ) -> i32;
        fn SetFileSecurityW(file: *const u16, info: u32, sd: *mut c_void) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }
    const SDDL_REVISION_1: u32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 0x4;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
    let sddl: Vec<u16> = OWNER_ONLY_SDDL.encode_utf16().chain([0]).collect();
    let path: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    let mut sd = std::ptr::null_mut();
    // SAFETY: both strings are NUL-terminated and outlive the calls; `sd` is freed once, below.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let ok = SetFileSecurityW(
            path.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            sd,
        );
        let r = if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        };
        LocalFree(sd);
        r
    }
}

/// Not Windows: Unix modes do this ([`chmod`]).
#[cfg(not(windows))]
pub fn owner_only(p: &Path) -> std::io::Result<()> {
    std::fs::metadata(p).map(drop)
}

/// `p`'s Unix permission bits (`0o644` for a file and `0o755` for a directory on Windows).
pub fn mode_of(m: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        if m.is_dir() { 0o755 } else { 0o644 }
    }
}

/// Options that create a new file with `mode` (where modes exist).
pub fn create_new_with_mode(mode: u32) -> std::fs::OpenOptions {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    o
}

/// A symlink at `link` to `target` (Unix only: Windows symlinks need a privilege, and nothing
/// the Windows client does makes one).
pub fn symlink(target: impl AsRef<Path>, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link);
    #[cfg(not(unix))]
    {
        let _ = (target, link);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks are only made on Unix",
        ))
    }
}

/// `chown -h uid:gid p` (Unix only; a no-op elsewhere).
pub fn lchown(p: &Path, uid: Option<u32>, gid: Option<u32>) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::lchown(p, uid, gid);
    #[cfg(not(unix))]
    {
        let _ = (p, uid, gid);
        Ok(())
    }
}

/// Fills `buf` from `f` at offset `off` (`pread`; on Windows a positioned read, which moves
/// the file's cursor: callers keep no cursor).
pub fn read_exact_at(f: &File, mut buf: &mut [u8], mut off: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(f, buf, off);
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(f, buf, off);
        match n {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Bytes that several threads read at the same time, each where it wants.
pub trait ReadAt: Send + Sync {
    /// Fills `buf` with the bytes from `off` on.
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()>;
}

impl ReadAt for File {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()> {
        read_exact_at(self, buf, off)
    }
}

#[cfg(test)]
impl ReadAt for Vec<u8> {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()> {
        let from = usize::try_from(off).unwrap();
        let bytes = self.get(from..from + buf.len());
        buf.copy_from_slice(bytes.ok_or(std::io::ErrorKind::UnexpectedEof)?);
        Ok(())
    }
}

/// Writes all of `buf` to `f` at offset `off` (`pwrite`; see [`read_exact_at`]).
pub fn write_all_at(f: &File, mut buf: &[u8], mut off: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(f, buf, off);
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(f, buf, off);
        match n {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// `path` without links, as far as it exists; what doesn't is only added. On Windows it stays as it is:
/// the resolved form there (`\\?\C:\…`) is one that many programs don't take.
pub fn real_path(path: &Path) -> PathBuf {
    if cfg!(windows) {
        return path.to_path_buf();
    }
    let real = |dir: &Path| {
        let rest = path.strip_prefix(dir).ok()?;
        let real = std::fs::canonicalize(dir).ok()?;
        Some(if rest.as_os_str().is_empty() {
            real
        } else {
            real.join(rest)
        })
    };
    path.ancestors()
        .find_map(real)
        .unwrap_or_else(|| path.to_path_buf())
}

/// `path`'s directory (`.` for a bare file name).
pub fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// A hidden sibling of `path`, unique to this process and call.
pub fn temp_sibling(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    parent_dir(path).join(format!(".{name}.{}-{n}.tmp", std::process::id()))
}

/// The name of what `name` was to become, if it is a [`temp_sibling`]'s: `.<name>.<pid>-<n>.tmp`. (Other
/// programs have hidden files that end in `.tmp` too.)
pub fn temp_sibling_of(name: &str) -> Option<&str> {
    let (of, unique) = name.strip_prefix('.')?.strip_suffix(".tmp")?.rsplit_once('.')?;
    let (pid, n) = unique.split_once('-')?;
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (!of.is_empty() && number(pid) && number(n)).then_some(of)
}

/// Whether a file name is a [`temp_sibling`]'s: a crashed writer's leftover.
pub fn is_temp_sibling(name: &str) -> bool {
    temp_sibling_of(name).is_some()
}

/// `f.sync_all()`, the one fsync every writer goes through. propel-core's Unix unit tests skip
/// the flush itself (the file is still opened, so its errors stay): no test can observe
/// durability, which takes a power cut, and on macOS, where `sync_all` is `F_FULLFSYNC`, the
/// flushes dominated the suite's time. Windows tests still flush, so a read-only handle (which
/// `FlushFileBuffers` refuses) fails there; every other build, `testkit` included, flushes.
#[allow(clippy::disallowed_methods, reason = "the one sanctioned sync_all")]
pub fn fsync(f: &File) -> std::io::Result<()> {
    if cfg!(all(test, unix)) {
        Ok(())
    } else {
        f.sync_all()
    }
}

/// fsyncs a directory, making the renames and creations inside it durable. On Windows (where a
/// directory can't be opened as a file) it only checks that `dir` exists: NTFS makes a rename
/// atomic, but flushes its log lazily, so a rename just done may be lost to a power cut there
/// (the file is then the old one, never a torn one).
pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    let r = File::open(dir).and_then(|f| fsync(&f));
    #[cfg(not(unix))]
    let r = std::fs::metadata(dir).and_then(|m| {
        if m.is_dir() {
            Ok(())
        } else {
            Err(std::io::Error::other("not a directory"))
        }
    });
    r.map_err(|e| PropelError::io("sync", dir, e))
}

/// fsyncs the file at `p`. Windows flushes only through a handle with write access, which a
/// read-only file (or a directory) refuses; Unix fsyncs through any handle.
pub fn sync_file(p: &Path) -> Result<()> {
    #[cfg(unix)]
    let f = File::open(p);
    #[cfg(not(unix))]
    let f = std::fs::OpenOptions::new().write(true).open(p);
    f.and_then(|f| fsync(&f))
        .map_err(|e| PropelError::io("sync", p, e))
}

/// Publishes the finished file `tmp` at `dst`: chmod `mode` (the umask may have narrowed it),
/// fsync, rename over `dst`, fsync `dst`'s directory. Once this returns, `dst` survives a crash
/// (on Unix; see [`sync_dir`] for Windows).
pub fn publish(tmp: &Path, dst: &Path, mode: u32) -> Result<()> {
    chmod(tmp, mode)?;
    sync_file(tmp)?;
    rename(tmp, dst)
        .map_err(|e| PropelError::Internal(format!("rename {} to {}: {e}", tmp.display(), dst.display())))?;
    sync_dir(parent_dir(dst))
}

/// `std::fs::rename`. On Windows a virus scanner or the indexer may hold a file just written for
/// a moment (a sharing violation, `PermissionDenied`): retried for up to a second there.
fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied && tries < 20 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            r => return r,
        }
    }
}

/// Removes whatever is at `p` (a file, a symlink — never followed — or a tree); absent is fine.
/// A Windows directory link (a junction, a directory symlink) is removed as the directory entry
/// it is, its target left alone.
pub fn remove_any(p: &Path) -> Result<()> {
    let r = match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
        #[cfg(windows)]
        Ok(m) if std::os::windows::fs::FileTypeExt::is_symlink_dir(&m.file_type()) => std::fs::remove_dir(p),
        Ok(_) => std::fs::remove_file(p),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    };
    r.map_err(|e| PropelError::io("remove", p, e))
}

/// Removes the file (or symlink) at `p`: whether it was there. Absent is fine; anything else
/// that keeps it (a directory, permissions) is the error.
pub fn remove_existing(p: &Path) -> Result<bool> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(PropelError::io("remove", p, e)),
    }
}

/// Removes a path ([`remove_any`]) when dropped, unless disarmed.
#[derive(Debug)]
pub struct RemoveOnDrop(pub Option<PathBuf>);

impl RemoveOnDrop {
    pub fn new(p: impl Into<PathBuf>) -> RemoveOnDrop {
        RemoveOnDrop(Some(p.into()))
    }

    /// Keeps the path.
    pub fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = remove_any(&p);
        }
    }
}

/// Fails when any existing component of `base/rel` (below `base`) is a symlink: a write there
/// would land wherever the link points.
pub fn check_no_symlinks(base: &Path, rel: &Path) -> Result<()> {
    let mut p = base.to_path_buf();
    for c in rel.components() {
        p.push(c);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(PropelError::Internal(format!(
                    "{} is a symlink; refusing to write through it",
                    p.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(PropelError::io("stat", &p, e)),
        }
    }
    Ok(())
}

/// How [`try_lock`] takes a lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockKind {
    Exclusive,
    Shared,
}

/// Creates `dir`, and what is missing above it, for this user alone (as Unix has it). One that is there
/// stays as it is.
pub fn create_private_dir(dir: &Path) -> Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir).map_err(|e| PropelError::io("mkdir", dir, e))
}

/// A locked file; dropping it releases the lock, at once. Closing the file alone would not: a
/// child another thread forks (any `Command`) holds a copy of the descriptor until its `exec`,
/// and an `flock` lasts until every copy is closed or one of them unlocks it.
#[derive(Debug)]
pub struct FileLock(File);

impl FileLock {
    /// Writes `text` into the file, in place of what is there: who finds it locked can read it.
    pub fn note(&mut self, text: &str) -> std::io::Result<()> {
        self.0.set_len(0)?;
        write_all_at(&self.0, text.as_bytes(), 0)
    }

    /// Whether the locked file is still the one at `path`: a lock on one that was removed since excludes
    /// nobody who comes later. (Always, where a file that is open can't be removed.)
    pub fn is_at(&self, path: &Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let id = |m: std::io::Result<std::fs::Metadata>| m.ok().map(|m| (m.dev(), m.ino()));
            id(self.0.metadata()).is_some_and(|own| id(std::fs::metadata(path)) == Some(own))
        }
        #[cfg(not(unix))]
        path.exists()
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Locks the open file `f` if it is free (`flock` on Unix, `LockFileEx` on Windows, through
/// std): `None` when another open file holds it.
pub fn try_lock(f: File, kind: LockKind) -> std::io::Result<Option<FileLock>> {
    use std::fs::TryLockError;
    let tried = match kind {
        LockKind::Exclusive => f.try_lock(),
        LockKind::Shared => f.try_lock_shared(),
    };
    match tried {
        Ok(()) => Ok(Some(FileLock(f))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// An exclusive lock on `path` (created with its parent), waited for until it is free.
pub fn lock_file(path: &Path) -> Result<FileLock> {
    lock_waiting(path, File::lock)
}

/// An exclusive lock on `path` (created with its parent) if it is free: `None` while another
/// open file holds it.
pub fn try_lock_file(path: &Path) -> Result<Option<FileLock>> {
    try_lock_path(path, LockKind::Exclusive)
}

/// How often [`lock_file_unless`] retries.
pub const LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// A [`try_lock_file`] retried every [`LOCK_POLL`] until it is taken (`Some`) or
/// `cancel` is set (`None`): a background job waiting for a lock a restore holds still stops
/// when it is cancelled, so whoever cancels it and joins it never waits on that restore.
pub fn lock_file_unless(path: &Path, cancel: &std::sync::atomic::AtomicBool) -> Result<Option<FileLock>> {
    lock_file_polled(path, LockKind::Exclusive, || {
        cancel.load(std::sync::atomic::Ordering::SeqCst)
    })
}

/// A lock of `kind` on `path`, retried every [`LOCK_POLL`] until it is taken (`Some`) or `stop`
/// says to give up (`None`): a thread that someone joins never waits on a lock unstoppably.
pub fn lock_file_polled(path: &Path, kind: LockKind, stop: impl Fn() -> bool) -> Result<Option<FileLock>> {
    loop {
        if stop() {
            return Ok(None);
        }
        if let Some(f) = try_lock_path(path, kind)? {
            return Ok(Some(f));
        }
        std::thread::sleep(LOCK_POLL);
    }
}

/// A shared [`lock_file`], waited for: any number of holders, none alongside an exclusive one.
pub fn lock_file_shared(path: &Path) -> Result<FileLock> {
    lock_waiting(path, File::lock_shared)
}

/// Opens (creating it, never truncating) the lock file at `path`, its directory created first.
/// The error is the open's, for a caller that maps its kind.
pub fn open_lock_file(path: &Path) -> Result<File, std::io::Error> {
    let open = || {
        std::fs::create_dir_all(parent_dir(path))?;
        File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
    };
    past_an_uninstall(open)
}

/// `make`s a directory, or a file in one. An uninstall that the caller waits for may remove the directory in
/// the middle of it. What that looks like differs: not found, or there already, and on a Mac even an invalid
/// argument. So whatever fails is tried again, for 10 ms.
pub fn past_an_uninstall<T, E>(make: impl Fn() -> Result<T, E>) -> Result<T, E> {
    for _ in 0..10 {
        match make() {
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(1)),
            made => return made,
        }
    }
    make()
}

fn try_lock_path(path: &Path, kind: LockKind) -> Result<Option<FileLock>> {
    let f = open_lock_file(path).map_err(|e| PropelError::io("open", path, e))?;
    try_lock(f, kind).map_err(|e| PropelError::io("lock", path, e))
}

fn lock_waiting(path: &Path, lock: fn(&File) -> std::io::Result<()>) -> Result<FileLock> {
    let f = open_lock_file(path).map_err(|e| PropelError::io("open", path, e))?;
    lock(&f).map_err(|e| PropelError::io("lock", path, e))?;
    Ok(FileLock(f))
}

fn json(v: &impl serde::Serialize) -> Result<Vec<u8>> {
    let mut b = serde_json::to_vec_pretty(v).map_err(PropelError::internal)?;
    b.push(b'\n');
    Ok(b)
}

/// [`write_atomic`] of `v` as pretty JSON with a trailing newline.
pub fn write_json(path: &Path, v: &impl serde::Serialize, mode: u32) -> Result<()> {
    write_atomic(path, &json(v)?, mode)
}

/// [`write_json`] of what a restart of the machine voids: nothing is flushed, so after a power cut the
/// file may be empty or torn. (On Linux it is in a tmpfs. On a Mac's disk a flush takes 3 ms, and a
/// server's start would wait for 16 of them.)
pub fn write_json_volatile(path: &Path, v: &impl serde::Serialize, mode: u32) -> Result<()> {
    write_beside(path, &json(v)?, mode, |tmp| {
        chmod(tmp, mode)?;
        rename(tmp, path).map_err(|e| PropelError::io("write", path, e))
    })
}

/// Publishes `bytes` at `path` with `mode`: written to a temp sibling, fsynced, renamed over
/// `path`, then the directory fsynced. Readers see the old file or the new one, never a torn
/// one, and the new one survives a crash once this returns.
pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    write_beside(path, bytes, mode, |tmp| publish(tmp, path, mode))
}

/// Writes `bytes` to a new [`temp_sibling`] of `path`, which `put` moves there; nothing is left of it if
/// that fails.
fn write_beside(path: &Path, bytes: &[u8], mode: u32, put: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let dir = parent_dir(path);
    std::fs::create_dir_all(dir).map_err(|e| PropelError::io("mkdir", dir, e))?;
    let tmp = temp_sibling(path);
    let result = (|| {
        let mut f = create_new_with_mode(mode).open(&tmp)?;
        // Windows: a private file is its owner's before its bytes are in it (Unix creates it
        // with the mode).
        if cfg!(windows) && is_private(mode) {
            owner_only(&tmp)?;
        }
        f.write_all(bytes)
    })();
    let guard = RemoveOnDrop::new(&tmp);
    result.map_err(|e| PropelError::io("write", path, e))?;
    put(&tmp)?;
    guard.disarm();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_real_path_has_no_links_as_far_as_it_exists() {
        let d = tempfile::tempdir().unwrap();
        let top = d.path().canonicalize().unwrap();
        std::fs::create_dir(top.join("real")).unwrap();
        std::os::unix::fs::symlink("real", top.join("link")).unwrap();
        assert_eq!(real_path(&top.join("link")), top.join("real"));
        // What a first setup is about to make, through the link too.
        assert_eq!(real_path(&top.join("link/a/b")), top.join("real/a/b"));
        assert_eq!(real_path(&top.join("real")), top.join("real"));
        assert_eq!(real_path(Path::new("/")), Path::new("/"));
        assert_eq!(real_path(Path::new("not/there")), Path::new("not/there"));
    }

    #[test]
    fn a_volatile_record_is_whole_for_who_reads_it() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sub/state.json");
        for v in [1, 2] {
            write_json_volatile(&p, &v, 0o600).unwrap();
            assert_eq!(std::fs::read_to_string(&p).unwrap(), format!("{v}\n"));
        }
        if cfg!(unix) {
            assert_eq!(mode_of(&std::fs::metadata(&p).unwrap()) & 0o777, 0o600);
        }
        std::fs::create_dir(d.path().join("dir")).unwrap();
        std::fs::write(d.path().join("dir/f"), "").unwrap();
        assert!(write_json_volatile(&d.path().join("dir"), &1, 0o600).is_err());
        assert_eq!(
            std::fs::read_dir(d.path()).unwrap().count(),
            2,
            "nothing is left of it"
        );
    }

    #[test]
    fn a_private_directory_is_its_owners() {
        let d = tempfile::tempdir().unwrap();
        create_private_dir(&d.path().join("a/b")).unwrap();
        create_private_dir(&d.path().join("a/b")).unwrap();
        if cfg!(unix) {
            for dir in ["a", "a/b"] {
                assert_eq!(
                    mode_of(&std::fs::metadata(d.path().join(dir)).unwrap()) & 0o777,
                    0o700
                );
            }
        }
        std::fs::write(d.path().join("f"), "").unwrap();
        assert!(create_private_dir(&d.path().join("f/b")).is_err());
    }

    #[test]
    fn write_atomic_publishes_with_the_mode_and_leaves_no_temp() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sub/f.json");
        write_atomic(&p, b"one", 0o640).unwrap();
        write_atomic(&p, b"two", 0o644).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        let mode = mode_of(&std::fs::metadata(&p).unwrap());
        assert_eq!(mode & 0o777, 0o644);
        let names: Vec<_> = std::fs::read_dir(d.path().join("sub"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["f.json"]);
    }

    #[test]
    fn a_failed_write_names_the_target_and_cleans_up() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("dir");
        std::fs::create_dir(&p).unwrap();
        std::fs::write(p.join("x"), b"").unwrap();
        // Renaming a file over a non-empty directory fails after the temp file exists.
        let e = write_atomic(&p, b"x", 0o644).unwrap_err();
        assert!(e.to_string().contains(&format!("to {}", p.display())), "{e}");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
        assert!(chmod(&d.path().join("missing"), 0o644).is_err());
    }

    #[test]
    fn private_modes_are_owner_only_files() {
        assert!(is_private(0o600) && is_private(0o400) && !is_private(0o640) && !is_private(0o644));
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("token");
        // Written, then replaced (a re-mirrored token): the owner reads and replaces its own
        // owner-only file.
        write_atomic(&p, b"one", 0o600).unwrap();
        write_atomic(&p, b"two", 0o600).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        #[cfg(unix)]
        assert_eq!(mode_of(&std::fs::metadata(&p).unwrap()) & 0o777, 0o600);
        #[cfg(windows)]
        assert_eq!(dacl_of(&p), OWNER_ONLY_SDDL);
        owner_only(&p).unwrap();
        assert!(owner_only(&d.path().join("missing")).is_err());
        // A directory keeps what it inherits.
        chmod(d.path(), 0o700).unwrap();
    }

    /// The DACL of `p` as SDDL.
    #[cfg(windows)]
    fn dacl_of(p: &Path) -> String {
        use std::ffi::c_void;
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn GetFileSecurityW(
                file: *const u16,
                info: u32,
                sd: *mut c_void,
                len: u32,
                needed: *mut u32,
            ) -> i32;
            fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd: *const c_void,
                revision: u32,
                info: u32,
                out: *mut *mut u16,
                len: *mut u32,
            ) -> i32;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LocalFree(mem: *mut c_void) -> *mut c_void;
        }
        const DACL: u32 = 0x4;
        let path: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
        let mut buf = vec![0u8; 4096];
        let mut needed = 0;
        let mut out = std::ptr::null_mut();
        let mut len = 0;
        // SAFETY: the buffers outlive the calls; `out` is freed once.
        unsafe {
            assert_ne!(
                GetFileSecurityW(path.as_ptr(), DACL, buf.as_mut_ptr().cast(), 4096, &mut needed),
                0
            );
            assert_ne!(
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    buf.as_ptr().cast(),
                    1,
                    DACL,
                    &mut out,
                    &mut len
                ),
                0
            );
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(out, len as usize));
            LocalFree(out.cast());
            s.trim_end_matches('\0').to_owned()
        }
    }

    /// A junction (what a user makes to move `%LOCALAPPDATA%\propel\wsl` to another drive) is
    /// removed as a link: its target and the files in it stay.
    #[cfg(windows)]
    #[test]
    fn a_junction_is_removed_not_followed() {
        let d = tempfile::tempdir().unwrap();
        let (target, link) = (d.path().join("target"), d.path().join("link"));
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), b"k").unwrap();
        let st = std::process::Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap();
        assert!(st.status.success(), "{st:?}");
        remove_any(&link).unwrap();
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert_eq!(std::fs::read(target.join("keep")).unwrap(), b"k");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_ancestors_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path();
        std::fs::create_dir(base.join("plugins")).unwrap();
        check_no_symlinks(base, Path::new("plugins/a/b.jar")).unwrap();
        std::os::unix::fs::symlink("/tmp", base.join("world")).unwrap();
        let e = check_no_symlinks(base, Path::new("world/level.dat")).unwrap_err();
        assert!(e.to_string().contains("is a symlink"), "{e}");
        std::os::unix::fs::symlink("/etc/passwd", base.join("plugins/x.jar")).unwrap();
        assert!(check_no_symlinks(base, Path::new("plugins/x.jar")).is_err());
    }

    #[test]
    fn remove_existing_says_whether_it_was_there() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, "x").unwrap();
        assert!(remove_existing(&f).unwrap());
        assert!(!f.exists());
        assert!(!remove_existing(&f).unwrap(), "absent is fine");
        // A directory is no file to remove: the error, with it kept.
        let e = remove_existing(d.path()).unwrap_err();
        assert!(e.to_string().contains("remove"), "{e}");
        assert!(d.path().exists());
    }

    /// (On Windows the remover's own handle can keep others out of the directory.)
    #[cfg(unix)]
    #[test]
    fn a_lock_file_opens_while_its_directory_is_removed() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("run");
        let lock = dir.join("lock");
        let (go, rounds) = std::sync::mpsc::sync_channel(0);
        std::thread::scope(|t| {
            // Once a round, often as soon as it is made: before the file is in it.
            let dir = &dir;
            t.spawn(move || {
                for () in rounds {
                    while std::fs::remove_dir(dir).is_err() {}
                }
            });
            for _ in 0..200 {
                go.send(()).unwrap();
                open_lock_file(&lock).unwrap();
                std::fs::remove_file(&lock).unwrap();
            }
            drop(go);
        });
    }

    #[test]
    fn lock_file_is_exclusive_across_handles() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("locks/a.lock");
        let held = try_lock_file(&p).unwrap().expect("free");
        assert!(try_lock_file(&p).unwrap().is_none(), "flock is per open file");
        drop(held);
        drop(lock_file(&p).unwrap());
        std::fs::create_dir(d.path().join("dir.lock")).unwrap();
        assert!(try_lock_file(&d.path().join("dir.lock")).is_err());
    }

    #[test]
    fn publish_remove_any_and_the_drop_guard() {
        let d = tempfile::tempdir().unwrap();
        let (tmp, dst) = (d.path().join(".x.tmp"), d.path().join("sub/x"));
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::fs::write(&tmp, b"v").unwrap();
        publish(&tmp, &dst, 0o444).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"v");
        #[cfg(unix)]
        assert_eq!(mode_of(&std::fs::metadata(&dst).unwrap()) & 0o777, 0o444);
        assert!(!tmp.exists());
        assert!(publish(&tmp, &dst, 0o444).is_err(), "a missing temp file");
        // remove_any: a file, a tree, a symlink (its target survives), and nothing at all.
        let tree = d.path().join("t");
        std::fs::create_dir_all(tree.join("a/b")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&dst, d.path().join("l")).unwrap();
        #[cfg(not(unix))]
        std::fs::write(d.path().join("l"), b"").unwrap();
        for p in [tree.clone(), d.path().join("l"), d.path().join("missing")] {
            remove_any(&p).unwrap();
            assert!(std::fs::symlink_metadata(&p).is_err());
        }
        assert!(dst.exists(), "a symlink is removed, not followed");
        drop(RemoveOnDrop::new(&dst));
        assert!(!dst.exists());
        std::fs::write(&dst, b"").unwrap();
        RemoveOnDrop::new(&dst).disarm();
        assert!(dst.exists());
        assert!(sync_dir(&d.path().join("missing")).is_err());
        write_json(&d.path().join("j.json"), &serde_json::json!({"a": 1}), 0o644).unwrap();
        assert_eq!(
            std::fs::read_to_string(d.path().join("j.json")).unwrap(),
            "{\n  \"a\": 1\n}\n"
        );
    }

    #[test]
    fn positioned_io_modes_and_shared_locks() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        let f = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&p)
            .unwrap();
        write_all_at(&f, b"world", 6).unwrap();
        write_all_at(&f, b"hello ", 0).unwrap();
        let mut b = [0u8; 5];
        read_exact_at(&f, &mut b, 6).unwrap();
        assert_eq!(&b, b"world");
        assert_eq!(
            read_exact_at(&f, &mut [0u8; 4], 9).unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        assert!(write_all_at(&f, b"", 0).is_ok() && read_exact_at(&f, &mut [], 99).is_ok());
        assert_eq!(mode_of(&std::fs::metadata(d.path()).unwrap()) & 0o111, 0o111);
        let o = create_new_with_mode(0o600);
        assert!(o.open(&p).is_err(), "create_new refuses an existing file");
        o.open(d.path().join("g")).unwrap();
        // Shared locks coexist; an exclusive one waits for both to go.
        let l = d.path().join("s.lock");
        let (a, b) = (lock_file_shared(&l).unwrap(), lock_file_shared(&l).unwrap());
        assert!(try_lock_file(&l).unwrap().is_none());
        let other = |kind| try_lock(File::open(&l).unwrap(), kind).unwrap();
        assert!(other(LockKind::Exclusive).is_none());
        let c = other(LockKind::Shared).unwrap();
        // What a child forked meanwhile holds until its exec: a copy of each descriptor.
        let copies = [&a, &b, &c].map(|l| l.0.try_clone().unwrap());
        drop((a, b, c));
        // Free at once all the same.
        let alone = try_lock_file(&l).unwrap().expect("released on drop");
        let copy = alone.0.try_clone().unwrap();
        drop(alone);
        assert!(try_lock_file(&l).unwrap().is_some());
        drop((copies, copy));
        #[cfg(not(unix))]
        assert!(sync_dir(&p).is_err(), "a file is not a directory");
    }

    #[test]
    fn temp_siblings_are_unique_and_hidden() {
        let a = temp_sibling(Path::new("/x/y.toml"));
        let b = temp_sibling(Path::new("/x/y.toml"));
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(Path::new("/x")));
        assert!(a.file_name().unwrap().to_str().unwrap().starts_with(".y.toml."));
        assert!(is_temp_sibling(a.file_name().unwrap().to_str().unwrap()));
        assert_eq!(
            temp_sibling_of(a.file_name().unwrap().to_str().unwrap()),
            Some("y.toml")
        );
        for other in [
            "y.toml",
            ".hidden",
            ".cache.tmp",
            ".x.1.tmp",
            ".x.a-1.tmp",
            "..1-0.tmp",
            ".1-0.tmp",
        ] {
            assert!(!is_temp_sibling(other), "{other}");
        }
        assert_eq!(parent_dir(Path::new("f")), Path::new("."));
    }
}
