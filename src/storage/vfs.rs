//! Directory-shaped storage.
//!
//! One value holds the database file and its siblings. Paths are relative.
//! `sync` publishes bytes. `sync_dir` publishes create, unlink, and truncate,
//! so a crash can sit between those two steps.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::ErrorKind as IoKind;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use std::os::unix::fs::{FileExt, OpenOptionsExt};

use crate::error::{Error, ErrorKind, Result};

const O_NOFOLLOW: i32 = 0x20000;
const FILE_MODE: u32 = 0o600;
/// A torn write keeps this many bytes of the last `write_at`.
const TEAR_PREFIX: usize = 512;
/// Distinguishes sort runs created by this process.
static SORT_RUN_SEQ: AtomicU64 = AtomicU64::new(0);

/// `{db}-tmp-{pid}-{seq}`. A read-write open deletes orphans with this prefix.
pub(crate) fn sort_run_path(db: &Path) -> PathBuf {
    let seq = SORT_RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = db
        .file_name()
        .unwrap_or(std::ffi::OsStr::new("rels"))
        .to_os_string();
    name.push(format!("-tmp-{}-{seq}", std::process::id()));
    db.with_file_name(name)
}

/// Append to an existing file. `O_NOFOLLOW`, and the name is not created.
pub(crate) fn open_append(path: &Path) -> Result<std::fs::File> {
    OpenOptions::new()
        .append(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)
        .map_err(Into::into)
}

/// Create `path` exclusively. Mode `0o600` and `O_NOFOLLOW`, same as a database file.
pub(crate) fn create_exclusive(path: &Path) -> Result<std::fs::File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .custom_flags(O_NOFOLLOW)
        .open(path)
        .map_err(Into::into)
}

/// Crash seam used by `FileStorage` and [`SimDisk`].
pub trait Storage {
    /// Read exactly `buf.len()` bytes. A short read is an I/O error.
    fn read_at(&mut self, path: &Path, buf: &mut [u8], offset: u64) -> Result<()>;
    /// Write every byte. The file must already exist.
    fn write_at(&mut self, path: &Path, buf: &[u8], offset: u64) -> Result<()>;
    /// Make this file's bytes durable. Directory operations stay pending.
    fn sync(&mut self, path: &Path) -> Result<()>;
    /// Make create, unlink, and truncate durable.
    fn sync_dir(&mut self) -> Result<()>;
    /// Create an empty file. Existing names fail.
    fn create(&mut self, path: &Path) -> Result<()>;
    /// Remove a name. Bytes stay until `sync_dir`.
    fn unlink(&mut self, path: &Path) -> Result<()>;
    /// Visible length.
    fn len(&self, path: &Path) -> Result<u64>;
    /// Change the visible length. The durable length waits for `sync_dir`.
    fn truncate(&mut self, path: &Path, len: u64) -> Result<()>;
}

/// A real directory. Opens use `O_NOFOLLOW` and mode `0o600`.
#[derive(Debug)]
pub struct FileStorage {
    root: PathBuf,
}

impl FileStorage {
    /// `root` must already be a directory.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        if !root.is_dir() {
            return Err(io(IoKind::NotADirectory, "storage root is not a directory"));
        }
        Ok(Self { root })
    }

    fn full(&self, path: &Path) -> Result<PathBuf> {
        Ok(self.root.join(normalize(path)?))
    }
}

impl Storage for FileStorage {
    fn read_at(&mut self, path: &Path, buf: &mut [u8], offset: u64) -> Result<()> {
        let file = open_no_follow(&self.full(path)?, false)?;
        read_exact_at(&file, buf, offset)
    }

    fn write_at(&mut self, path: &Path, buf: &[u8], offset: u64) -> Result<()> {
        let file = open_no_follow(&self.full(path)?, true)?;
        write_all_at(&file, buf, offset)
    }

    fn sync(&mut self, path: &Path) -> Result<()> {
        let file = open_no_follow(&self.full(path)?, true)?;
        file.sync_data()?;
        Ok(())
    }

    fn sync_dir(&mut self) -> Result<()> {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW)
            .open(&self.root)?;
        dir.sync_data()?;
        Ok(())
    }

    fn create(&mut self, path: &Path) -> Result<()> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .custom_flags(O_NOFOLLOW)
            .open(self.full(path)?)?;
        Ok(())
    }

    fn unlink(&mut self, path: &Path) -> Result<()> {
        std::fs::remove_file(self.full(path)?)?;
        Ok(())
    }

    fn len(&self, path: &Path) -> Result<u64> {
        let full = self.full(path)?;
        let meta = std::fs::symlink_metadata(&full)?;
        if meta.file_type().is_symlink() {
            return Err(io(IoKind::InvalidInput, "storage path is a symlink"));
        }
        Ok(meta.len())
    }

    fn truncate(&mut self, path: &Path, len: u64) -> Result<()> {
        let file = open_no_follow(&self.full(path)?, true)?;
        file.set_len(len)?;
        Ok(())
    }
}

/// In-memory directory with a durable image and a volatile image.
#[derive(Debug)]
pub struct SimDisk {
    files: BTreeMap<PathBuf, SimFile>,
    pending: Vec<PathBuf>,
    tear_writes: bool,
    /// When set, only this path tears. `None` tears every path.
    tear_only: Option<PathBuf>,
    last_write: Option<WriteSpan>,
    /// Successful and failed `sync` calls since the counter was armed.
    syncs_done: u32,
    /// First sync index that fails. `None` disables the fault.
    fail_at: Option<u32>,
    /// How many syncs still fail once `fail_at` is reached.
    fail_left: u32,
}

#[derive(Clone, Debug, Default)]
struct SimFile {
    volatile: Vec<u8>,
    durable: Vec<u8>,
    visible: bool,
    durable_visible: bool,
    /// Bytes from the last `sync` in this visible life.
    synced: Option<Vec<u8>>,
    /// Set when `create` replaced the durable bytes and no later `sync` ran.
    content_reset: bool,
    /// Latest `truncate`, if one is waiting for `sync_dir`.
    truncated_to: Option<u64>,
}

#[derive(Clone, Debug)]
struct WriteSpan {
    path: PathBuf,
    offset: u64,
    len: usize,
}

impl SimDisk {
    /// An empty directory. Nothing is durable yet.
    pub fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            pending: Vec::new(),
            tear_writes: false,
            tear_only: None,
            last_write: None,
            syncs_done: 0,
            fail_at: None,
            fail_left: 0,
        }
    }

    /// When set, `sync` keeps only the first 512 bytes of the last write.
    pub fn set_tear_writes(&mut self, enabled: bool) {
        self.tear_writes = enabled;
        if !enabled {
            self.tear_only = None;
        }
    }

    /// Tear only `path`. Other files sync in full.
    pub fn set_tear_only(&mut self, path: &Path) -> Result<()> {
        self.tear_only = Some(normalize(path)?);
        self.tear_writes = true;
        Ok(())
    }

    /// Fail exactly one `sync`, the one at zero-based index `n`.
    pub fn fail_after_syncs(&mut self, n: u32) {
        self.syncs_done = 0;
        self.fail_at = Some(n);
        self.fail_left = 1;
    }

    /// Fail `count` syncs starting at zero-based index `n`.
    pub fn fail_syncs_after(&mut self, n: u32, count: u32) {
        self.syncs_done = 0;
        self.fail_at = Some(n);
        self.fail_left = count;
    }

    /// Drop volatile bytes and metadata that `sync_dir` has not published.
    pub fn crash(&mut self) {
        self.pending.clear();
        self.last_write = None;
        for file in self.files.values_mut() {
            file.volatile = file.durable.clone();
            file.visible = file.durable_visible;
            file.synced = None;
            file.content_reset = false;
            file.truncated_to = None;
        }
    }

    fn mark_pending(&mut self, path: PathBuf) {
        if !self.pending.iter().any(|pending| pending == &path) {
            self.pending.push(path);
        }
    }
}

impl Storage for SimDisk {
    fn read_at(&mut self, path: &Path, buf: &mut [u8], offset: u64) -> Result<()> {
        let path = normalize(path)?;
        let file = live(&self.files, &path)?;
        copy_out(&file.volatile, buf, offset)
    }

    fn write_at(&mut self, path: &Path, buf: &[u8], offset: u64) -> Result<()> {
        let path = normalize(path)?;
        let end = end_offset(offset, buf.len())?;
        let file = live_mut(&mut self.files, &path)?;
        if file.volatile.len() < end {
            file.volatile.resize(end, 0);
        }
        let start = usize::try_from(offset)
            .map_err(|_| io(IoKind::InvalidInput, "write offset is too large"))?;
        file.volatile[start..end].copy_from_slice(buf);
        self.last_write = Some(WriteSpan {
            path,
            offset,
            len: buf.len(),
        });
        Ok(())
    }

    fn sync(&mut self, path: &Path) -> Result<()> {
        let path = normalize(path)?;
        if !self.files.get(&path).is_some_and(|file| file.visible) {
            return Err(missing(&path));
        }
        let index = self.syncs_done;
        self.syncs_done = self.syncs_done.saturating_add(1);
        if self.fail_left > 0 && self.fail_at.is_some_and(|at| index >= at) {
            self.fail_left -= 1;
            return Err(io(IoKind::Other, "simulated sync failure"));
        }
        let image = {
            let file = self.files.get(&path).ok_or_else(|| missing(&path))?;
            synced_image(
                &file.durable,
                &file.volatile,
                self.tear_writes,
                self.tear_only.as_deref(),
                self.last_write.as_ref(),
                &path,
            )?
        };
        let file = live_mut(&mut self.files, &path)?;
        let publish_now = file.durable_visible
            && file.truncated_to.is_none()
            && !file.content_reset
            && !self.pending.iter().any(|pending| pending == &path);
        file.synced = Some(image.clone());
        file.content_reset = false;
        if publish_now {
            file.durable = image;
        }
        if self
            .last_write
            .as_ref()
            .is_some_and(|span| span.path == path)
        {
            self.last_write = None;
        }
        Ok(())
    }

    fn sync_dir(&mut self) -> Result<()> {
        self.pending.clear();
        for file in self.files.values_mut() {
            if !file.visible {
                file.durable_visible = false;
                file.durable.clear();
                file.synced = None;
                file.content_reset = false;
                file.truncated_to = None;
                continue;
            }
            let was_durable = file.durable_visible;
            file.durable_visible = true;
            file.durable = committed_bytes(file, was_durable)?;
            file.synced = None;
            file.content_reset = false;
            file.truncated_to = None;
        }
        Ok(())
    }

    fn create(&mut self, path: &Path) -> Result<()> {
        let path = normalize(path)?;
        if self.files.get(&path).is_some_and(|file| file.visible) {
            return Err(io(
                IoKind::AlreadyExists,
                format!("`{}` already exists", path.display()),
            ));
        }
        let file = self.files.entry(path.clone()).or_default();
        file.visible = true;
        file.volatile.clear();
        file.synced = None;
        file.content_reset = true;
        file.truncated_to = None;
        self.mark_pending(path);
        Ok(())
    }

    fn unlink(&mut self, path: &Path) -> Result<()> {
        let path = normalize(path)?;
        let file = live_mut(&mut self.files, &path)?;
        file.visible = false;
        self.mark_pending(path);
        Ok(())
    }

    fn len(&self, path: &Path) -> Result<u64> {
        let path = normalize(path)?;
        let file = live(&self.files, &path)?;
        u64::try_from(file.volatile.len())
            .map_err(|_| io(IoKind::InvalidInput, "file is too large"))
    }

    fn truncate(&mut self, path: &Path, len: u64) -> Result<()> {
        let path = normalize(path)?;
        let end =
            usize::try_from(len).map_err(|_| io(IoKind::InvalidInput, "truncate is too large"))?;
        let file = live_mut(&mut self.files, &path)?;
        file.volatile.resize(end, 0);
        file.truncated_to = Some(len);
        self.mark_pending(path);
        Ok(())
    }
}

fn committed_bytes(file: &SimFile, was_durable: bool) -> Result<Vec<u8>> {
    let mut image = if let Some(synced) = &file.synced {
        synced.clone()
    } else if file.content_reset || !was_durable {
        Vec::new()
    } else {
        file.durable.clone()
    };
    if let Some(len) = file.truncated_to {
        let len =
            usize::try_from(len).map_err(|_| io(IoKind::InvalidInput, "truncate is too large"))?;
        image.resize(len, 0);
    }
    Ok(image)
}

fn synced_image(
    previous: &[u8],
    volatile: &[u8],
    tear: bool,
    tear_only: Option<&Path>,
    last: Option<&WriteSpan>,
    path: &Path,
) -> Result<Vec<u8>> {
    let Some(span) = last else {
        return Ok(volatile.to_vec());
    };
    let tear_this = tear && tear_only.is_none_or(|only| only == path);
    if !tear_this || span.path != path {
        return Ok(volatile.to_vec());
    }
    tear_last_write(previous, volatile, span)
}

fn tear_last_write(previous: &[u8], volatile: &[u8], span: &WriteSpan) -> Result<Vec<u8>> {
    let start = usize::try_from(span.offset)
        .map_err(|_| io(IoKind::InvalidInput, "write offset is too large"))?;
    let prefix = span.len.min(TEAR_PREFIX);
    let written_end = start.saturating_add(span.len);
    let kept_end = start.saturating_add(prefix);
    let mut out = previous.to_vec();
    if out.len() < kept_end {
        out.resize(kept_end, 0);
    }
    if start < volatile.len() {
        let copy_end = kept_end.min(volatile.len());
        out[start..copy_end].copy_from_slice(&volatile[start..copy_end]);
    }
    if written_end > previous.len() && kept_end >= previous.len() {
        out.truncate(kept_end);
    }
    Ok(out)
}

fn copy_out(bytes: &[u8], buf: &mut [u8], offset: u64) -> Result<()> {
    let end = end_offset(offset, buf.len())?;
    if end > bytes.len() {
        return Err(io(IoKind::UnexpectedEof, "short read"));
    }
    let start = usize::try_from(offset)
        .map_err(|_| io(IoKind::InvalidInput, "read offset is too large"))?;
    buf.copy_from_slice(&bytes[start..end]);
    Ok(())
}

fn end_offset(offset: u64, len: usize) -> Result<usize> {
    let len = u64::try_from(len).map_err(|_| io(IoKind::InvalidInput, "transfer is too large"))?;
    let end = offset
        .checked_add(len)
        .ok_or_else(|| io(IoKind::InvalidInput, "transfer is too large"))?;
    usize::try_from(end).map_err(|_| io(IoKind::InvalidInput, "transfer is too large"))
}

fn live<'a>(files: &'a BTreeMap<PathBuf, SimFile>, path: &Path) -> Result<&'a SimFile> {
    match files.get(path) {
        Some(file) if file.visible => Ok(file),
        _ => Err(missing(path)),
    }
}

fn live_mut<'a>(files: &'a mut BTreeMap<PathBuf, SimFile>, path: &Path) -> Result<&'a mut SimFile> {
    match files.get_mut(path) {
        Some(file) if file.visible => Ok(file),
        _ => Err(missing(path)),
    }
}

fn normalize(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(io(IoKind::InvalidInput, "storage path is empty"));
    }
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => relative.push(name),
            _ => {
                return Err(io(
                    IoKind::InvalidInput,
                    "storage path must stay inside the root",
                ));
            }
        }
    }
    Ok(relative)
}

fn open_no_follow(path: &Path, write: bool) -> Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.read(true).custom_flags(O_NOFOLLOW);
    if write {
        options.write(true);
    }
    Ok(options.open(path)?)
}

fn read_exact_at(file: &std::fs::File, mut buf: &mut [u8], mut offset: u64) -> Result<()> {
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => return Err(io(IoKind::UnexpectedEof, "short read")),
            Ok(n) => {
                buf = &mut buf[n..];
                offset = advance(offset, n)?;
            }
            Err(err) if err.kind() == IoKind::Interrupted => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn write_all_at(file: &std::fs::File, mut buf: &[u8], mut offset: u64) -> Result<()> {
    while !buf.is_empty() {
        match file.write_at(buf, offset) {
            Ok(0) => return Err(io(IoKind::WriteZero, "short write")),
            Ok(n) => {
                buf = &buf[n..];
                offset = advance(offset, n)?;
            }
            Err(err) if err.kind() == IoKind::Interrupted => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn advance(offset: u64, n: usize) -> Result<u64> {
    let n = u64::try_from(n).map_err(|_| io(IoKind::InvalidInput, "transfer is too large"))?;
    offset
        .checked_add(n)
        .ok_or_else(|| io(IoKind::InvalidInput, "transfer is too large"))
}

fn missing(path: &Path) -> Error {
    io(
        IoKind::NotFound,
        format!("`{}` is not in the storage", path.display()),
    )
}

fn io(kind: IoKind, message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io { kind }, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;
    use crate::storage::page::{Page0, verify};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rels-vfs-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unsynced_bytes_disappear_and_an_unsynced_unlink_comes_back() {
        let mut disk = SimDisk::new();
        disk.create(Path::new("db")).expect("create");
        disk.sync_dir().expect("dir");
        disk.write_at(Path::new("db"), b"hello", 0).expect("write");
        disk.crash();
        assert_eq!(disk.len(Path::new("db")).expect("len"), 0);

        disk.write_at(Path::new("db"), b"hello", 0).expect("write");
        disk.sync(Path::new("db")).expect("sync");
        disk.crash();
        let mut buf = [0; 5];
        disk.read_at(Path::new("db"), &mut buf, 0).expect("read");
        assert_eq!(&buf, b"hello");

        disk.unlink(Path::new("db")).expect("unlink");
        assert!(matches!(
            disk.len(Path::new("db")).expect_err("gone").kind,
            ErrorKind::Io {
                kind: IoKind::NotFound
            }
        ));
        disk.crash();
        disk.read_at(Path::new("db"), &mut buf, 0)
            .expect("restored");
        assert_eq!(&buf, b"hello");

        disk.unlink(Path::new("db")).expect("unlink");
        disk.sync_dir().expect("dir");
        disk.crash();
        assert!(disk.len(Path::new("db")).is_err());
    }

    #[test]
    fn truncate_waits_for_the_directory_sync() {
        let mut disk = SimDisk::new();
        disk.create(Path::new("wal")).expect("create");
        disk.sync_dir().expect("dir");
        disk.write_at(Path::new("wal"), &[1, 2, 3, 4], 0)
            .expect("write");
        disk.sync(Path::new("wal")).expect("sync");
        disk.truncate(Path::new("wal"), 0).expect("truncate");
        assert_eq!(disk.len(Path::new("wal")).expect("visible"), 0);
        disk.crash();
        assert_eq!(disk.len(Path::new("wal")).expect("durable"), 4);
        disk.truncate(Path::new("wal"), 0).expect("truncate");
        disk.sync_dir().expect("dir");
        disk.crash();
        assert_eq!(disk.len(Path::new("wal")).expect("durable"), 0);
    }

    #[test]
    fn a_torn_sync_keeps_a_512_byte_prefix_of_the_last_write() {
        let mut disk = SimDisk::new();
        disk.create(Path::new("db")).expect("create");
        disk.sync_dir().expect("dir");
        let first = Page0::fresh(4096).expect("fresh").encode().expect("encode");
        disk.write_at(Path::new("db"), &first, 0).expect("write");
        disk.sync(Path::new("db")).expect("sync");
        let mut second = Page0::fresh(4096).expect("fresh");
        second.user_version = 99;
        second.wal_salt = 7;
        let second = second.encode().expect("encode");
        disk.set_tear_writes(true);
        disk.write_at(Path::new("db"), &second, 0).expect("write");
        disk.sync(Path::new("db")).expect("sync");
        disk.crash();
        let mut got = vec![0; 4096];
        disk.read_at(Path::new("db"), &mut got, 0).expect("read");
        assert_eq!(&got[..TEAR_PREFIX], &second[..TEAR_PREFIX]);
        assert_eq!(&got[TEAR_PREFIX..], &first[TEAR_PREFIX..]);
        assert!(verify(0, &got).is_err());
    }

    #[test]
    fn a_failed_sync_does_not_publish() {
        let mut disk = SimDisk::new();
        disk.create(Path::new("db")).expect("create");
        disk.sync_dir().expect("dir");
        disk.fail_after_syncs(0);
        disk.write_at(Path::new("db"), b"abc", 0).expect("write");
        assert!(disk.sync(Path::new("db")).is_err());
        disk.crash();
        assert_eq!(disk.len(Path::new("db")).expect("len"), 0);
    }

    #[test]
    fn tear_only_spares_the_other_file() {
        let mut disk = SimDisk::new();
        disk.create(Path::new("db")).expect("create");
        disk.create(Path::new("wal")).expect("create");
        disk.sync_dir().expect("dir");
        let first = vec![1u8; 4096];
        disk.write_at(Path::new("db"), &first, 0).expect("db");
        disk.write_at(Path::new("wal"), &first, 0).expect("wal");
        disk.sync(Path::new("db")).expect("sync db");
        disk.sync(Path::new("wal")).expect("sync wal");
        disk.set_tear_only(Path::new("db")).expect("tear");
        let second = vec![2u8; 4096];
        disk.write_at(Path::new("wal"), &second, 0).expect("wal");
        disk.sync(Path::new("wal")).expect("sync wal");
        disk.write_at(Path::new("db"), &second, 0).expect("db");
        disk.sync(Path::new("db")).expect("sync db");
        disk.crash();
        let mut wal = vec![0; 4096];
        disk.read_at(Path::new("wal"), &mut wal, 0)
            .expect("read wal");
        assert_eq!(wal, second);
        let mut db = vec![0; 4096];
        disk.read_at(Path::new("db"), &mut db, 0).expect("read db");
        assert_eq!(&db[..TEAR_PREFIX], &second[..TEAR_PREFIX]);
        assert_eq!(&db[TEAR_PREFIX..], &first[TEAR_PREFIX..]);
    }

    #[test]
    fn file_storage_roundtrips_a_page_under_the_temp_directory() {
        let dir = TempDir::new();
        let mut files = FileStorage::open(&dir.0).expect("open");
        let page = Page0::fresh(4096).expect("fresh").encode().expect("encode");
        files.create(Path::new("db")).expect("create");
        files.write_at(Path::new("db"), &page, 0).expect("write");
        files.sync(Path::new("db")).expect("sync");
        files.sync_dir().expect("dir");
        let mut got = vec![0; 4096];
        files.read_at(Path::new("db"), &mut got, 0).expect("read");
        assert_eq!(got, page);
        assert_eq!(files.len(Path::new("db")).expect("len"), 4096);
        files.truncate(Path::new("db"), 0).expect("truncate");
        assert_eq!(files.len(Path::new("db")).expect("len"), 0);
        files.unlink(Path::new("db")).expect("unlink");
        files.sync_dir().expect("dir");
        assert!(files.len(Path::new("db")).is_err());
    }
}
