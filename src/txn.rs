//! Database handle. One process holds the file lock and one transaction at a time.
//!
//! Drop unlocks and leaves the WAL where it is. [`Database::close`] checkpoints,
//! leaves that page 0 image untouched, and unlinks the zero-length WAL.

use std::cell::Cell;
use std::fs::{File, OpenOptions as FsOptions, TryLockError};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use crate::catalog::{self, bootstrap};
use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::limits::{
    ALLOWED_PAGE_SIZES, DEFAULT_BUFFER_POOL, DEFAULT_CHECKPOINT_FRAMES, DEFAULT_PAGE_SIZE,
    MAX_MEMORY_CAP,
};
use crate::storage::pager::{Pager, PagerOptions};
use crate::storage::vfs::{FileStorage, Storage};
use crate::storage::wal::SyncMode;
use crate::value::{Tuple, Value};

/// Linux `O_NOFOLLOW` (`0400000`). The final path component must not be a symlink.
const O_NOFOLLOW: i32 = 0x20000;
const FILE_MODE: u32 = 0o600;
const LOCK_PAUSE: Duration = Duration::from_millis(50);

/// How to open a database file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenOptions {
    /// Create the file. It must not already exist.
    pub create: bool,
    /// Read the main file and refuse a non-empty WAL.
    pub read_only: bool,
    /// Page size used when `create` is set. An existing file must already use this size.
    pub page_size: u32,
    /// When a commit becomes durable.
    pub sync: SyncMode,
    /// How long `open` retries `try_lock`. Zero fails on the first conflict.
    pub busy_timeout: Duration,
    /// Resident pages. The byte budget is this count times [`Self::page_size`].
    pub buffer_pages: usize,
    /// WAL frames, including the commit frame, before an automatic checkpoint.
    pub checkpoint_frames: u32,
    /// Follow a symlink in the final path component.
    pub allow_symlink: bool,
    /// Open a file that is group or world writable.
    pub allow_insecure_permissions: bool,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            create: false,
            read_only: false,
            page_size: DEFAULT_PAGE_SIZE,
            sync: SyncMode::Full,
            busy_timeout: Duration::ZERO,
            buffer_pages: DEFAULT_BUFFER_POOL / DEFAULT_PAGE_SIZE as usize,
            checkpoint_frames: DEFAULT_CHECKPOINT_FRAMES,
            allow_symlink: false,
            allow_insecure_permissions: false,
        }
    }
}

/// One open database. `Send` and not `Sync`: the lock is not a mutex.
///
/// ```compile_fail,E0277
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<rels::Database>();
/// ```
pub struct Database {
    pager: Pager<DbFiles>,
    /// Held so `flock` stays until drop. Closing this fd unlocks.
    lock: File,
    read_only: bool,
    poisoned: bool,
    _not_sync: PhantomData<Cell<()>>,
}

/// A transaction borrowed from a [`Database`]. Drop rolls it back.
pub struct Txn<'db> {
    db: &'db mut Database,
    finished: bool,
}

impl Database {
    /// Open `path`, which is the database file (`foo.rels`). The WAL is `foo.rels-wal`.
    pub fn open(path: impl AsRef<Path>, opts: OpenOptions) -> Result<Self> {
        checked(&opts)?;
        let path = locate(path.as_ref(), &opts)?;
        let (parent, db_name, wal_name) = split_path(&path)?;
        let lock = open_lock(&path, &opts)?;
        let storage = DbFiles {
            inner: FileStorage::open(&parent)?,
            db_name: db_name.clone(),
            wal_name,
            db_created: opts.create,
        };
        let mut pager = match open_pager(storage, &opts) {
            Ok(pager) => pager,
            Err(err) => {
                if opts.create {
                    drop(lock);
                    remove_created(&path);
                }
                return Err(err);
            }
        };
        if opts.create
            && let Err(err) = bootstrap(&mut pager)
        {
            drop(pager);
            drop(lock);
            remove_created(&path);
            return Err(err);
        }
        if !opts.read_only {
            delete_orphans(&parent, db_name.as_os_str())?;
        }
        Ok(Self {
            pager,
            lock,
            read_only: opts.read_only,
            poisoned: false,
            _not_sync: PhantomData,
        })
    }

    /// Run `body` and commit when it returns `Ok`. `Err` and a panic roll back.
    pub fn transaction<T>(&mut self, body: impl FnOnce(&mut Txn<'_>) -> Result<T>) -> Result<T> {
        let mut txn = self.begin()?;
        match body(&mut txn) {
            Ok(value) => {
                txn.commit()?;
                Ok(value)
            }
            Err(err) => {
                txn.rollback()?;
                Err(err)
            }
        }
    }

    /// Start the one open transaction. A read-only database refuses this.
    pub fn begin(&mut self) -> Result<Txn<'_>> {
        self.guard()?;
        if self.read_only {
            return Err(read_only());
        }
        Ok(Txn {
            db: self,
            finished: false,
        })
    }

    /// Copy committed frames into the main file and truncate the WAL to length 0.
    pub fn checkpoint(&mut self) -> Result<()> {
        self.guard()?;
        if self.read_only {
            return Err(read_only());
        }
        self.pager.checkpoint()
    }

    /// `fdatasync` the WAL through the last acknowledged commit.
    pub fn sync(&mut self) -> Result<()> {
        self.guard()?;
        if self.read_only {
            return Err(read_only());
        }
        self.pager.sync_log()
    }

    /// Checkpoint, unlink a zero-length WAL, and unlock. Page 0 is not written here.
    pub fn close(mut self) -> Result<()> {
        self.guard()?;
        if !self.read_only {
            self.pager.close()?;
        }
        Ok(())
    }

    fn commit_open(&mut self) -> Result<()> {
        self.guard()?;
        self.pager.commit_frames()
    }

    fn rollback_open(&mut self) -> Result<()> {
        self.guard()?;
        self.pager.txn_abort()
    }

    fn guard(&self) -> Result<()> {
        if self.poisoned {
            Err(Error::new(ErrorKind::Poisoned, "database is poisoned"))
        } else {
            Ok(())
        }
    }

    fn poison(&mut self) {
        self.poisoned = true;
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // The lock fd closes with this value. Do not checkpoint or unlink the WAL.
        let _ = (&self.lock, &self._not_sync);
    }
}

impl<'db> Txn<'db> {
    /// Commit and end the transaction. An empty dirty set writes no WAL record.
    pub fn commit(mut self) -> Result<()> {
        self.finished = true;
        self.db.commit_open()
    }

    /// Roll back and end the transaction.
    pub fn rollback(mut self) -> Result<()> {
        self.finished = true;
        self.db.rollback_open()
    }
}

#[cfg_attr(not(test), allow(dead_code))]
impl<'db> Txn<'db> {
    /// Create one base relation and its indexes. The caller commits.
    pub(crate) fn create_base(
        &mut self,
        name: &str,
        attrs: &[(&str, &str)],
        key: &[&str],
        indexes: &[catalog::IndexSpec<'_>],
    ) -> Result<()> {
        catalog::create_base(&mut self.db.pager, name, attrs, key, indexes)
    }

    /// Insert one tuple and maintain every secondary index.
    pub(crate) fn insert(&mut self, name: &str, tuple: &Tuple) -> Result<()> {
        catalog::insert_tuple(&mut self.db.pager, name, tuple)
    }

    /// Delete the tuple with this clustered key.
    pub(crate) fn delete_key(&mut self, name: &str, key: &[Value]) -> Result<()> {
        catalog::delete_key(&mut self.db.pager, name, key)
    }

    /// Replace the tuple identified by `old_key`.
    pub(crate) fn update(&mut self, name: &str, old_key: &[Value], tuple: &Tuple) -> Result<()> {
        catalog::update_tuple(&mut self.db.pager, name, old_key, tuple)
    }

    /// The tuple for this clustered key, or `None` when it is absent.
    pub(crate) fn get(&mut self, name: &str, key: &[Value]) -> Result<Option<Tuple>> {
        catalog::get_key(&mut self.db.pager, name, key)
    }

    /// Every tuple of `name`, in clustered key order.
    pub(crate) fn scan(&mut self, name: &str) -> Result<Vec<Tuple>> {
        catalog::scan_rel(&mut self.db.pager, name)
    }

    /// Tuples whose index key starts with `prefix`.
    pub(crate) fn probe(&mut self, index: &str, prefix: &[Value]) -> Result<Vec<Tuple>> {
        catalog::probe_index(&mut self.db.pager, index, prefix)
    }
}

impl Drop for Txn<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if self.db.rollback_open().is_err() {
            self.db.poison();
        }
    }
}

/// Directory storage whose `db` and `db.rels-wal` names are the caller's file names.
struct DbFiles {
    inner: FileStorage,
    db_name: PathBuf,
    wal_name: PathBuf,
    /// `open` already created the empty database file under the lock.
    db_created: bool,
}

enum RelName {
    Db,
    Wal,
}

impl DbFiles {
    fn classify(path: &Path) -> Result<RelName> {
        if path == Path::new("db") {
            Ok(RelName::Db)
        } else if path == Path::new("db.rels-wal") {
            Ok(RelName::Wal)
        } else {
            Err(internal("storage name"))
        }
    }

    fn mapped(&self, name: RelName) -> PathBuf {
        match name {
            RelName::Db => self.db_name.clone(),
            RelName::Wal => self.wal_name.clone(),
        }
    }
}

impl Storage for DbFiles {
    fn read_at(&mut self, path: &Path, buf: &mut [u8], offset: u64) -> Result<()> {
        let path = self.mapped(Self::classify(path)?);
        self.inner.read_at(&path, buf, offset)
    }

    fn write_at(&mut self, path: &Path, buf: &[u8], offset: u64) -> Result<()> {
        let path = self.mapped(Self::classify(path)?);
        self.inner.write_at(&path, buf, offset)
    }

    fn sync(&mut self, path: &Path) -> Result<()> {
        let path = self.mapped(Self::classify(path)?);
        self.inner.sync(&path)
    }

    fn sync_dir(&mut self) -> Result<()> {
        self.inner.sync_dir()
    }

    fn create(&mut self, path: &Path) -> Result<()> {
        let name = Self::classify(path)?;
        if self.db_created && matches!(name, RelName::Db) {
            self.db_created = false;
            if self.inner.len(&self.db_name)? == 0 {
                return Ok(());
            }
        }
        let path = self.mapped(name);
        self.inner.create(&path)
    }

    fn unlink(&mut self, path: &Path) -> Result<()> {
        let path = self.mapped(Self::classify(path)?);
        self.inner.unlink(&path)
    }

    fn len(&self, path: &Path) -> Result<u64> {
        let path = self.mapped(Self::classify(path)?);
        self.inner.len(&path)
    }

    fn truncate(&mut self, path: &Path, len: u64) -> Result<()> {
        let path = self.mapped(Self::classify(path)?);
        self.inner.truncate(&path, len)
    }
}

fn open_pager(storage: DbFiles, opts: &OpenOptions) -> Result<Pager<DbFiles>> {
    let page = opts.page_size as usize;
    let pool_budget = opts
        .buffer_pages
        .checked_mul(page)
        .ok_or_else(|| memory("buffer pool is too large"))?;
    let options = PagerOptions {
        page_size: opts.page_size,
        pool_budget,
        sync: opts.sync,
        checkpoint_frames: opts.checkpoint_frames,
        ..PagerOptions::default()
    };
    if opts.create {
        Pager::create(storage, options)
    } else if opts.read_only {
        Pager::open_read_only(storage, options)
    } else {
        Pager::open(storage, options)
    }
}

fn checked(opts: &OpenOptions) -> Result<()> {
    if opts.create && opts.read_only {
        return Err(Error::new(
            ErrorKind::Type,
            "create and read-only cannot both be set",
        ));
    }
    if !ALLOWED_PAGE_SIZES.contains(&opts.page_size) {
        return Err(Error::new(
            ErrorKind::Type,
            "page size must be 4096, 8192, 16384, or 32768",
        ));
    }
    if opts.buffer_pages == 0 {
        return Err(memory("buffer pool is smaller than a page"));
    }
    let page = opts.page_size as usize;
    let budget = opts
        .buffer_pages
        .checked_mul(page)
        .ok_or_else(|| memory("buffer pool is too large"))?;
    if budget > MAX_MEMORY_CAP {
        return Err(memory("memory cap is above 1 GiB"));
    }
    if opts.checkpoint_frames == 0 || opts.checkpoint_frames > 1_000_000 {
        return Err(memory("checkpoint frame cap is out of range"));
    }
    Ok(())
}

fn locate(path: &Path, opts: &OpenOptions) -> Result<PathBuf> {
    if opts.allow_symlink && !opts.create {
        match path.canonicalize() {
            Ok(real) => Ok(real),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(path.to_path_buf()),
            Err(err) => Err(err.into()),
        }
    } else {
        Ok(path.to_path_buf())
    }
}

fn split_path(path: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let Some(name) = path.file_name() else {
        return Err(invalid_path());
    };
    if name.is_empty() || name == "." || name == ".." {
        return Err(invalid_path());
    }
    let parent = match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => PathBuf::from("."),
        Some(parent) => parent.to_path_buf(),
        None => return Err(invalid_path()),
    };
    if !parent.is_dir() {
        return Err(io(
            std::io::ErrorKind::NotADirectory,
            "database directory is missing",
        ));
    }
    let mut wal = name.to_os_string();
    wal.push("-wal");
    Ok((parent, PathBuf::from(name), PathBuf::from(wal)))
}

fn open_lock(path: &Path, opts: &OpenOptions) -> Result<File> {
    let mut options = FsOptions::new();
    options.read(true);
    if opts.create || !opts.read_only {
        options.write(true);
    }
    if opts.create {
        options.create_new(true).mode(FILE_MODE);
    }
    if !opts.allow_symlink {
        options.custom_flags(O_NOFOLLOW);
    }
    let file = options.open(path)?;
    lock_exclusive(&file, opts.busy_timeout)?;
    if !opts.allow_insecure_permissions {
        let mode = file.metadata()?.permissions().mode();
        if mode & 0o022 != 0 {
            return Err(Error::new(
                ErrorKind::Io {
                    kind: std::io::ErrorKind::PermissionDenied,
                },
                "database is group or world writable",
            ));
        }
    }
    Ok(file)
}

fn lock_exclusive(file: &File, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) if start.elapsed() >= timeout => {
                return Err(Error::new(ErrorKind::Busy, "database is locked"));
            }
            Err(TryLockError::WouldBlock) => {
                let left = timeout.saturating_sub(start.elapsed());
                thread::sleep(LOCK_PAUSE.min(left));
            }
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
    }
}

fn delete_orphans(parent: &Path, db_name: &std::ffi::OsStr) -> Result<()> {
    let mut spill = std::ffi::OsString::from(db_name);
    spill.push("-spill-");
    let mut tmp = std::ffi::OsString::from(db_name);
    tmp.push("-tmp-");
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        if !has_prefix(&name, &spill) && !has_prefix(&name, &tmp) {
            continue;
        }
        let meta = std::fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_dir() {
            continue;
        }
        std::fs::remove_file(entry.path())?;
    }
    Ok(())
}

fn has_prefix(name: &std::ffi::OsStr, prefix: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes()
        .starts_with(prefix.as_encoded_bytes())
}

fn remove_created(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(sibling_wal(path));
}

fn sibling_wal(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push("-wal");
    path.with_file_name(name)
}

fn invalid_path() -> Error {
    io(
        std::io::ErrorKind::InvalidInput,
        "database path has no file name",
    )
}

fn read_only() -> Error {
    Error::new(ErrorKind::Unsupported("read-only"), "database is read-only")
}

fn memory(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Limits(LimitKind::Memory), message)
}

fn io(kind: std::io::ErrorKind, message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io { kind }, message)
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::IndexSpec;
    use crate::storage::btree;
    use crate::storage::codec::{Layout, decode_tuple};
    use crate::storage::page::Page0;
    use crate::value::{Tuple, Value};
    use std::io::ErrorKind as IoKind;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rels-db-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn creating() -> OpenOptions {
        OpenOptions {
            create: true,
            ..OpenOptions::default()
        }
    }

    fn names(db: &mut Database) -> Vec<String> {
        let root = db.pager.header().expect("header").roots.relations;
        let columns = [Layout::Text, Layout::Int, Layout::Text, Layout::Int];
        btree::scan(&mut db.pager, root)
            .expect("scan")
            .into_iter()
            .map(|(_, payload)| {
                let tuple = decode_tuple(&payload, &columns).expect("tuple");
                match tuple.values().first() {
                    Some(Value::Text(name)) => name.clone(),
                    _ => panic!("relation name"),
                }
            })
            .collect()
    }

    fn file_header(path: &Path) -> Page0 {
        let bytes = std::fs::read(path).expect("read db");
        Page0::decode(&bytes[..DEFAULT_PAGE_SIZE as usize]).expect("page 0")
    }

    fn must_err<T>(result: Result<T>) -> Error {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(err) => err,
        }
    }

    fn mode_bits(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn database_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Database>();
    }

    #[test]
    fn create_records_system_relations_and_close_keeps_the_salt() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let mut db = Database::open(&path, creating()).expect("create");
        assert_eq!(mode_bits(&path) & 0o022, 0);
        assert_eq!(mode_bits(&path) & 0o600, 0o600);
        let found = names(&mut db);
        assert_eq!(found.len(), 14);
        assert!(found.iter().any(|name| name == "sys.Relations"));
        let salt = db.pager.header().expect("header").wal_salt;
        assert_ne!(salt, 0);
        let wal = sibling_wal(&path);
        assert!(std::fs::metadata(&wal).expect("wal").len() > 0);
        db.close().expect("close");
        assert!(std::fs::metadata(&wal).is_err());
        let mut db = Database::open(&path, OpenOptions::default()).expect("reopen");
        assert_eq!(db.pager.header().expect("header").wal_salt, salt);
        assert!(db.pager.header().expect("header").checkpoint_covers_wal);
        assert!(names(&mut db).iter().any(|name| name == "sys.Relations"));
        let root = db.pager.header().expect("header").roots.relations;
        btree::check(&mut db.pager, root).expect("check");
    }

    #[test]
    fn drop_leaves_the_wal_and_the_next_open_recovers() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let db = Database::open(&path, creating()).expect("create");
        let wal = sibling_wal(&path);
        let len = std::fs::metadata(&wal).expect("wal").len();
        assert!(len > 0);
        drop(db);
        assert_eq!(std::fs::metadata(&wal).expect("still there").len(), len);
        let mut db = Database::open(&path, OpenOptions::default()).expect("recover");
        assert_eq!(std::fs::metadata(&wal).expect("truncated").len(), 0);
        assert!(names(&mut db).iter().any(|name| name == "sys.Relations"));
    }

    #[test]
    fn an_empty_commit_writes_nothing_and_checkpoint_still_returns() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let db = Database::open(&path, creating()).expect("create");
        db.close().expect("close");
        let mut db = Database::open(&path, OpenOptions::default()).expect("open");
        db.begin().expect("begin").commit().expect("commit");
        assert!(std::fs::metadata(sibling_wal(&path)).is_err());
        db.checkpoint().expect("checkpoint");
        db.sync().expect("sync");
        let value = db.transaction(|_| Ok(7u32)).expect("transaction");
        assert_eq!(value, 7);
        let err = db
            .transaction(|_| Err::<(), _>(Error::new(ErrorKind::Type, "rolled back")))
            .expect_err("body");
        assert!(matches!(err.kind, ErrorKind::Type));
        db.begin()
            .expect("begin again")
            .rollback()
            .expect("rollback");
    }

    #[test]
    fn a_held_database_makes_the_next_open_busy() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let db = Database::open(&path, creating()).expect("create");
        let err = must_err(Database::open(&path, OpenOptions::default()));
        assert!(matches!(err.kind, ErrorKind::Busy));
        drop(db);
        let (ready_tx, ready_rx) = mpsc::channel();
        let held = path.clone();
        let holder = thread::spawn(move || {
            let db = Database::open(&held, OpenOptions::default()).expect("hold");
            ready_tx.send(()).expect("ready");
            thread::sleep(Duration::from_millis(180));
            drop(db);
        });
        ready_rx.recv().expect("held");
        let started = Instant::now();
        let db = Database::open(
            &path,
            OpenOptions {
                busy_timeout: Duration::from_secs(2),
                ..OpenOptions::default()
            },
        )
        .expect("waited");
        assert!(started.elapsed() >= Duration::from_millis(100));
        drop(db);
        holder.join().expect("holder");
    }

    #[test]
    fn read_only_open_of_a_non_empty_wal_does_not_write() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let db = Database::open(&path, creating()).expect("create");
        drop(db);
        let before = std::fs::read(&path).expect("bytes");
        let wal_len = std::fs::metadata(sibling_wal(&path)).expect("wal").len();
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                read_only: true,
                ..OpenOptions::default()
            },
        ));
        assert!(matches!(err.kind, ErrorKind::NeedsRecovery));
        assert_eq!(std::fs::read(&path).expect("unchanged"), before);
        assert_eq!(
            std::fs::metadata(sibling_wal(&path)).expect("wal").len(),
            wal_len
        );
    }

    #[test]
    fn read_only_open_of_an_empty_wal_does_not_clear_the_salt() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let db = Database::open(&path, creating()).expect("create");
        db.close().expect("close");
        let salt = file_header(&path).wal_salt;
        assert_ne!(salt, 0);
        let before = std::fs::read(&path).expect("bytes");
        let mut db = Database::open(
            &path,
            OpenOptions {
                read_only: true,
                ..OpenOptions::default()
            },
        )
        .expect("read");
        assert_eq!(db.pager.header().expect("header").wal_salt, salt);
        assert!(matches!(
            db.sync().expect_err("sync").kind,
            ErrorKind::Unsupported("read-only")
        ));
        assert!(matches!(
            db.checkpoint().expect_err("checkpoint").kind,
            ErrorKind::Unsupported("read-only")
        ));
        assert!(matches!(
            must_err(db.begin()).kind,
            ErrorKind::Unsupported("read-only")
        ));
        db.close().expect("close");
        assert_eq!(std::fs::read(&path).expect("unchanged"), before);
        assert_eq!(file_header(&path).wal_salt, salt);
    }

    #[test]
    fn open_refuses_a_symlink_and_insecure_permissions_unless_asked() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let db = Database::open(&path, creating()).expect("create");
        db.close().expect("close");
        let link = tmp.0.join("link.rels");
        symlink("foo.rels", &link).expect("symlink");
        let err = must_err(Database::open(&link, OpenOptions::default()));
        assert!(matches!(err.kind, ErrorKind::Io { .. }), "{}", err.message);
        assert!(err.message.contains("os error 40"), "{}", err.message);
        let mut db = Database::open(
            &link,
            OpenOptions {
                allow_symlink: true,
                ..OpenOptions::default()
            },
        )
        .expect("follow");
        assert!(names(&mut db).iter().any(|name| name == "sys.Relations"));
        db.close().expect("close");

        let mut perms = std::fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o666);
        std::fs::set_permissions(&path, perms).expect("chmod");
        let err = must_err(Database::open(&path, OpenOptions::default()));
        assert!(matches!(
            err.kind,
            ErrorKind::Io {
                kind: IoKind::PermissionDenied
            }
        ));
        Database::open(
            &path,
            OpenOptions {
                allow_insecure_permissions: true,
                ..OpenOptions::default()
            },
        )
        .expect("allowed")
        .close()
        .expect("close");
    }

    #[test]
    fn open_deletes_spill_and_temp_orphans() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let db = Database::open(&path, creating()).expect("create");
        db.close().expect("close");
        let spill = tmp.0.join("foo.rels-spill-1-a");
        let temp = tmp.0.join("foo.rels-tmp-2-b");
        let keep = tmp.0.join("foo.rels-other");
        std::fs::write(&spill, b"spill").expect("spill");
        std::fs::write(&temp, b"tmp").expect("tmp");
        std::fs::write(&keep, b"keep").expect("keep");
        let db = Database::open(&path, OpenOptions::default()).expect("open");
        assert!(!spill.exists());
        assert!(!temp.exists());
        assert_eq!(std::fs::read(&keep).expect("kept"), b"keep");
        drop(db);
    }

    #[test]
    fn open_rejects_bad_options_before_creating_a_file() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                create: true,
                read_only: true,
                ..OpenOptions::default()
            },
        ));
        assert!(matches!(err.kind, ErrorKind::Type));
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                create: true,
                page_size: 1024,
                ..OpenOptions::default()
            },
        ));
        assert!(matches!(err.kind, ErrorKind::Type));
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                create: true,
                buffer_pages: 0,
                ..OpenOptions::default()
            },
        ));
        assert!(matches!(err.kind, ErrorKind::Limits(LimitKind::Memory)));
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                create: true,
                checkpoint_frames: 0,
                ..OpenOptions::default()
            },
        ));
        assert!(matches!(err.kind, ErrorKind::Limits(LimitKind::Memory)));
        assert!(!path.exists());
        let err = must_err(Database::open(&path, OpenOptions::default()));
        assert!(matches!(
            err.kind,
            ErrorKind::Io {
                kind: IoKind::NotFound
            }
        ));
    }

    #[test]
    fn a_committed_batch_survives_reopen() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let mut db = Database::open(&path, creating()).expect("create");
        let mut txn = db.begin().expect("begin");
        txn.create_base(
            "S",
            &[("id", "Int"), ("name", "Text")],
            &["id"],
            &[IndexSpec {
                name: "S_name",
                attrs: &["name"],
                unique: true,
            }],
        )
        .expect("relation");
        txn.insert(
            "S",
            &Tuple::new(vec![Value::Int(1), Value::Text("a".to_owned())]),
        )
        .expect("insert");
        txn.commit().expect("commit");
        drop(db);

        let mut db = Database::open(&path, OpenOptions::default()).expect("recover");
        let mut txn = db.begin().expect("begin");
        let rows = txn.scan("S").expect("scan");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            txn.get("S", &[Value::Int(1)]).expect("get"),
            Some(rows[0].clone())
        );
        assert_eq!(
            txn.probe("S_name", &[Value::Text("a".to_owned())])
                .expect("probe"),
            rows
        );
        txn.update(
            "S",
            &[Value::Int(1)],
            &Tuple::new(vec![Value::Int(1), Value::Text("q".to_owned())]),
        )
        .expect("update");
        txn.delete_key("S", &[Value::Int(1)]).expect("delete");
        assert!(txn.scan("S").expect("empty").is_empty());
        txn.rollback().expect("rollback");
        let mut txn = db.begin().expect("begin");
        assert_eq!(txn.scan("S").expect("kept").len(), 1);
        txn.rollback().expect("end");
    }
}
