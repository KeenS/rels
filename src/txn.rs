//! Database handle. One process holds the file lock and one transaction at a time.
//!
//! Drop unlocks and leaves the WAL where it is. [`Database::close`] checkpoints,
//! leaves that page 0 image untouched, and unlinks the zero-length WAL.

use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt;
use std::fs::{File, OpenOptions as FsOptions, TryLockError};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use crate::ast::{Program, RelExpr, Statement};
use crate::catalog::{self, bootstrap};
use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::exec::{self, QueryCursor};
use crate::limits::{
    ALLOWED_PAGE_SIZES, DEFAULT_BUFFER_POOL, DEFAULT_CHECKPOINT_FRAMES, DEFAULT_FUEL,
    DEFAULT_HASH_MEMORY, DEFAULT_OVERLAY_SPILL, DEFAULT_PAGE_SIZE, DEFAULT_SORT_MEMORY,
    MAX_MEMORY_CAP, MAX_SCRIPT_BYTES,
};
use crate::observe::{Event, Observer};
use crate::storage::pager::{Pager, PagerOptions};
use crate::storage::vfs::{FileStorage, Storage};
use crate::storage::wal::SyncMode;
use crate::value::{Heading, RelationValue, Tuple, Value};

/// Linux `O_NOFOLLOW` (`0400000`). The final path component must not be a symlink.
const O_NOFOLLOW: i32 = 0x20000;
const FILE_MODE: u32 = 0o600;
const LOCK_PAUSE: Duration = Duration::from_millis(50);

/// How to open a database file.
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
    /// Tuples produced or read by one statement. `open` rejects a value outside `1..=2^40`.
    pub fuel: u64,
    /// Encoded-tuple bytes a sort keeps before spilling a run.
    /// `open` rejects zero and a value above 1 GiB.
    pub sort_memory: usize,
    /// Encoded bytes a hash table may hold. A join or set operator that would
    /// pass this returns [`ErrorKind::Limits`] with [`LimitKind::Memory`].
    /// `open` rejects zero and a value above 1 GiB.
    pub hash_memory: usize,
    /// Resident dirty bytes before a page is appended to the spill file.
    /// `open` rejects zero and a value above 1 GiB.
    pub overlay_spill: usize,
    /// WAL frames, including the commit frame, before an automatic checkpoint.
    pub checkpoint_frames: u32,
    /// Follow a symlink in the final path component.
    pub allow_symlink: bool,
    /// Open a file that is group or world writable.
    pub allow_insecure_permissions: bool,
    /// Receives commit, checkpoint, statement, and open events. The default is none.
    pub observer: Option<Box<dyn Observer + Send>>,
}

impl fmt::Debug for OpenOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenOptions")
            .field("create", &self.create)
            .field("read_only", &self.read_only)
            .field("page_size", &self.page_size)
            .field("sync", &self.sync)
            .field("busy_timeout", &self.busy_timeout)
            .field("buffer_pages", &self.buffer_pages)
            .field("fuel", &self.fuel)
            .field("sort_memory", &self.sort_memory)
            .field("hash_memory", &self.hash_memory)
            .field("overlay_spill", &self.overlay_spill)
            .field("checkpoint_frames", &self.checkpoint_frames)
            .field("allow_symlink", &self.allow_symlink)
            .field(
                "allow_insecure_permissions",
                &self.allow_insecure_permissions,
            )
            .field("observer", &self.observer.is_some())
            .finish()
    }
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
            fuel: DEFAULT_FUEL,
            sort_memory: DEFAULT_SORT_MEMORY,
            hash_memory: DEFAULT_HASH_MEMORY,
            overlay_spill: DEFAULT_OVERLAY_SPILL,
            checkpoint_frames: DEFAULT_CHECKPOINT_FRAMES,
            allow_symlink: false,
            allow_insecure_permissions: false,
            observer: None,
        }
    }
}

/// One open database. `Send` and not `Sync`: the lock is not a mutex.
///
/// `open` takes an advisory exclusive [`std::fs::File::try_lock`]. One process
/// holds that lock, and one transaction runs at a time.
///
/// [`OpenOptions`] defaults to [`SyncMode::Full`].
///
/// [`Drop`] does not checkpoint and does not unlink the WAL. The next `open`
/// recovers that file. [`Database::close`] checkpoints, unlinks a zero-length
/// WAL, and does not write page 0.
///
/// Format version 1 is stable as of 0.2.0. A later change bumps that version, and a logical dump is the migration path.
///
/// Keys, inclusion dependencies, and every other stored `CONSTRAINT` hold after
/// each successful statement. A false predicate restores that statement.
///
/// Putting untrusted text in [`Database::execute_script`] `src` is injection.
/// Pass scalars as parameters.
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
    fuel: u64,
    /// Polled between tuples. [`Database::cancel_handle`] shares it.
    cancel: Arc<AtomicBool>,
    /// Database file. Sort runs are `{file}-tmp-{pid}-{seq}` beside it.
    path: PathBuf,
    sort_memory: usize,
    hash_memory: usize,
    observer: Option<Box<dyn Observer + Send>>,
    /// At most 16 plans, keyed by the canonical statement and its parameter types.
    plans: VecDeque<(String, Prepared)>,
    /// `schema_version` the cache was built against. A mismatch drops every entry.
    plans_schema: u64,
    _not_sync: PhantomData<Cell<()>>,
}

/// A transaction borrowed from a [`Database`]. Drop rolls it back.
pub struct Txn<'db> {
    db: &'db mut Database,
    finished: bool,
}

/// Result of one statement executed by [`Txn::execute_ast`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The statement was accepted. DDL reports zero rows.
    Ack {
        /// Tuples written by a data statement. DDL uses zero.
        rows_written: u64,
    },
    /// A query result. DDL does not produce this.
    Relation(RelationValue),
}

/// A plan [`Txn::prepare`] can run again until the schema changes.
///
/// The plan stores relation ids and attribute ordinals, not buffer-pool pointers,
/// so this value is `Send + Sync`.
#[derive(Clone)]
pub struct Prepared {
    /// `schema_version` observed at prepare. [`Txn::execute`] rejects any other value.
    pub schema_version: u64,
    params: Vec<crate::value::TypeRef>,
    types: crate::logical::TypeEnv,
    body: PreparedBody,
}

#[derive(Clone)]
enum PreparedBody {
    Query(crate::physical::PhysOp),
    Write(crate::physical::PhysOp),
    Catalog(Statement),
    Check,
}

/// The only `Sync` handle into a running query. [`Database`] stays `!Sync`.
#[derive(Clone, Debug)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    /// Ask the query thread to stop. The next tuple returns [`ErrorKind::Aborted`].
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }
}

const PLAN_CACHE: usize = 16;

impl Database {
    /// Open `path`, which is the database file (`foo.rels`). The WAL is `foo.rels-wal`.
    pub fn open(path: impl AsRef<Path>, mut opts: OpenOptions) -> Result<Self> {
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
        let mut observer = opts.observer.take();
        let mut pager = match open_pager(storage, &opts) {
            Ok(pager) => pager,
            Err(err) => {
                note_open_error(&mut observer, &err);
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
            note_open_error(&mut observer, &err);
            drop(pager);
            drop(lock);
            remove_created(&path);
            return Err(err);
        }
        if !opts.read_only {
            delete_orphans(&parent, db_name.as_os_str())?;
        }
        let recovery = pager.recovery();
        if recovery.happened
            && let Some(obs) = observer.as_mut()
        {
            obs.on_event(&Event::Recovered {
                frames_redone: recovery.frames_redone,
                frames_dropped: recovery.frames_dropped,
            });
        }
        Ok(Self {
            pager,
            lock,
            read_only: opts.read_only,
            poisoned: false,
            fuel: opts.fuel,
            cancel: Arc::new(AtomicBool::new(false)),
            path,
            sort_memory: opts.sort_memory,
            hash_memory: opts.hash_memory,
            observer,
            plans: VecDeque::new(),
            plans_schema: 0,
            _not_sync: PhantomData,
        })
    }

    /// Run `body` and commit when it returns `Ok`. `Err` and a panic roll back.
    pub fn transaction<T>(&mut self, body: impl FnOnce(&mut Txn<'_>) -> Result<T>) -> Result<T> {
        let read_only = self.read_only;
        let mut txn = self.begin()?;
        match body(&mut txn) {
            Ok(value) => {
                if read_only {
                    txn.rollback()?;
                } else {
                    txn.commit()?;
                }
                Ok(value)
            }
            Err(err) => {
                txn.rollback()?;
                Err(err)
            }
        }
    }

    /// Run `src` in one transaction. Success commits once. Any error rolls the script back.
    ///
    /// This is the only autocommit wrapper. [`Txn::execute_script`] leaves earlier
    /// statements of an open transaction in place. A query statement is collected
    /// into [`Outcome::Relation`]. A source longer than one mebibyte is rejected
    /// before it is parsed. Putting untrusted text into `src` is injection;
    /// pass scalars as parameters.
    pub fn execute_script(&mut self, src: &str) -> Result<Vec<Outcome>> {
        script_limit(src)?;
        let program = Program::parse(src)?;
        self.transaction(|txn| txn.execute_ast(&program))
    }

    /// Start the one open transaction.
    ///
    /// A read-only database can query and run `CHECK DATABASE`. It rejects
    /// commit, checkpoint, backup, sync, DDL, and DML.
    pub fn begin(&mut self) -> Result<Txn<'_>> {
        self.guard()?;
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
        self.pager.checkpoint()?;
        self.drain_reports();
        Ok(())
    }

    /// Logical dump script.
    ///
    /// The script is types, empty base relations, operators, indexes, constraints,
    /// one assignment of every base relation in `rel_id` order, then views. Load it
    /// with [`Self::execute_script`] on an empty database. Nested tuples and
    /// relations are literals. A decimal of scale 19 or more is `digits.digits`.
    pub fn dump(&mut self) -> Result<String> {
        self.guard()?;
        crate::dump::script(&mut self.pager)
    }

    /// Canonical literal for `relation`. Sums and possreps use the open catalog.
    ///
    /// An empty heading is `TABLE_DEE` or `TABLE_DUM`. A tuple or relation field
    /// is a literal.
    pub fn format_relation(&mut self, relation: &RelationValue) -> Result<String> {
        self.guard()?;
        crate::dump::format_relation(&mut self.pager, relation)
    }

    /// CSV for `relation`. Columns follow the heading's declaration order.
    ///
    /// Rows follow the same tuple order as [`Self::format_relation`]. An empty
    /// heading is an error. `Text` and `Bytes` are the value itself. A tuple,
    /// relation, possrep, or sum is a Rel literal.
    pub fn format_csv(&mut self, relation: &RelationValue) -> Result<String> {
        self.guard()?;
        crate::csv::format_relation(&mut self.pager, relation)
    }

    /// Insert CSV rows into the base relation `name`.
    ///
    /// The whole file is one transaction. A failure inserts nothing. The first
    /// record names the attributes. `Ok` is how many tuples the insert wrote.
    /// A header with no data rows writes nothing.
    pub fn import_csv(&mut self, name: &str, csv: &str) -> Result<u64> {
        self.guard()?;
        self.transaction(|txn| txn.import_csv(name, csv))
    }

    /// Checkpoint, then copy the main file to `dest` with mode `0o600`.
    ///
    /// The WAL is not copied: checkpoint truncated it to length 0. Restoring
    /// the copy is opening that file. A read-only database rejects this.
    pub fn backup(&mut self, dest: &Path) -> Result<()> {
        self.guard()?;
        if self.read_only {
            return Err(read_only());
        }
        self.pager.checkpoint()?;
        self.drain_reports();
        let mut input = File::open(&self.path)?;
        let mut output = FsOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(dest)?;
        std::io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        Ok(())
    }

    /// A `Clone + Send + Sync` handle. [`CancelToken::cancel`] makes the next tuple [`ErrorKind::Aborted`].
    pub fn cancel_handle(&self) -> CancelToken {
        CancelToken {
            flag: Arc::clone(&self.cancel),
        }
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
        self.pager.commit_frames()?;
        self.drain_reports();
        Ok(())
    }

    fn rollback_open(&mut self) -> Result<()> {
        self.guard()?;
        let txn_id = match self.pager.header() {
            Ok(header) => header.next_txn_id,
            Err(_) => 0,
        };
        self.pager.txn_abort()?;
        self.emit(Event::TxnRollback { txn_id });
        Ok(())
    }

    fn drain_reports(&mut self) {
        if let Some(report) = self.pager.take_commit_report() {
            self.emit(Event::TxnCommit {
                txn_id: report.txn_id,
                wal_bytes: report.wal_bytes,
                dirty_pages: report.dirty_pages,
                sync_micros: report.sync_micros,
            });
        }
        if let Some(report) = self.pager.take_checkpoint_report() {
            self.emit(Event::Checkpoint {
                frames: report.frames,
                bytes: report.bytes,
                micros: report.micros,
            });
        }
    }

    fn emit(&mut self, event: Event) {
        if let Some(observer) = self.observer.as_mut() {
            observer.on_event(&event);
        }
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

fn script_limit(src: &str) -> Result<()> {
    if src.len() > MAX_SCRIPT_BYTES {
        Err(Error::new(
            ErrorKind::Limits(LimitKind::ScriptBytes),
            "script is too long",
        ))
    } else {
        Ok(())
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
    ///
    /// A read-only transaction rejects this.
    pub fn commit(mut self) -> Result<()> {
        self.finished = true;
        if self.db.read_only {
            return Err(read_only());
        }
        self.db.commit_open()
    }

    /// Roll back and end the transaction.
    pub fn rollback(mut self) -> Result<()> {
        self.finished = true;
        self.db.rollback_open()
    }

    /// [`Database::format_relation`] through this transaction's catalog.
    ///
    /// Uncommitted types and possreps in this transaction are visible.
    pub fn format_relation(&mut self, relation: &RelationValue) -> Result<String> {
        self.db.format_relation(relation)
    }

    /// [`Database::format_csv`] through this transaction's catalog.
    pub fn format_csv(&mut self, relation: &RelationValue) -> Result<String> {
        self.db.format_csv(relation)
    }

    /// Insert CSV rows into the base relation `name` in this transaction.
    ///
    /// This does not commit. The insert is one statement: a failure restores
    /// only those rows. A header with no data rows writes nothing.
    pub fn import_csv(&mut self, name: &str, csv: &str) -> Result<u64> {
        let Some(statement) = crate::csv::insert_statement(&mut self.db.pager, name, csv)? else {
            return Ok(0);
        };
        let program = Program {
            statements: vec![statement],
        };
        let outcomes = self.execute_ast(&program)?;
        match outcomes.as_slice() {
            [Outcome::Ack { rows_written }] => Ok(*rows_written),
            _ => Err(Error::new(
                ErrorKind::Internal("csv"),
                "import did not write",
            )),
        }
    }

    /// Run `src` in this transaction. This does not begin or commit.
    ///
    /// A failing statement restores only that statement. Earlier statements stay.
    /// A source longer than one mebibyte is rejected before it is parsed.
    pub fn execute_script(&mut self, src: &str) -> Result<Vec<Outcome>> {
        script_limit(src)?;
        let program = Program::parse(src)?;
        self.execute_ast(&program)
    }

    /// Run a parsed program inside this transaction.
    ///
    /// Each successful statement is a savepoint. A failure restores that
    /// statement and leaves earlier statements applied. DDL reports zero rows.
    /// A query is collected into [`Outcome::Relation`]. A single-target write
    /// and a multiple assignment report how many tuples they inserted, deleted,
    /// and updated. Every stored constraint is checked after each write is
    /// installed, and again when the constraint is created. `CHECK DATABASE`
    /// returns a relation of faults. `EXPLAIN` of a query or a write returns a
    /// relation of the plan. `EXPLAIN` of any other statement is rejected.
    pub fn execute_ast(&mut self, program: &Program) -> Result<Vec<Outcome>> {
        let mut outcomes = Vec::with_capacity(program.statements.len());
        for statement in &program.statements {
            let outcome = match self.execute_one(statement) {
                Ok(outcome) => outcome,
                Err(err) => {
                    self.db.pager.stmt_abort()?;
                    return Err(err);
                }
            };
            self.db.pager.stmt_success();
            outcomes.push(outcome);
        }
        Ok(outcomes)
    }

    fn catalog(&mut self, statement: &Statement) -> Result<()> {
        catalog::execute_statement(&mut self.db.pager, statement)?;
        if matches!(statement, Statement::ConstraintDef { .. }) {
            let snap = catalog::load_snapshot(&mut self.db.pager)?;
            exec::enforce_constraints(&mut self.db.pager, &snap)?;
        }
        Ok(())
    }

    fn execute_one(&mut self, statement: &Statement) -> Result<Outcome> {
        let started = Instant::now();
        let result = self.dispatch(statement);
        self.finish_statement(started, result)
    }

    fn dispatch(&mut self, statement: &Statement) -> Result<(Outcome, u64)> {
        if self.db.read_only && !readable(statement) {
            return Err(read_only());
        }
        match statement {
            Statement::Writes(arms) => {
                let limits = self.limits();
                let (rows, fuel) = exec::execute_write(&mut self.db.pager, arms, limits)?;
                Ok((Outcome::Ack { rows_written: rows }, fuel))
            }
            Statement::Expr(expr) => {
                let (relation, fuel) = self.query_ast(expr)?.inner.collect_spent()?;
                Ok((Outcome::Relation(relation), fuel))
            }
            Statement::CheckDatabase => {
                let relation = exec::check_database(&mut self.db.pager)?;
                Ok((Outcome::Relation(relation), 0))
            }
            Statement::Explain(inner) => {
                let relation = exec::explain_statement(&mut self.db.pager, inner)?;
                Ok((Outcome::Relation(relation), 0))
            }
            other => {
                self.catalog(other)?;
                Ok((Outcome::Ack { rows_written: 0 }, 0))
            }
        }
    }

    fn finish_statement(
        &mut self,
        started: Instant,
        result: Result<(Outcome, u64)>,
    ) -> Result<Outcome> {
        let (fuel, rows) = match &result {
            Ok((outcome, fuel)) => (*fuel, outcome_rows(outcome)),
            Err(_) => (0, 0),
        };
        self.db.emit(Event::Statement {
            fuel,
            rows_out: rows,
            micros: elapsed_micros(started),
        });
        result.map(|(outcome, _)| outcome)
    }

    /// Bind `stmt` to a physical plan. `$1` is parameter 0.
    ///
    /// A parameter with no `CAST` and no comparison against a known type is a
    /// type error. The fix is `CAST($1 AS Int)`. Named parameters take positions
    /// in first-appearance order, after the highest `$n`.
    pub fn prepare(&mut self, stmt: &Statement) -> Result<Prepared> {
        self.prepare_statement(stmt)
    }

    /// [`Self::prepare`] for one relation expression.
    pub fn prepare_query(&mut self, expr: &RelExpr) -> Result<Prepared> {
        self.prepare_statement(&Statement::Expr(expr.clone()))
    }

    /// Run a plan from [`Self::prepare`]. `params[0]` is `$1`.
    ///
    /// A failure restores this statement. A success keeps it until the
    /// transaction rolls back. [`ErrorKind::SchemaChanged`] means the caller
    /// prepares again.
    pub fn execute(&mut self, prepared: &Prepared, params: &[Value]) -> Result<Outcome> {
        let started = Instant::now();
        let result = self.execute_prepared(prepared, params);
        match self.finish_statement(started, result) {
            Ok(outcome) => {
                self.db.pager.stmt_success();
                Ok(outcome)
            }
            Err(err) => {
                self.db.pager.stmt_abort()?;
                Err(err)
            }
        }
    }

    fn prepare_statement(&mut self, stmt: &Statement) -> Result<Prepared> {
        if matches!(stmt, Statement::Explain(_)) {
            return Err(Error::new(
                ErrorKind::Unsupported("explain"),
                "explain is not implemented",
            ));
        }
        let version = self.db.pager.header()?.schema_version;
        self.expire_plans(version);
        let prepared = self.compile(stmt, version)?;
        let key = plan_key(stmt, &prepared.params);
        if let Some((_, cached)) = self
            .db
            .plans
            .iter()
            .find(|(cached_key, _)| cached_key == &key)
        {
            return Ok(cached.clone());
        }
        self.db.plans.push_back((key, prepared.clone()));
        while self.db.plans.len() > PLAN_CACHE {
            self.db.plans.pop_front();
        }
        Ok(prepared)
    }

    fn expire_plans(&mut self, version: u64) {
        if self.db.plans_schema != version {
            self.db.plans.clear();
            self.db.plans_schema = version;
        }
    }

    fn compile(&mut self, stmt: &Statement, version: u64) -> Result<Prepared> {
        match stmt {
            Statement::Expr(expr) => {
                let compiled = exec::plan_query(&mut self.db.pager, expr)?;
                Ok(Prepared {
                    schema_version: version,
                    params: compiled.params,
                    types: compiled.types,
                    body: PreparedBody::Query(compiled.op),
                })
            }
            Statement::Writes(arms) => {
                let compiled = exec::plan_write(&mut self.db.pager, arms)?;
                Ok(Prepared {
                    schema_version: version,
                    params: compiled.params,
                    types: compiled.types,
                    body: PreparedBody::Write(compiled.op),
                })
            }
            Statement::CheckDatabase => Ok(Prepared {
                schema_version: version,
                params: Vec::new(),
                types: crate::logical::TypeEnv::new(),
                body: PreparedBody::Check,
            }),
            Statement::Explain(_) => Err(Error::new(
                ErrorKind::Unsupported("explain"),
                "explain is not implemented",
            )),
            other => Ok(Prepared {
                schema_version: version,
                params: Vec::new(),
                types: crate::logical::TypeEnv::new(),
                body: PreparedBody::Catalog(other.clone()),
            }),
        }
    }

    fn execute_prepared(
        &mut self,
        prepared: &Prepared,
        params: &[Value],
    ) -> Result<(Outcome, u64)> {
        let version = self.db.pager.header()?.schema_version;
        self.expire_plans(version);
        if version != prepared.schema_version {
            return Err(Error::new(ErrorKind::SchemaChanged, "schema changed"));
        }
        exec::check_params(&prepared.types, &prepared.params, params)?;
        if self.db.read_only
            && !matches!(prepared.body, PreparedBody::Query(_) | PreparedBody::Check)
        {
            return Err(read_only());
        }
        match &prepared.body {
            PreparedBody::Query(op) => {
                let limits = self.limits();
                let cursor = exec::open_planned(
                    &mut self.db.pager,
                    op,
                    prepared.types.clone(),
                    params,
                    limits,
                )?;
                let (relation, fuel) = cursor.collect_spent()?;
                Ok((Outcome::Relation(relation), fuel))
            }
            PreparedBody::Write(op) => {
                let limits = self.limits();
                let (rows, fuel) = exec::execute_planned_write(
                    &mut self.db.pager,
                    op,
                    prepared.types.clone(),
                    params,
                    limits,
                )?;
                Ok((Outcome::Ack { rows_written: rows }, fuel))
            }
            PreparedBody::Check => {
                let relation = exec::check_database(&mut self.db.pager)?;
                Ok((Outcome::Relation(relation), 0))
            }
            PreparedBody::Catalog(statement) => {
                self.catalog(statement)?;
                Ok((Outcome::Ack { rows_written: 0 }, 0))
            }
        }
    }

    /// Parse one relation expression and stream it.
    pub fn query(&mut self, src: &str) -> Result<Cursor<'_>> {
        let expr = crate::parse::parse_expr(src)?;
        self.open_query(&expr, &[])
    }

    /// Stream a relation expression.
    pub fn query_ast(&mut self, expr: &RelExpr) -> Result<Cursor<'_>> {
        self.query_params(expr, &[])
    }

    /// [`Self::query_ast`] with a parameter vector. `params[0]` is `$1`.
    pub(crate) fn query_params(&mut self, expr: &RelExpr, params: &[Value]) -> Result<Cursor<'_>> {
        self.open_query(expr, params)
    }

    fn open_query(&mut self, expr: &RelExpr, params: &[Value]) -> Result<Cursor<'_>> {
        let limits = self.limits();
        let inner = exec::open_query(&mut self.db.pager, expr, params, limits)?;
        Ok(Cursor { inner })
    }

    /// Stream `src` ordered by these heading ordinals.
    ///
    /// The planner does not emit `Sort` yet. This wraps the planned tree so the
    /// executor can be tested before merge join asks for an order.
    #[cfg(test)]
    pub(crate) fn query_sorted(&mut self, src: &str, keys: &[u16]) -> Result<Cursor<'_>> {
        let expr = crate::parse::parse_expr(src)?;
        let limits = self.limits();
        let inner = exec::open_query_sorted(&mut self.db.pager, &expr, &[], limits, keys)?;
        Ok(Cursor { inner })
    }

    fn limits(&self) -> exec::QueryLimits {
        exec::QueryLimits {
            fuel: self.db.fuel,
            cancel: Arc::clone(&self.db.cancel),
            sort_memory: self.db.sort_memory,
            hash_memory: self.db.hash_memory,
            db_path: self.db.path.clone(),
        }
    }
}

/// A stream of tuples borrowed from the transaction that opened it.
pub struct Cursor<'a> {
    inner: QueryCursor<'a, DbFiles>,
}

impl<'a> Cursor<'a> {
    /// Heading of the relation this cursor yields.
    pub fn heading(&self) -> &Heading {
        self.inner.heading()
    }

    /// The next tuple, or `None` when the cursor is exhausted.
    ///
    /// A stored tuple, a literal row, or a join, set, aggregate, group, ungroup,
    /// or transitive-closure output spends one unit of fuel. Extend, wrap, unwrap, sort, and a `WITH`
    /// read do not spend it again. An image tuple spends one unit when it is
    /// placed in the result. An empty image spends none. `EXISTS` of an image
    /// spends one unit only when a tuple is found. Zero fuel is [`ErrorKind::Limits`] with
    /// [`LimitKind::Fuel`]. A set cancel flag is [`ErrorKind::Aborted`].
    ///
    /// Named `next` by the query API. [`Iterator::next`] cannot return [`Result`].
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Tuple>> {
        self.inner.next()
    }

    /// Drain the cursor into a set. Fuel still applies.
    pub fn collect(self) -> Result<RelationValue> {
        self.inner.collect()
    }

    #[cfg(test)]
    fn fuel_spent(&self) -> u64 {
        self.inner.fuel_spent()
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
        catalog::create_base(&mut self.db.pager, name, attrs, key, indexes)?;
        self.db.pager.stmt_success();
        Ok(())
    }

    /// Insert one tuple and maintain every secondary index.
    pub(crate) fn insert(&mut self, name: &str, tuple: &Tuple) -> Result<()> {
        catalog::insert_tuple(&mut self.db.pager, name, tuple)?;
        self.db.pager.stmt_success();
        Ok(())
    }

    /// Delete the tuple with this clustered key.
    pub(crate) fn delete_key(&mut self, name: &str, key: &[Value]) -> Result<()> {
        catalog::delete_key(&mut self.db.pager, name, key)?;
        self.db.pager.stmt_success();
        Ok(())
    }

    /// Replace the tuple identified by `old_key`.
    pub(crate) fn update(&mut self, name: &str, old_key: &[Value], tuple: &Tuple) -> Result<()> {
        catalog::update_tuple(&mut self.db.pager, name, old_key, tuple)?;
        self.db.pager.stmt_success();
        Ok(())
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
        overlay_spill: opts.overlay_spill,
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
    if opts.sort_memory == 0 || opts.sort_memory > MAX_MEMORY_CAP {
        return Err(memory("sort memory cap is out of range"));
    }
    if opts.hash_memory == 0 || opts.hash_memory > MAX_MEMORY_CAP {
        return Err(memory("hash memory cap is out of range"));
    }
    if opts.overlay_spill == 0 || opts.overlay_spill > MAX_MEMORY_CAP {
        return Err(memory("overlay spill cap is out of range"));
    }
    if opts.fuel == 0 || opts.fuel > (1_u64 << 40) {
        return Err(Error::new(
            ErrorKind::Limits(LimitKind::Fuel),
            "fuel is outside 1..=2^40",
        ));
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

fn note_open_error(observer: &mut Option<Box<dyn Observer + Send>>, err: &Error) {
    if let ErrorKind::Corruption { page_id } = err.kind
        && let Some(obs) = observer.as_mut()
    {
        obs.on_event(&Event::Corruption { page_id });
    }
}

fn readable(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Expr(_) | Statement::CheckDatabase | Statement::Explain(_)
    )
}

fn outcome_rows(outcome: &Outcome) -> u64 {
    match outcome {
        Outcome::Ack { rows_written } => *rows_written,
        Outcome::Relation(relation) => u64::try_from(relation.len()).unwrap_or(u64::MAX),
    }
}

fn plan_key(statement: &Statement, params: &[crate::value::TypeRef]) -> String {
    let mut key = crate::ast::print::statement_to_string(statement);
    key.push('\0');
    for (index, ty) in params.iter().enumerate() {
        if index > 0 {
            key.push(',');
        }
        key.push_str(&crate::catalog::spell_type(ty));
    }
    key
}

fn elapsed_micros(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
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
    use crate::observe::{Event, Observer};
    use crate::storage::btree;
    use crate::storage::codec::{Layout, decode_tuple};
    use crate::storage::hash;
    use crate::storage::page::Page0;
    use crate::value::{Tuple, Value};
    use std::io::ErrorKind as IoKind;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, mpsc};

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
        assert_eq!(found.len(), 15);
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
            db.backup(&tmp.0.join("copy.rels"))
                .expect_err("backup")
                .kind,
            ErrorKind::Unsupported("read-only")
        ));
        let mut txn = db.begin().expect("read-only begin");
        match &txn.execute_script("CHECK DATABASE;").expect("check")[..] {
            [Outcome::Relation(rel)] => assert!(rel.is_empty()),
            other => panic!("check, got {other:?}"),
        }
        assert!(matches!(
            txn.commit().expect_err("commit").kind,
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
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                create: true,
                fuel: 0,
                ..OpenOptions::default()
            },
        ));
        assert!(matches!(err.kind, ErrorKind::Limits(LimitKind::Fuel)));
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                create: true,
                fuel: (1_u64 << 40) + 1,
                ..OpenOptions::default()
            },
        ));
        assert!(matches!(err.kind, ErrorKind::Limits(LimitKind::Fuel)));
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                create: true,
                sort_memory: 0,
                ..OpenOptions::default()
            },
        ));
        assert!(matches!(err.kind, ErrorKind::Limits(LimitKind::Memory)));
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                create: true,
                sort_memory: MAX_MEMORY_CAP + 1,
                ..OpenOptions::default()
            },
        ));
        assert!(matches!(err.kind, ErrorKind::Limits(LimitKind::Memory)));
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                create: true,
                hash_memory: 0,
                ..OpenOptions::default()
            },
        ));
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Memory));
        assert_eq!(err.message, "hash memory cap is out of range");
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                create: true,
                hash_memory: MAX_MEMORY_CAP + 1,
                ..OpenOptions::default()
            },
        ));
        assert_eq!(err.message, "hash memory cap is out of range");
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                create: true,
                overlay_spill: 0,
                ..OpenOptions::default()
            },
        ));
        assert_eq!(err.message, "overlay spill cap is out of range");
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                create: true,
                overlay_spill: MAX_MEMORY_CAP + 1,
                ..OpenOptions::default()
            },
        ));
        assert_eq!(err.message, "overlay spill cap is out of range");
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

    use crate::ast::{Program, Statement, TypeDef};
    use crate::catalog::load_type_env;
    use crate::error::{ConstraintKind, ErrorKind};
    use crate::exec::interpret::{self, Env};
    use crate::logical::{decode_op, decode_pred};
    use crate::parse::parse_expr;
    use crate::value::{Heading, Ident, RelationValue, TypeRef};

    fn script(src: &str) -> Program {
        Program::parse(src).expect(src)
    }

    fn exec(db: &mut Database, src: &str) -> Vec<Outcome> {
        let program = script(src);
        db.transaction(|txn| txn.execute_ast(&program)).expect(src)
    }

    fn exec_err(db: &mut Database, src: &str) -> Error {
        let program = script(src);
        must_err(db.transaction(|txn| txn.execute_ast(&program)))
    }

    fn query(db: &mut Database, src: &str) -> RelationValue {
        db.transaction(|txn| txn.query(src).and_then(|cursor| cursor.collect()))
            .unwrap_or_else(|err| panic!("{src}\n{err}"))
    }

    fn rows_of(db: &mut Database, root: u32, columns: &[Layout]) -> Vec<Tuple> {
        btree::scan(&mut db.pager, root)
            .expect("scan")
            .into_iter()
            .map(|(_, payload)| decode_tuple(&payload, columns).expect("tuple"))
            .collect()
    }

    fn cell_text(tuple: &Tuple, index: usize) -> String {
        match tuple.values().get(index) {
            Some(Value::Text(text)) => text.clone(),
            other => panic!("text {index}, got {other:?}"),
        }
    }

    fn cell_int(tuple: &Tuple, index: usize) -> i64 {
        match tuple.values().get(index) {
            Some(Value::Int(value)) => *value,
            other => panic!("int {index}, got {other:?}"),
        }
    }

    fn named<'a>(rows: &'a [Tuple], name: &str) -> &'a Tuple {
        rows.iter()
            .find(|row| cell_text(row, 0) == name)
            .unwrap_or_else(|| panic!("missing {name}"))
    }

    fn scalar_rows(db: &mut Database) -> Vec<Tuple> {
        let root = db.pager.header().expect("header").roots.scalar_types;
        rows_of(
            db,
            root,
            &[
                Layout::Text,
                Layout::Int,
                Layout::Text,
                Layout::Int,
                Layout::Text,
                Layout::Int,
                Layout::Int,
            ],
        )
    }

    fn fresh() -> (TempDir, Database) {
        let tmp = TempDir::new();
        let db = Database::open(tmp.0.join("foo.rels"), creating()).expect("create");
        (tmp, db)
    }

    #[test]
    fn ddl_types_roundtrip_and_reject_bad_sums() {
        let (tmp, mut db) = fresh();
        let path = tmp.0.join("foo.rels");
        assert_eq!(db.pager.header().expect("header").schema_version, 0);
        let out = exec(&mut db, "TYPE Qty POSSREP { INT } CONSTRAINT value > 0;");
        assert_eq!(out, vec![Outcome::Ack { rows_written: 0 }]);
        assert_eq!(db.pager.header().expect("header").schema_version, 1);
        exec(&mut db, "TYPE Name POSSREP { TEXT };");
        assert_eq!(db.pager.header().expect("header").schema_version, 2);

        assert_eq!(
            exec_err(
                &mut db,
                "TYPE Box<T> UNION { Hold { value T } } CONSTRAINT TRUE;"
            )
            .kind,
            ErrorKind::Type
        );

        exec(
            &mut db,
            "TYPE Tree<T> UNION { Leaf { value T }, Node { left Tree<T>, right Tree<T> } };",
        );
        let root = db.pager.header().expect("header").roots.variant_fields;
        let fields = rows_of(
            &mut db,
            root,
            &[
                Layout::Text,
                Layout::Text,
                Layout::Int,
                Layout::Text,
                Layout::Text,
                Layout::Text,
            ],
        );
        let tree: Vec<_> = fields
            .iter()
            .filter(|row| cell_text(row, 0) == "Tree")
            .collect();
        assert_eq!(tree.len(), 3);
        let value = tree
            .iter()
            .find(|row| cell_text(row, 3) == "value")
            .expect("value");
        assert_eq!(cell_text(value, 4), "T");
        assert_eq!(cell_text(value, 5), "param");
        let left = tree
            .iter()
            .find(|row| cell_text(row, 3) == "left")
            .expect("left");
        assert_eq!(cell_text(left, 4), "Tree<T>");
        assert_eq!(cell_text(left, 5), "type");
        assert!(
            scalar_rows(&mut db)
                .iter()
                .all(|row| cell_text(row, 0) != "Tree<Int>")
        );

        assert_eq!(
            exec_err(
                &mut db,
                "TYPE Tree2<T> UNION { Leaf { value Tree2<Int> } };"
            )
            .kind,
            ErrorKind::Type
        );
        assert_eq!(
            exec_err(&mut db, "TYPE Box UNION { Hold { value Missing } };").kind,
            ErrorKind::Type
        );
        assert!(
            scalar_rows(&mut db)
                .iter()
                .all(|row| cell_text(row, 0) != "Tree2" && cell_text(row, 0) != "Box")
        );

        drop(db);
        let mut db = Database::open(&path, OpenOptions::default()).expect("reopen");
        let types = crate::catalog::load_type_env(&mut db.pager).expect("types");
        let mut env = Env::with_types(types);
        let ok = parse_expr("RELATION { v Qty } { TUPLE { v Qty(1) } }").expect("parse");
        assert_eq!(interpret::interpret(&mut env, &ok).expect("qty").len(), 1);
        let bad = parse_expr("RELATION { v Qty } { TUPLE { v Qty(-1) } }").expect("parse");
        let err = interpret::interpret(&mut env, &bad).expect_err("neg");
        assert_eq!(
            err.kind,
            ErrorKind::Constraint {
                name: "Qty".to_owned(),
                kind: ConstraintKind::Type,
            }
        );
    }

    #[test]
    fn first_option_use_writes_one_instantiation() {
        let (_tmp, mut db) = fresh();
        exec(&mut db, "RELATION R { v Option<Int> } { KEY { v } };");
        let header = db.pager.header().expect("header");
        assert_eq!(header.schema_version, 1);
        assert_eq!(header.next_type_id, 101);
        let scalars = scalar_rows(&mut db);
        let row = named(&scalars, "Option<Int>");
        assert_eq!(cell_int(row, 1), 100);
        assert_eq!(cell_text(row, 4), "Option");
        assert_eq!(cell_int(row, 3), 0);

        let root = db.pager.header().expect("header").roots.type_args;
        let args = rows_of(&mut db, root, &[Layout::Text, Layout::Int, Layout::Text]);
        let arg = named(&args, "Option<Int>");
        assert_eq!(cell_int(arg, 1), 0);
        assert_eq!(cell_text(arg, 2), "Int");

        let root = db.pager.header().expect("header").roots.variant_fields;
        let fields = rows_of(
            &mut db,
            root,
            &[
                Layout::Text,
                Layout::Text,
                Layout::Int,
                Layout::Text,
                Layout::Text,
                Layout::Text,
            ],
        );
        let some = fields
            .iter()
            .find(|row| cell_text(row, 0) == "Option<Int>" && cell_text(row, 1) == "Some")
            .expect("some");
        assert_eq!(cell_text(some, 3), "value");
        assert_eq!(cell_text(some, 4), "Int");
        assert_eq!(cell_text(some, 5), "type");
    }

    #[test]
    fn drop_type_removes_its_rows_and_its_instantiations() {
        let (_tmp, mut db) = fresh();
        assert_eq!(exec_err(&mut db, "DROP TYPE Option;").kind, ErrorKind::Type);
        exec(&mut db, "TYPE Qty POSSREP { INT };");
        exec(&mut db, "TYPE Box UNION { Hold { value Qty } };");
        assert_eq!(exec_err(&mut db, "DROP TYPE Qty;").kind, ErrorKind::Type);
        exec(&mut db, "DROP TYPE Box;");
        exec(&mut db, "DROP TYPE Qty;");
        assert!(
            scalar_rows(&mut db)
                .iter()
                .all(|row| cell_text(row, 0) != "Qty" && cell_text(row, 0) != "Box")
        );

        exec(
            &mut db,
            "TYPE Tree<T> UNION { Leaf { value T }, Node { left Tree<T>, right Tree<T> } };",
        );
        exec(&mut db, "RELATION R { v Tree<Int> } { KEY { v } };");
        assert!(
            scalar_rows(&mut db)
                .iter()
                .any(|row| cell_text(row, 0) == "Tree<Int>")
        );
        assert_eq!(exec_err(&mut db, "DROP TYPE Tree;").kind, ErrorKind::Type);
        exec(&mut db, "DROP RELATION R;");
        exec(&mut db, "DROP TYPE Tree;");
        assert!(scalar_rows(&mut db).iter().all(|row| {
            let name = cell_text(row, 0);
            name != "Tree" && name != "Tree<Int>"
        }));
        let root = db.pager.header().expect("header").roots.variants;
        let variants = rows_of(&mut db, root, &[Layout::Text, Layout::Text, Layout::Int]);
        assert!(
            variants
                .iter()
                .all(|row| cell_text(row, 0) != "Tree" && cell_text(row, 0) != "Tree<Int>")
        );
    }

    #[test]
    fn relations_views_indexes_constraints_and_rename() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { id Int, name Text } { KEY { id }, KEY { name } };",
        );
        exec(&mut db, "RELATION T { id Int } { KEY { id } };");
        exec(&mut db, "RELATION SP { pno Int } { KEY { pno } };");
        exec(&mut db, "INDEX sp_pno ON SP { pno };");
        exec(&mut db, "CONSTRAINT fk (S { id }) SUBSET_OF (T { id });");
        exec(&mut db, "VIEW v AS S;");

        let root = db.pager.header().expect("header").roots.relations;
        let rels = rows_of(
            &mut db,
            root,
            &[Layout::Text, Layout::Int, Layout::Text, Layout::Int],
        );
        let view = named(&rels, "v");
        assert_eq!(cell_text(view, 2), "view");
        assert_eq!(cell_int(view, 3), 0);

        let root = db.pager.header().expect("header").roots.views;
        let views = rows_of(&mut db, root, &[Layout::Text, Layout::Bytes, Layout::Text]);
        match named(&views, "v").values().get(1) {
            Some(Value::Bytes(bytes)) => decode_op(bytes).expect("view blob"),
            other => panic!("view bound, got {other:?}"),
        };

        let root = db.pager.header().expect("header").roots.constraints;
        let constraints = rows_of(
            &mut db,
            root,
            &[Layout::Text, Layout::Int, Layout::Bytes, Layout::Text],
        );
        match named(&constraints, "fk").values().get(2) {
            Some(Value::Bytes(bytes)) => decode_pred(bytes).expect("constraint blob"),
            other => panic!("constraint bound, got {other:?}"),
        };

        let root = db.pager.header().expect("header").roots.indexes;
        let indexes = rows_of(
            &mut db,
            root,
            &[
                Layout::Text,
                Layout::Int,
                Layout::Text,
                Layout::Int,
                Layout::Bool,
                Layout::Bool,
                Layout::Bool,
            ],
        );
        let index = named(&indexes, "sp_pno");
        assert!(!matches!(index.values().get(4), Some(Value::Bool(true))));
        assert!(!matches!(index.values().get(5), Some(Value::Bool(true))));
        assert!(!matches!(index.values().get(6), Some(Value::Bool(true))));

        let root = db.pager.header().expect("header").roots.keys;
        let keys = rows_of(
            &mut db,
            root,
            &[Layout::Text, Layout::Text, Layout::Bool, Layout::Int],
        );
        let mut s_keys: Vec<_> = keys
            .iter()
            .filter(|row| cell_text(row, 0) == "S")
            .map(|row| cell_text(row, 1))
            .collect();
        s_keys.sort();
        assert_eq!(s_keys, vec!["key_0".to_owned(), "key_1".to_owned()]);
        assert_eq!(
            keys.iter().filter(|row| cell_text(row, 0) == "SP").count(),
            1
        );

        let mut txn = db.begin().expect("begin");
        txn.insert(
            "S",
            &Tuple::new(vec![Value::Int(1), Value::Text("a".to_owned())]),
        )
        .expect("inclusion is not enforced");
        txn.rollback().expect("rollback");

        let mut txn = db.begin().expect("begin");
        txn.insert(
            "S",
            &Tuple::new(vec![Value::Int(1), Value::Text("a".to_owned())]),
        )
        .expect("insert");
        let err = must_err(txn.insert(
            "S",
            &Tuple::new(vec![Value::Int(2), Value::Text("a".to_owned())]),
        ));
        assert_eq!(
            err.kind,
            ErrorKind::Constraint {
                name: "S_key_1".to_owned(),
                kind: ConstraintKind::Key,
            }
        );
        txn.rollback().expect("rollback");

        assert_eq!(
            exec_err(&mut db, "DROP INDEX S_key_0;").kind,
            ErrorKind::Type
        );
        assert_eq!(
            exec_err(&mut db, "INDEX v_id ON v { id };").kind,
            ErrorKind::Type
        );
        assert_eq!(exec_err(&mut db, "DROP RELATION v;").kind, ErrorKind::Type);
        exec(&mut db, "DROP VIEW v;");
        let root = db.pager.header().expect("header").roots.relations;
        let rels = rows_of(
            &mut db,
            root,
            &[Layout::Text, Layout::Int, Layout::Text, Layout::Int],
        );
        assert!(rels.iter().all(|row| cell_text(row, 0) != "v"));
        let root = db.pager.header().expect("header").roots.views;
        let views = rows_of(&mut db, root, &[Layout::Text, Layout::Bytes, Layout::Text]);
        assert!(views.is_empty());

        assert_eq!(exec_err(&mut db, "DROP RELATION S;").kind, ErrorKind::Type);
        assert_eq!(
            exec_err(&mut db, "RELATION sys.Foo { id Int } { KEY { id } };").kind,
            ErrorKind::Type
        );
        assert_eq!(
            exec_err(&mut db, "RENAME RELATION T TO sys.Foo;").kind,
            ErrorKind::Type
        );
        exec(&mut db, "RENAME RELATION T TO Supplier;");
        let mut txn = db.begin().expect("begin");
        txn.insert("Supplier", &Tuple::new(vec![Value::Int(7)]))
            .expect("insert");
        assert_eq!(txn.scan("Supplier").expect("scan").len(), 1);
        assert_eq!(must_err(txn.scan("T")).kind, ErrorKind::Type);
        txn.rollback().expect("rollback");

        match &exec(&mut db, "CHECK DATABASE;")[..] {
            [Outcome::Relation(rel)] => assert!(rel.is_empty(), "{rel:?}"),
            other => panic!("check, got {other:?}"),
        }
        assert_eq!(
            exec_err(&mut db, "EXPLAIN CHECK DATABASE;").kind,
            ErrorKind::Unsupported("explain")
        );
        exec(&mut db, "INSERT Supplier RELATION { TUPLE { id 1 } };");
        assert_eq!(
            exec(
                &mut db,
                "INSERT S RELATION { id Int, name Text } { TUPLE { id 1, name \"a\" } };"
            ),
            vec![Outcome::Ack { rows_written: 1 }]
        );
        match &exec(&mut db, "S;")[..] {
            [Outcome::Relation(rel)] => assert_eq!(rel.len(), 1),
            other => panic!("query, got {other:?}"),
        }

        let mut txn = db.begin().expect("begin");
        let empty = txn
            .execute_ast(&Program {
                statements: Vec::new(),
            })
            .expect("empty");
        assert!(empty.is_empty());
        let err = must_err(txn.execute_ast(&Program {
            statements: vec![Statement::SetUserVersion(-1)],
        }));
        assert_eq!(err.kind, ErrorKind::Type);
        let err = must_err(txn.execute_ast(&Program {
            statements: vec![Statement::TypeDef(TypeDef::Possrep {
                name: Ident::new("sys.Qty").expect("name"),
                rep: TypeRef::named(Ident::builtin("Int")),
                constraint: None,
            })],
        }));
        assert_eq!(err.kind, ErrorKind::Type);
        txn.rollback().expect("rollback");
    }

    #[test]
    fn user_version_persists_across_reopen() {
        let (tmp, mut db) = fresh();
        let path = tmp.0.join("foo.rels");
        exec(&mut db, "SET USER_VERSION 3;");
        assert_eq!(db.pager.header().expect("header").user_version, 3);
        assert_eq!(db.pager.header().expect("header").schema_version, 1);
        drop(db);
        let mut db = Database::open(&path, OpenOptions::default()).expect("reopen");
        assert_eq!(db.pager.header().expect("header").user_version, 3);
    }

    #[test]
    fn a_failed_statement_keeps_earlier_work_until_rollback() {
        let (_tmp, mut db) = fresh();
        let mut txn = db.begin().expect("begin");
        txn.execute_ast(&script("RELATION Marker { id Int } { KEY { id } };"))
            .expect("marker");
        txn.insert("Marker", &Tuple::new(vec![Value::Int(1)]))
            .expect("row");
        let err =
            must_err(txn.execute_ast(&script("TYPE Tree<T> UNION { Leaf { value Tree<Int> } };")));
        assert_eq!(err.kind, ErrorKind::Type);
        assert_eq!(txn.scan("Marker").expect("visible").len(), 1);
        txn.rollback().expect("rollback");

        let mut txn = db.begin().expect("begin");
        assert_eq!(must_err(txn.scan("Marker")).kind, ErrorKind::Type);
        txn.rollback().expect("end");
        assert_eq!(
            exec_err(&mut db, "TYPE Tree<T> UNION { Leaf { value Tree<Int> } };").kind,
            ErrorKind::Type
        );
        assert!(
            scalar_rows(&mut db)
                .iter()
                .all(|row| cell_text(row, 0) != "Tree")
        );
    }

    fn heading(pairs: Vec<(&str, TypeRef)>) -> Heading {
        Heading::try_new(
            pairs
                .into_iter()
                .map(|(name, ty)| (Ident::new(name).expect(name), ty))
                .collect(),
        )
        .expect("heading")
    }

    fn int_ty() -> TypeRef {
        TypeRef::named(Ident::builtin("Int"))
    }

    fn text_ty() -> TypeRef {
        TypeRef::named(Ident::builtin("Text"))
    }

    fn bool_ty() -> TypeRef {
        TypeRef::named(Ident::builtin("Bool"))
    }

    fn agree(txn: &mut Txn<'_>, env: &mut Env, src: &str) -> RelationValue {
        let expr = parse_expr(src).expect(src);
        let expected = interpret::interpret(env, &expr).expect(src);
        let got = txn.query_ast(&expr).expect(src).collect().expect(src);
        assert_eq!(got, expected, "{src}");
        got
    }

    fn agree_outcome(txn: &mut Txn<'_>, env: &mut Env, src: &str) {
        let expr = parse_expr(src).expect(src);
        let expected = interpret::interpret(env, &expr);
        let got = txn.query_ast(&expr).and_then(|cursor| cursor.collect());
        match (expected, got) {
            (Ok(left), Ok(right)) => assert_eq!(left, right, "{src}"),
            (Err(left), Err(right)) => assert_eq!(left.kind, right.kind, "{src}"),
            (Ok(_), Err(err)) => panic!("{src} executor failed: {err:?}"),
            (Err(err), Ok(_)) => panic!("{src} executor succeeded, oracle: {err:?}"),
        }
    }

    #[test]
    fn scans_restricts_and_projects_match_the_interpreter() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { id Int, city Text } { KEY { id } };
             INDEX S_city ON S { city };
             RELATION T { a Int, b Int } { KEY { a, b } };
             VIEW v AS S { city };",
        );
        let s_rows = vec![
            Tuple::new(vec![Value::Int(1), Value::Text("a".into())]),
            Tuple::new(vec![Value::Int(2), Value::Text("a".into())]),
            Tuple::new(vec![Value::Int(3), Value::Text("c".into())]),
        ];
        let t_rows = vec![
            Tuple::new(vec![Value::Int(1), Value::Int(10)]),
            Tuple::new(vec![Value::Int(1), Value::Int(20)]),
            Tuple::new(vec![Value::Int(2), Value::Int(0)]),
        ];
        let types = load_type_env(&mut db.pager).expect("types");
        let mut env = Env::with_types(types);
        env.insert_rel(
            "S",
            RelationValue::try_new(
                heading(vec![("id", int_ty()), ("city", text_ty())]),
                s_rows.clone(),
            )
            .expect("S"),
        )
        .expect("S");
        env.insert_rel(
            "T",
            RelationValue::try_new(
                heading(vec![("a", int_ty()), ("b", int_ty())]),
                t_rows.clone(),
            )
            .expect("T"),
        )
        .expect("T");
        let mut txn = db.begin().expect("begin");
        for row in &s_rows {
            txn.insert("S", row).expect("S");
        }
        for row in &t_rows {
            txn.insert("T", row).expect("T");
        }
        agree(&mut txn, &mut env, "S");
        agree(&mut txn, &mut env, "S WHERE id = 2");
        agree(&mut txn, &mut env, "S WHERE id > 1");
        agree(&mut txn, &mut env, "S WHERE id <> 2");
        agree(&mut txn, &mut env, "S WHERE city = \"a\"");
        agree(&mut txn, &mut env, "S WHERE city >= \"c\"");
        agree(&mut txn, &mut env, "S { city }");
        agree(&mut txn, &mut env, "T WHERE a = 1");
        agree(&mut txn, &mut env, "T WHERE a > 1");
        agree(&mut txn, &mut env, "TABLE_DEE");
        agree(&mut txn, &mut env, "S WHERE id = 99");
        agree(&mut txn, &mut env, "S JOIN S");
        agree(&mut txn, &mut env, "S JOIN T");
        agree(&mut txn, &mut env, "S TIMES T");
        agree(&mut txn, &mut env, "S JOIN TABLE_DEE");
        agree(&mut txn, &mut env, "TABLE_DEE JOIN S");
        agree(&mut txn, &mut env, "S JOIN TABLE_DUM");
        agree(&mut txn, &mut env, "TABLE_DUM JOIN S");
        agree(&mut txn, &mut env, "S UNION S");
        agree(&mut txn, &mut env, "S MINUS S");
        agree(&mut txn, &mut env, "S INTERSECT S");
        agree(&mut txn, &mut env, "S UNION (S { city, id })");
        agree(&mut txn, &mut env, "S MINUS (S { city, id })");
        agree(&mut txn, &mut env, "S INTERSECT (S { city, id })");
        let mut streamed = 0;
        let mut cur = txn.query("S { city }").expect("project");
        assert_eq!(
            cur.heading()
                .attrs()
                .iter()
                .map(|attr| attr.name.as_str())
                .collect::<Vec<_>>(),
            ["city"]
        );
        while cur.next().expect("next").is_some() {
            streamed += 1;
        }
        drop(cur);
        assert_eq!(streamed, 2);
        let view = txn.query("v").expect("view").collect().expect("view");
        let projected = txn
            .query("S { city }")
            .expect("project")
            .collect()
            .expect("project");
        assert_eq!(view, projected);
        agree(&mut txn, &mut env, "S EXTEND { n := 1 }");
        agree(&mut txn, &mut env, "S EXTEND { n := id, m := id }");
        agree(&mut txn, &mut env, "S GROUP { city } AS g");
        txn.rollback().expect("end");
    }

    fn row(values: Vec<Value>) -> Tuple {
        Tuple::new(values)
    }

    fn text(value: &str) -> Value {
        Value::Text(value.to_owned())
    }

    fn load(txn: &mut Txn<'_>, name: &str, rows: &[Tuple]) {
        for tuple in rows {
            txn.insert(name, tuple).expect(name);
        }
    }

    #[test]
    fn joins_and_set_operators_match_the_interpreter() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { sno Text, city Text, status Int } { KEY { sno } };
             RELATION SP { sno Text, qty Int } { KEY { sno, qty } };
             RELATION P { id Int, city Text } { KEY { id } };
             RELATION Q { city Text, n Int } { KEY { n } };",
        );
        let s_rows = vec![
            row(vec![text("S1"), text("London"), Value::Int(20)]),
            row(vec![text("S2"), text("Paris"), Value::Int(10)]),
            row(vec![text("S3"), text("London"), Value::Int(30)]),
        ];
        let sp_rows = vec![
            row(vec![text("S1"), Value::Int(300)]),
            row(vec![text("S1"), Value::Int(200)]),
            row(vec![text("S2"), Value::Int(100)]),
            row(vec![text("S4"), Value::Int(50)]),
        ];
        let p_rows = vec![
            row(vec![Value::Int(1), text("London")]),
            row(vec![Value::Int(2), text("Paris")]),
        ];
        let q_rows = vec![
            row(vec![text("London"), Value::Int(7)]),
            row(vec![text("Oslo"), Value::Int(8)]),
        ];
        let types = load_type_env(&mut db.pager).expect("types");
        let mut env = Env::with_types(types);
        env.insert_rel(
            "S",
            RelationValue::try_new(
                heading(vec![
                    ("sno", text_ty()),
                    ("city", text_ty()),
                    ("status", int_ty()),
                ]),
                s_rows.clone(),
            )
            .expect("S"),
        )
        .expect("S");
        env.insert_rel(
            "SP",
            RelationValue::try_new(
                heading(vec![("sno", text_ty()), ("qty", int_ty())]),
                sp_rows.clone(),
            )
            .expect("SP"),
        )
        .expect("SP");
        env.insert_rel(
            "P",
            RelationValue::try_new(
                heading(vec![("id", int_ty()), ("city", text_ty())]),
                p_rows.clone(),
            )
            .expect("P"),
        )
        .expect("P");
        env.insert_rel(
            "Q",
            RelationValue::try_new(
                heading(vec![("city", text_ty()), ("n", int_ty())]),
                q_rows.clone(),
            )
            .expect("Q"),
        )
        .expect("Q");
        let mut txn = db.begin().expect("begin");
        load(&mut txn, "S", &s_rows);
        load(&mut txn, "SP", &sp_rows);
        load(&mut txn, "P", &p_rows);
        load(&mut txn, "Q", &q_rows);
        agree(
            &mut txn,
            &mut env,
            "((S WHERE status >= 20) JOIN SP) { sno, qty }",
        );
        agree(&mut txn, &mut env, "S MATCHING SP");
        agree(&mut txn, &mut env, "S NOT MATCHING SP");
        agree(&mut txn, &mut env, "P JOIN Q");
        agree(
            &mut txn,
            &mut env,
            "((S WHERE NOT (status < 0)) JOIN (SP WHERE NOT (qty < 0))) { sno, qty }",
        );
        agree(&mut txn, &mut env, "S UNION (S { status, city, sno })");
        agree(&mut txn, &mut env, "S MINUS (S { status, city, sno })");
        agree(&mut txn, &mut env, "S INTERSECT (S { status, city, sno })");
        agree(&mut txn, &mut env, "SP UNION SP");
        agree(&mut txn, &mut env, "SP MINUS (SP WHERE qty = 50)");
        agree(&mut txn, &mut env, "SP INTERSECT (SP WHERE sno = \"S1\")");
        txn.rollback().expect("end");
    }

    #[test]
    fn a_fault_on_either_join_input_is_reported() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { sno Text, city Text } { KEY { sno } };
             RELATION E { city Text, n Int } { KEY { n } };
             RELATION P { id Int, city Text } { KEY { id } };
             RELATION Q { city Text, n Int } { KEY { n } };",
        );
        let mut txn = db.begin().expect("begin");
        txn.insert("S", &row(vec![text("S1"), text("London")]))
            .expect("S");
        txn.insert("P", &row(vec![Value::Int(1), text("London")]))
            .expect("P");
        txn.insert("Q", &row(vec![text("London"), Value::Int(7)]))
            .expect("Q");
        for src in [
            "(S WHERE 1 / 0 = 0) JOIN E",
            "E JOIN (S WHERE 1 / 0 = 0)",
            "(P WHERE 1 / 0 = 0) JOIN Q",
            "Q JOIN (P WHERE 1 / 0 = 0)",
        ] {
            let err = must_err(txn.query(src).expect(src).collect());
            assert_eq!(err.kind, ErrorKind::Arithmetic, "{src}");
        }
        txn.rollback().expect("end");
    }

    #[test]
    fn hash_memory_spills_a_join_and_a_scan_still_runs() {
        let tmp = TempDir::new();
        let mut db = Database::open(
            tmp.0.join("foo.rels"),
            OpenOptions {
                create: true,
                hash_memory: 1,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(
            &mut db,
            "RELATION P { id Int, city Text } { KEY { id } };
             RELATION Q { city Text, n Int } { KEY { n } };",
        );
        let mut txn = db.begin().expect("begin");
        txn.insert("P", &row(vec![Value::Int(1), text("London")]))
            .expect("P");
        txn.insert("Q", &row(vec![text("London"), Value::Int(7)]))
            .expect("Q");
        assert_eq!(
            txn.query("P").expect("scan").collect().expect("scan").len(),
            1
        );
        let joined = txn
            .query("P JOIN Q")
            .expect("join")
            .collect()
            .expect("join");
        assert_eq!(joined.len(), 1);
        assert!(temp_runs(&tmp.0).is_empty());
        assert_eq!(
            txn.query("Q").expect("scan").collect().expect("scan").len(),
            1
        );
        txn.rollback().expect("end");
    }

    #[test]
    fn hash_spill_matches_a_full_memory_run() {
        let schema = "RELATION P { id Int, city Text } { KEY { id } };
             RELATION Q { city Text, n Int } { KEY { n } };";
        let sources = [
            "P JOIN Q",
            "P MATCHING Q",
            "P NOT MATCHING Q",
            "SUMMARIZE P BY { city } : { n := COUNT() }",
            "P { city } UNION Q { city }",
            "P { city } MINUS Q { city }",
            "P { city } INTERSECT Q { city }",
            "P GROUP { city } AS g",
        ];
        let p_rows = [
            row(vec![Value::Int(1), text("London")]),
            row(vec![Value::Int(2), text("Paris")]),
        ];
        let q_rows = [
            row(vec![text("London"), Value::Int(7)]),
            row(vec![text("Paris"), Value::Int(8)]),
        ];
        for src in sources {
            let wide = spill_case(schema, &p_rows, &q_rows, src, None);
            let tight = spill_case(schema, &p_rows, &q_rows, src, Some(1));
            assert_eq!(wide.relation, tight.relation, "{src}");
            assert_eq!(wide.fuel, tight.fuel, "{src}");
            assert!(tight.temps_after.is_empty(), "{src}");
        }
        let joined = spill_case(schema, &p_rows, &q_rows, "P JOIN Q", Some(1));
        assert!(joined.temps_during);
        assert!(joined.temps_after.is_empty());

        let same_p = [
            row(vec![Value::Int(1), text("London")]),
            row(vec![Value::Int(2), text("London")]),
        ];
        let same_q = [
            row(vec![text("London"), Value::Int(7)]),
            row(vec![text("London"), Value::Int(8)]),
        ];
        for src in [
            "P JOIN Q",
            "SUMMARIZE P BY { city } : { n := COUNT() }",
            "P GROUP { id } AS g",
        ] {
            let err = spill_err(schema, &same_p, &same_q, src);
            assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Memory), "{src}");
            assert_eq!(err.message, "hash memory is exhausted", "{src}");
        }
    }

    struct SpillRun {
        relation: RelationValue,
        fuel: u64,
        temps_during: bool,
        temps_after: Vec<PathBuf>,
    }

    fn spill_case(
        schema: &str,
        p_rows: &[Tuple],
        q_rows: &[Tuple],
        src: &str,
        hash_memory: Option<usize>,
    ) -> SpillRun {
        let tmp = TempDir::new();
        let mut options = OpenOptions {
            create: true,
            ..OpenOptions::default()
        };
        if let Some(hash_memory) = hash_memory {
            options.hash_memory = hash_memory;
        }
        let mut db = Database::open(tmp.0.join("foo.rels"), options).expect("create");
        exec(&mut db, schema);
        let mut txn = db.begin().expect("begin");
        for tuple in p_rows {
            txn.insert("P", tuple).expect("P");
        }
        for tuple in q_rows {
            txn.insert("Q", tuple).expect("Q");
        }
        let mut cur = txn.query(src).expect(src);
        let mut rows = Vec::new();
        let mut temps_during = false;
        loop {
            match cur.next().expect(src) {
                Some(tuple) => {
                    if !temps_during {
                        temps_during = !temp_runs(&tmp.0).is_empty();
                    }
                    rows.push(tuple);
                }
                None => break,
            }
        }
        if rows.is_empty() {
            temps_during = !temp_runs(&tmp.0).is_empty();
        }
        let relation = RelationValue::try_new(cur.heading().clone(), rows).expect(src);
        let fuel = cur.fuel_spent();
        drop(cur);
        let temps_after = temp_runs(&tmp.0);
        txn.rollback().expect("end");
        SpillRun {
            relation,
            fuel,
            temps_during,
            temps_after,
        }
    }

    fn spill_err(schema: &str, p_rows: &[Tuple], q_rows: &[Tuple], src: &str) -> Error {
        let tmp = TempDir::new();
        let mut db = Database::open(
            tmp.0.join("foo.rels"),
            OpenOptions {
                create: true,
                hash_memory: 1,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(&mut db, schema);
        let mut txn = db.begin().expect("begin");
        for tuple in p_rows {
            txn.insert("P", tuple).expect("P");
        }
        for tuple in q_rows {
            txn.insert("Q", tuple).expect("Q");
        }
        let err = must_err(txn.query(src).expect(src).collect());
        assert!(temp_runs(&tmp.0).is_empty(), "{src}");
        txn.rollback().expect("end");
        err
    }

    #[test]
    fn fuel_stops_a_cartesian_product() {
        let tmp = TempDir::new();
        let mut db = Database::open(
            tmp.0.join("foo.rels"),
            OpenOptions {
                create: true,
                fuel: 8,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(
            &mut db,
            "RELATION A { a Int } { KEY { a } };
             RELATION B { b Int } { KEY { b } };",
        );
        let mut txn = db.begin().expect("begin");
        for id in 1..=3 {
            txn.insert("A", &row(vec![Value::Int(id)])).expect("A");
            txn.insert("B", &row(vec![Value::Int(id)])).expect("B");
        }
        let mut cur = txn.query("A JOIN B").expect("product");
        let mut yielded = 0;
        let err = loop {
            match cur.next() {
                Ok(Some(_)) => yielded += 1,
                Ok(None) => panic!("product finished inside the fuel cap"),
                Err(err) => break err,
            }
        };
        assert!(yielded >= 1);
        assert!(yielded < 9);
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Fuel));
        drop(cur);
        txn.rollback().expect("end");
    }

    #[test]
    fn extend_and_summarize_match_the_interpreter() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { id Int, city Text, status Int, ok Bool } { KEY { id } };
             RELATION E { id Int, city Text, status Int, ok Bool } { KEY { id } };",
        );
        let s_rows = vec![
            row(vec![
                Value::Int(1),
                text("London"),
                Value::Int(20),
                Value::Bool(true),
            ]),
            row(vec![
                Value::Int(2),
                text("Paris"),
                Value::Int(10),
                Value::Bool(false),
            ]),
            row(vec![
                Value::Int(3),
                text("London"),
                Value::Int(30),
                Value::Bool(true),
            ]),
        ];
        let types = load_type_env(&mut db.pager).expect("types");
        let mut env = Env::with_types(types);
        let heading = heading(vec![
            ("id", int_ty()),
            ("city", text_ty()),
            ("status", int_ty()),
            ("ok", bool_ty()),
        ]);
        env.insert_rel(
            "S",
            RelationValue::try_new(heading.clone(), s_rows.clone()).expect("S"),
        )
        .expect("S");
        env.insert_rel("E", RelationValue::try_new(heading, Vec::new()).expect("E"))
            .expect("E");
        let mut txn = db.begin().expect("begin");
        load(&mut txn, "S", &s_rows);
        for src in [
            "S EXTEND { n := status + 1 }",
            "S EXTEND { n := status } EXTEND { m := n + 1 }",
            "S EXTEND { n := 1, m := status }",
            "SUMMARIZE S BY { id } : { n := COUNT(), total := SUM(status), lo := MIN(status), hi := MAX(status) }",
            "SUMMARIZE S BY { city } : { n := COUNT(), `top` := MAX(status), bot := MIN(status) }",
            "SUMMARIZE S : { n := COUNT(), a := AND(ok), o := OR(ok) }",
            "SUMMARIZE S BY { city } : { lo := MIN(id), hi := MAX(id) }",
            "SUMMARIZE E : { n := COUNT() }",
            "SUMMARIZE E BY { city } : { n := COUNT() }",
            "SUMMARIZE E BY { id } : { total := SUM(status) }",
            "E EXTEND { n := 1 / 0 }",
            "(E EXTEND { n := 1 / 0 }) JOIN TABLE_DUM",
            "SUMMARIZE E BY { id } : { total := SUM(1 / 0) }",
            "(S EXTEND { n := 1 / 0 }) JOIN TABLE_DUM",
            "SUMMARIZE E : { total := SUM(status) }",
            "SUMMARIZE S : { total := SUM(1 / 0) }",
            "SUMMARIZE S BY { city } : { total := SUM(1 / 0) }",
        ] {
            agree_outcome(&mut txn, &mut env, src);
        }
        txn.rollback().expect("end");
    }

    #[test]
    fn hash_memory_spills_a_grouped_summarize() {
        let tmp = TempDir::new();
        let mut db = Database::open(
            tmp.0.join("foo.rels"),
            OpenOptions {
                create: true,
                hash_memory: 1,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(&mut db, "RELATION P { id Int, city Text } { KEY { id } };");
        let mut txn = db.begin().expect("begin");
        txn.insert("P", &row(vec![Value::Int(1), text("London")]))
            .expect("P");
        let rows = txn
            .query("SUMMARIZE P BY { city } : { n := COUNT() }")
            .expect("open")
            .collect()
            .expect("summarize");
        assert_eq!(rows.len(), 1);
        assert!(temp_runs(&tmp.0).is_empty());
        txn.rollback().expect("end");
    }

    #[test]
    fn fuel_stops_a_summarize_after_a_group_is_yielded() {
        let tmp = TempDir::new();
        let mut db = Database::open(
            tmp.0.join("foo.rels"),
            OpenOptions {
                create: true,
                fuel: 4,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(&mut db, "RELATION S { id Int } { KEY { id } };");
        let mut txn = db.begin().expect("begin");
        for id in 1..=3 {
            txn.insert("S", &row(vec![Value::Int(id)])).expect("S");
        }
        let mut cur = txn
            .query("SUMMARIZE S BY { id } : { n := COUNT() }")
            .expect("summarize");
        let mut yielded = 0;
        let err = loop {
            match cur.next() {
                Ok(Some(_)) => yielded += 1,
                Ok(None) => panic!("summarize finished inside the fuel cap"),
                Err(err) => break err,
            }
        };
        assert!(yielded >= 1);
        assert!(yielded < 3);
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Fuel));
        drop(cur);
        txn.rollback().expect("end");
    }

    #[test]
    fn group_ungroup_wrap_and_with_match_the_interpreter() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { id Int, city Text } { KEY { id } };
             RELATION E { id Int, city Text } { KEY { id } };",
        );
        let s_rows = vec![
            row(vec![Value::Int(1), text("a")]),
            row(vec![Value::Int(2), text("a")]),
            row(vec![Value::Int(3), text("c")]),
        ];
        let types = load_type_env(&mut db.pager).expect("types");
        let mut env = Env::with_types(types);
        let s_heading = heading(vec![("id", int_ty()), ("city", text_ty())]);
        env.insert_rel(
            "S",
            RelationValue::try_new(s_heading.clone(), s_rows.clone()).expect("S"),
        )
        .expect("S");
        env.insert_rel("E", RelationValue::try_new(s_heading, []).expect("E"))
            .expect("E");
        let mut txn = db.begin().expect("begin");
        load(&mut txn, "S", &s_rows);
        for src in [
            "S GROUP { city } AS g",
            "S GROUP { city } AS g UNGROUP g",
            "S GROUP { id, city } AS g",
            "(S WHERE id = 99) GROUP { id, city } AS g",
            "(S WHERE id = 99) GROUP { city } AS g",
            "E GROUP { id, city } AS g",
            "E GROUP { city } AS g",
            "S WRAP { city } AS t",
            "S WRAP { city } AS t UNWRAP t",
            "E WRAP { city } AS t",
            "WITH a := S : a",
            "WITH a := S : a UNION a",
            "WITH a := S : WITH b := a : b UNION b",
        ] {
            agree(&mut txn, &mut env, src);
        }
        let grouped = agree(&mut txn, &mut env, "S GROUP { city } AS g UNGROUP g");
        let original = agree(&mut txn, &mut env, "S");
        assert_eq!(grouped, original);
        agree_outcome(
            &mut txn,
            &mut env,
            "WITH a := (S WHERE 1 / 0 = 0) : TABLE_DUM",
        );
        txn.rollback().expect("end");
    }

    #[test]
    fn nested_values_roundtrip_through_a_base_relation() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION N { id Int, g RELATION { city Text } } { KEY { id } };
             RELATION W { id Int, t TUPLE { city Text } } { KEY { id } };",
        );
        let city = heading(vec![("city", text_ty())]);
        let london = RelationValue::try_new(
            city.clone(),
            [row(vec![text("London")]), row(vec![text("Paris")])],
        )
        .expect("cities");
        let empty = RelationValue::try_new(city.clone(), []).expect("empty");
        let n_rows = vec![
            row(vec![Value::Int(1), Value::Relation(london)]),
            row(vec![Value::Int(2), Value::Relation(empty)]),
        ];
        let w_rows = vec![row(vec![
            Value::Int(1),
            Value::Tuple(Tuple::new(vec![text("London")])),
        ])];
        let types = load_type_env(&mut db.pager).expect("types");
        let mut env = Env::with_types(types);
        env.insert_rel(
            "N",
            RelationValue::try_new(
                heading(vec![
                    ("id", int_ty()),
                    ("g", TypeRef::Relation(city.clone())),
                ]),
                n_rows.clone(),
            )
            .expect("N"),
        )
        .expect("N");
        env.insert_rel(
            "W",
            RelationValue::try_new(
                heading(vec![("id", int_ty()), ("t", TypeRef::Tuple(city))]),
                w_rows.clone(),
            )
            .expect("W"),
        )
        .expect("W");
        let mut txn = db.begin().expect("begin");
        load(&mut txn, "N", &n_rows);
        load(&mut txn, "W", &w_rows);
        agree(&mut txn, &mut env, "N");
        agree(&mut txn, &mut env, "N UNGROUP g");
        agree(&mut txn, &mut env, "W");
        agree(&mut txn, &mut env, "W UNWRAP t");
        txn.rollback().expect("end");
    }

    fn pages(db: &mut Database) -> u32 {
        db.pager.header().expect("header").page_count
    }

    fn relation_root(db: &mut Database, name: &str) -> u32 {
        let root = db.pager.header().expect("header").roots.relations;
        let columns = [Layout::Text, Layout::Int, Layout::Text, Layout::Int];
        for (_, payload) in btree::scan(&mut db.pager, root).expect("catalog") {
            let tuple = decode_tuple(&payload, &columns).expect("tuple");
            if cell_text(&tuple, 0) == name {
                return u32::try_from(cell_int(&tuple, 3)).expect("root");
            }
        }
        panic!("missing {name}");
    }

    fn clustered_payload(db: &mut Database, name: &str, key: i64) -> Vec<u8> {
        let root = relation_root(db, name);
        let encoded = crate::storage::codec::encode_tuple_key(&[Value::Int(key)]).expect("key");
        btree::get(&mut db.pager, root, &encoded)
            .expect("get")
            .expect("payload")
    }

    fn text_parts(body: &str) -> Value {
        Value::Relation(
            RelationValue::try_new(
                heading(vec![("body", text_ty())]),
                [Tuple::new([Value::Text(body.to_owned())])],
            )
            .expect("parts"),
        )
    }

    /// Smallest `n` for which `build(n)` does not fit inline, plus that tuple.
    fn first_spilled(build: impl Fn(usize) -> Tuple) -> (Tuple, Tuple) {
        let mut n = crate::limits::MAX_TUPLE_BYTES.saturating_sub(128);
        loop {
            let over = build(n);
            if crate::storage::codec::encode_tuple(&over).is_err() {
                let inline = build(n - 1);
                assert!(
                    crate::storage::codec::encode_tuple(&inline).is_ok(),
                    "inline neighbor should fit"
                );
                return (inline, over);
            }
            n += 1;
            assert!(n < crate::limits::MAX_TUPLE_BYTES, "no spill boundary");
        }
    }

    #[test]
    fn a_nested_relation_past_one_mib_is_its_own_tree() {
        let (tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION N {
                id Int,
                parts RELATION { body Text },
                extra RELATION { n Int }
             } { KEY { id } };
             RELATION T { id Int, body Text } { KEY { id } };",
        );
        let parts_heading = heading(vec![("body", text_ty())]);
        let extra_heading = heading(vec![("n", int_ty())]);
        let columns = vec![
            Layout::Int,
            Layout::Relation {
                heading: parts_heading.clone(),
                columns: vec![Layout::Text],
            },
            Layout::Relation {
                heading: extra_heading.clone(),
                columns: vec![Layout::Int],
            },
        ];
        let empty = RelationValue::try_new(extra_heading.clone(), []).expect("empty");
        let stored_heading = heading(vec![
            ("id", int_ty()),
            ("parts", TypeRef::Relation(parts_heading)),
            ("extra", TypeRef::Relation(extra_heading)),
        ]);
        let (inline, over) = first_spilled(|n| {
            Tuple::new([
                Value::Int(1),
                text_parts(&"x".repeat(n)),
                Value::Relation(empty.clone()),
            ])
        });
        assert!(matches!(
            crate::storage::codec::encode_tuple(&over)
                .expect_err("over")
                .kind,
            ErrorKind::TupleTooLarge { .. }
        ));

        {
            let mut txn = db.begin().expect("begin");
            txn.insert("N", &inline).expect("inline");
            let payload = clustered_payload(txn.db, "N", 1);
            assert_eq!(
                payload,
                crate::storage::codec::encode_tuple(&inline).expect("image")
            );
            let mut refs = Vec::new();
            crate::storage::codec::collect_rel_refs(&payload, &columns, &mut refs).expect("refs");
            assert!(refs.is_empty());
            txn.delete_key("N", &[Value::Int(1)]).expect("delete");
            txn.commit().expect("commit");
        }

        let before = pages(&mut db);
        {
            let mut txn = db.begin().expect("begin");
            txn.insert("N", &over).expect("spill");
            assert!(pages(txn.db) > before);
            txn.rollback().expect("rollback");
        }
        assert_eq!(pages(&mut db), before);
        assert!(
            db.begin()
                .expect("begin")
                .scan("N")
                .expect("empty")
                .is_empty()
        );

        db.transaction(|txn| txn.insert("N", &over))
            .expect("commit spill");
        let payload = clustered_payload(&mut db, "N", 1);
        assert!(payload.len() <= crate::limits::MAX_TUPLE_BYTES);
        assert!(crate::storage::codec::decode_tuple(&payload, &columns).is_err());
        let mut refs = Vec::new();
        crate::storage::codec::collect_rel_refs(&payload, &columns, &mut refs).expect("refs");
        assert_eq!(refs.len(), 2);
        assert_eq!(
            btree::tuple_count(&mut db.pager, refs[0].0).expect("parts"),
            1
        );
        assert_eq!(
            btree::tuple_count(&mut db.pager, refs[1].0).expect("extra"),
            0
        );

        let path = tmp.0.join("foo.rels");
        db.close().expect("close");
        let mut db = Database::open(&path, OpenOptions::default()).expect("reopen");
        {
            let mut txn = db.begin().expect("begin");
            assert_eq!(txn.scan("N").expect("scan"), vec![over.clone()]);
            let queried = txn.query("N").expect("query").collect().expect("rows");
            let expected =
                RelationValue::try_new(stored_heading, [over.clone()]).expect("expected");
            assert_eq!(queried, expected);
            txn.rollback().expect("end");
        }

        let moved = Tuple::new([
            Value::Int(2),
            over.values()[1].clone(),
            over.values()[2].clone(),
        ]);
        let after_insert = pages(&mut db);
        db.transaction(|txn| txn.update("N", &[Value::Int(1)], &moved))
            .expect("update");
        assert_eq!(pages(&mut db), after_insert);
        {
            let mut txn = db.begin().expect("begin");
            assert_eq!(txn.scan("N").expect("moved"), vec![moved.clone()]);
            txn.rollback().expect("end");
        }

        let replaced = Tuple::new([
            Value::Int(4),
            moved.values()[1].clone(),
            moved.values()[2].clone(),
        ]);
        db.transaction(|txn| {
            crate::catalog::replace_relation(&mut txn.db.pager, "N", &[replaced.clone()])?;
            txn.db.pager.stmt_success();
            Ok(())
        })
        .expect("replace");
        {
            let mut txn = db.begin().expect("begin");
            assert_eq!(txn.scan("N").expect("replaced"), vec![replaced.clone()]);
            txn.rollback().expect("end");
        }

        let held = pages(&mut db);
        let again = Tuple::new([
            Value::Int(3),
            replaced.values()[1].clone(),
            replaced.values()[2].clone(),
        ]);
        db.transaction(|txn| {
            txn.delete_key("N", &[Value::Int(4)])?;
            txn.insert("N", &again)?;
            Ok(())
        })
        .expect("reuse");
        assert_eq!(pages(&mut db), held);

        let before_drop = pages(&mut db);
        exec(&mut db, "DROP RELATION N;");
        exec(
            &mut db,
            "RELATION M {
                id Int,
                parts RELATION { body Text },
                extra RELATION { n Int }
             } { KEY { id } };",
        );
        db.transaction(|txn| txn.insert("M", &again))
            .expect("reuse after drop");
        let after_drop = pages(&mut db);
        assert!(
            after_drop < before_drop + 40,
            "drop leaked pages: {before_drop} -> {after_drop}"
        );

        let before_text = pages(&mut db);
        let err = db
            .transaction(|txn| {
                txn.insert(
                    "T",
                    &Tuple::new([
                        Value::Int(1),
                        Value::Text("y".repeat(crate::limits::MAX_TUPLE_BYTES)),
                    ]),
                )
            })
            .expect_err("text");
        assert!(matches!(err.kind, ErrorKind::TupleTooLarge { .. }));
        assert_eq!(pages(&mut db), before_text);
    }

    #[test]
    fn a_relation_inside_a_tuple_or_another_relation_spills() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION W { id Int, item TUPLE { parts RELATION { body Text } } } { KEY { id } };
             RELATION D {
                id Int,
                parts RELATION { n Int, notes RELATION { body Text } }
             } { KEY { id } };",
        );
        let parts_heading = heading(vec![("body", text_ty())]);
        let (_inline_w, over_w) = first_spilled(|n| {
            Tuple::new([
                Value::Int(1),
                Value::Tuple(Tuple::new([text_parts(&"x".repeat(n))])),
            ])
        });
        db.transaction(|txn| txn.insert("W", &over_w))
            .expect("wrap");
        let wrap_columns = vec![
            Layout::Int,
            Layout::Tuple(vec![Layout::Relation {
                heading: parts_heading.clone(),
                columns: vec![Layout::Text],
            }]),
        ];
        let payload = clustered_payload(&mut db, "W", 1);
        let mut refs = Vec::new();
        crate::storage::codec::collect_rel_refs(&payload, &wrap_columns, &mut refs).expect("refs");
        assert_eq!(refs.len(), 1);
        assert!(payload.len() <= crate::limits::MAX_TUPLE_BYTES);
        {
            let mut txn = db.begin().expect("begin");
            assert_eq!(txn.scan("W").expect("scan"), vec![over_w]);
            txn.rollback().expect("end");
        }

        let notes_heading = heading(vec![("body", text_ty())]);
        let nested_heading = heading(vec![
            ("n", int_ty()),
            ("notes", TypeRef::Relation(notes_heading.clone())),
        ]);
        let (_inline_inner, over_inner) = first_spilled(|n| {
            let notes = RelationValue::try_new(
                notes_heading.clone(),
                [Tuple::new([Value::Text("y".repeat(n))])],
            )
            .expect("notes");
            Tuple::new([Value::Int(7), Value::Relation(notes)])
        });
        let parts = RelationValue::try_new(nested_heading.clone(), [over_inner]).expect("parts");
        let over_d = Tuple::new([Value::Int(1), Value::Relation(parts)]);
        db.transaction(|txn| txn.insert("D", &over_d))
            .expect("nested");
        let nested_columns = vec![
            Layout::Int,
            Layout::Relation {
                heading: nested_heading,
                columns: vec![
                    Layout::Int,
                    Layout::Relation {
                        heading: notes_heading,
                        columns: vec![Layout::Text],
                    },
                ],
            },
        ];
        let payload = clustered_payload(&mut db, "D", 1);
        let mut refs = Vec::new();
        crate::storage::codec::collect_rel_refs(&payload, &nested_columns, &mut refs)
            .expect("refs");
        assert_eq!(refs.len(), 1);
        let records = btree::scan(&mut db.pager, refs[0].0).expect("parts tree");
        assert_eq!(records.len(), 1);
        let mut inner = Vec::new();
        crate::storage::codec::collect_rel_refs(&records[0].1, &refs[0].1, &mut inner)
            .expect("inner");
        assert_eq!(inner.len(), 1);
        assert_eq!(
            btree::tuple_count(&mut db.pager, inner[0].0).expect("notes"),
            1
        );
        {
            let mut txn = db.begin().expect("begin");
            assert_eq!(txn.scan("D").expect("scan"), vec![over_d]);
            txn.rollback().expect("end");
        }
    }

    #[test]
    fn a_too_deep_relation_is_not_spilled() {
        let (_tmp, mut db) = fresh();
        let before = pages(&mut db);
        let mut n = crate::limits::MAX_TUPLE_BYTES.saturating_sub(64);
        let parent = loop {
            let big = Tuple::new([Value::Text("x".repeat(n))]);
            let mut deep = Value::Int(1);
            for _ in 0..3 {
                deep = Value::Relation(
                    RelationValue::try_new(heading(vec![("a", int_ty())]), [Tuple::new([deep])])
                        .expect("nest"),
                );
            }
            let relation =
                RelationValue::try_new(heading(vec![("a", text_ty())]), [big, Tuple::new([deep])])
                    .expect("relation");
            let parent = Tuple::new([Value::Relation(relation)]);
            match crate::storage::codec::encode_tuple(&parent) {
                Err(err) if matches!(err.kind, ErrorKind::TupleTooLarge { .. }) => break parent,
                Err(err)
                    if matches!(err.kind, ErrorKind::Limits(crate::error::LimitKind::Depth)) =>
                {
                    n += 1;
                }
                Err(err) => panic!("unexpected {err:?}"),
                Ok(_) => n += 1,
            }
            assert!(n < crate::limits::MAX_TUPLE_BYTES, "no boundary");
        };
        let err = db
            .transaction(|txn| {
                crate::storage::spill::encode_stored_tuple(&mut txn.db.pager, &parent)
            })
            .expect_err("depth");
        assert_eq!(err.kind, ErrorKind::Limits(crate::error::LimitKind::Depth));
        assert_eq!(pages(&mut db), before);
    }

    #[test]
    fn hash_memory_spills_a_group() {
        let tmp = TempDir::new();
        let mut db = Database::open(
            tmp.0.join("foo.rels"),
            OpenOptions {
                create: true,
                hash_memory: 1,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(&mut db, "RELATION S { id Int, city Text } { KEY { id } };");
        let mut txn = db.begin().expect("begin");
        txn.insert("S", &row(vec![Value::Int(1), text("a")]))
            .expect("S");
        let rows = txn
            .query("S GROUP { city } AS g")
            .expect("open")
            .collect()
            .expect("group");
        assert_eq!(rows.len(), 1);
        assert!(temp_runs(&tmp.0).is_empty());
        txn.rollback().expect("end");
    }

    #[test]
    fn fuel_stops_a_group_after_a_group_is_yielded() {
        let tmp = TempDir::new();
        let mut db = Database::open(
            tmp.0.join("foo.rels"),
            OpenOptions {
                create: true,
                fuel: 4,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(&mut db, "RELATION S { id Int, city Text } { KEY { id } };");
        let mut txn = db.begin().expect("begin");
        for (id, city) in [(1, "a"), (2, "b"), (3, "c")] {
            txn.insert("S", &row(vec![Value::Int(id), text(city)]))
                .expect("S");
        }
        let mut cur = txn.query("S GROUP { city } AS g").expect("group");
        let mut yielded = 0;
        let err = loop {
            match cur.next() {
                Ok(Some(_)) => yielded += 1,
                Ok(None) => panic!("group finished inside the fuel cap"),
                Err(err) => break err,
            }
        };
        assert!(yielded >= 1, "yielded {yielded}");
        assert!(yielded < 3, "yielded {yielded}");
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Fuel));
        drop(cur);
        txn.rollback().expect("end");
    }

    #[test]
    fn case_on_a_sum_skips_the_unselected_arm() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION R { id Int, flag Option<Int> } { KEY { id } };",
        );
        let type_id = u32::try_from(cell_int(named(&scalar_rows(&mut db), "Option<Int>"), 1))
            .expect("type id");
        let some = |value| Value::Sum {
            type_id,
            variant_ord: 1,
            fields: Box::new([Value::Int(value)]),
        };
        let none = Value::Sum {
            type_id,
            variant_ord: 0,
            fields: Box::new([]),
        };
        let rows = vec![
            Tuple::new(vec![Value::Int(1), some(4)]),
            Tuple::new(vec![Value::Int(2), some(1)]),
            Tuple::new(vec![Value::Int(3), none.clone()]),
        ];
        let flag = TypeRef::app(Ident::new("Option").expect("Option"), vec![int_ty()]);
        let types = load_type_env(&mut db.pager).expect("types");
        let mut env = Env::with_types(types);
        env.insert_rel(
            "R",
            RelationValue::try_new(
                heading(vec![("id", int_ty()), ("flag", flag)]),
                rows.clone(),
            )
            .expect("R"),
        )
        .expect("R");
        let mut txn = db.begin().expect("begin");
        for row in &rows {
            txn.insert("R", row).expect("insert");
        }
        agree(&mut txn, &mut env, "R WHERE flag IS Option<Int>::Some");
        agree(
            &mut txn,
            &mut env,
            "R WHERE CASE flag WHEN Option<Int>::Some { value } THEN value > 0 WHEN Option<Int>::None THEN FALSE END",
        );
        let safe = "R WHERE id < 3 AND CASE flag WHEN Option<Int>::Some { value } THEN TRUE WHEN Option<Int>::None THEN 1 / 0 > 0 END";
        agree(&mut txn, &mut env, safe);
        let fault = "R WHERE CASE flag WHEN Option<Int>::Some { value } THEN 1 / 0 > 0 WHEN Option<Int>::None THEN FALSE END";
        assert!(matches!(
            must_err(txn.query(fault).expect("open").collect()).kind,
            ErrorKind::Arithmetic
        ));
        assert!(matches!(
            interpret::interpret(&mut env, &parse_expr(fault).expect("parse"))
                .unwrap_err()
                .kind,
            ErrorKind::Arithmetic
        ));
        env.set_params(vec![Value::Int(3)]);
        let expr = parse_expr("R WHERE id = $1").expect("param");
        let expected = interpret::interpret(&mut env, &expr).expect("oracle");
        let got = txn
            .query_params(&expr, &[Value::Int(3)])
            .expect("params")
            .collect()
            .expect("params");
        assert_eq!(got, expected);
        txn.rollback().expect("end");
    }

    #[test]
    fn fuel_stops_a_scan_and_cancel_aborts_the_next_tuple() {
        let tmp = TempDir::new();
        let mut db = Database::open(
            tmp.0.join("foo.rels"),
            OpenOptions {
                create: true,
                fuel: 2,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(&mut db, "RELATION S { id Int } { KEY { id } };");
        let flag = std::sync::Arc::clone(&db.cancel);
        let mut txn = db.begin().expect("begin");
        for id in 1..=3 {
            txn.insert("S", &Tuple::new(vec![Value::Int(id)]))
                .expect("insert");
        }
        let mut cur = txn.query("S").expect("scan");
        assert!(cur.next().expect("first").is_some());
        assert!(cur.next().expect("second").is_some());
        assert!(matches!(
            must_err(cur.next()).kind,
            ErrorKind::Limits(LimitKind::Fuel)
        ));
        drop(cur);
        flag.store(false, Ordering::Relaxed);
        let mut cur = txn.query("S").expect("again");
        assert!(cur.next().expect("row").is_some());
        flag.store(true, Ordering::Relaxed);
        assert_eq!(must_err(cur.next()).kind, ErrorKind::Aborted);
        drop(cur);
        txn.rollback().expect("end");
    }

    #[test]
    fn a_selector_constraint_runs_while_evaluating_a_literal() {
        let (_tmp, mut db) = fresh();
        exec(&mut db, "TYPE Qty POSSREP { INT } CONSTRAINT value > 0;");
        let mut txn = db.begin().expect("begin");
        let got = txn
            .query("RELATION { q Qty } { TUPLE { q Qty(1) } }")
            .expect("ok")
            .collect()
            .expect("rows");
        assert_eq!(got.len(), 1);
        let err = must_err(
            txn.query("RELATION { q Qty } { TUPLE { q Qty(-1) } }")
                .expect("open")
                .collect(),
        );
        assert_eq!(
            err.kind,
            ErrorKind::Constraint {
                name: "Qty".into(),
                kind: ConstraintKind::Type,
            }
        );
        txn.rollback().expect("end");
    }

    #[test]
    fn tclose_matches_the_interpreter() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION Parts { parent TEXT, child TEXT } { KEY { parent, child } };
             RELATION Loop { parent TEXT, child TEXT } { KEY { parent, child } };",
        );
        let chain = vec![
            Tuple::new(vec![text("A"), text("B")]),
            Tuple::new(vec![text("B"), text("C")]),
        ];
        let cycle = vec![
            Tuple::new(vec![text("A"), text("B")]),
            Tuple::new(vec![text("B"), text("C")]),
            Tuple::new(vec![text("C"), text("A")]),
        ];
        let types = load_type_env(&mut db.pager).expect("types");
        let mut env = Env::with_types(types);
        let text_heading = heading(vec![("parent", text_ty()), ("child", text_ty())]);
        env.insert_rel(
            "Parts",
            RelationValue::try_new(text_heading.clone(), chain.clone()).expect("parts"),
        )
        .expect("parts");
        env.insert_rel(
            "Loop",
            RelationValue::try_new(text_heading, cycle.clone()).expect("loop"),
        )
        .expect("loop");
        let mut txn = db.begin().expect("begin");
        for tuple in &chain {
            txn.insert("Parts", tuple).expect("parts");
        }
        for tuple in &cycle {
            txn.insert("Loop", tuple).expect("loop");
        }
        let closed = agree(&mut txn, &mut env, "TCLOSE Parts { parent, child }");
        assert_eq!(closed.len(), 3);
        assert!(has_edge(&closed, "A", "C"));
        assert!(!has_edge(&closed, "A", "A"));
        let where_inside = agree(
            &mut txn,
            &mut env,
            "TCLOSE Parts WHERE parent <> \"Z\" { parent, child }",
        );
        assert_eq!(where_inside, closed);
        let cycled = agree(&mut txn, &mut env, "TCLOSE Loop { parent, child }");
        assert_eq!(cycled.len(), 9);
        assert!(has_edge(&cycled, "A", "A"));
        assert!(has_edge(&cycled, "B", "A"));
        let once = agree(
            &mut txn,
            &mut env,
            "TCLOSE RELATION { parent TEXT, child TEXT } { TUPLE { parent \"A\", child \"A\" } } { parent, child }",
        );
        assert_eq!(once.len(), 1);
        let empty = agree(
            &mut txn,
            &mut env,
            "TCLOSE RELATION { parent TEXT, child TEXT } { } { parent, child }",
        );
        assert!(empty.is_empty());
        for src in [
            "TCLOSE Parts { parent, parent }",
            "TCLOSE Parts { parent, missing }",
            "TCLOSE TABLE_DEE { parent, child }",
        ] {
            agree_outcome(&mut txn, &mut env, src);
            let err = must_err(txn.query(src));
            assert_eq!(err.kind, ErrorKind::Type, "{src}");
        }
        assert_eq!(
            must_err(txn.query("TCLOSE Parts { parent, parent }")).message,
            "TCLOSE attributes must differ"
        );
        assert_eq!(
            must_err(txn.query("TCLOSE Parts { parent, missing }")).message,
            "TCLOSE attribute `missing` is not in the heading"
        );
        assert_eq!(
            must_err(txn.query("TCLOSE TABLE_DEE { parent, child }")).message,
            "TCLOSE needs exactly two attributes"
        );
        let parsed = must_err(txn.query("TCLOSE Parts { parent }"));
        assert!(matches!(parsed.kind, ErrorKind::Parse { .. }));
        assert_eq!(parsed.message, "TCLOSE needs exactly two attributes");
        txn.rollback().expect("end");
    }

    #[test]
    fn tclose_spills_and_a_repeated_key_stops() {
        let src = "TCLOSE RELATION { parent INT, child INT } {
            TUPLE { parent 1, child 2 },
            TUPLE { parent 2, child 3 }
        } { parent, child }";
        let wide = tclose_run(src, None).expect("wide");
        let tight = tclose_run(src, Some(1)).expect("tight");
        let mid = tclose_run(src, Some(40)).expect("mid");
        assert_eq!(wide.relation, tight.relation);
        assert_eq!(wide.relation, mid.relation);
        assert_eq!(wide.relation.len(), 3);
        assert_eq!(wide.fuel, tight.fuel);
        assert_eq!(wide.fuel, mid.fuel);
        assert!(tight.temps_during);
        assert!(tight.temps_after.is_empty());
        let crowded = "TCLOSE RELATION { parent INT, child INT } {
            TUPLE { parent 1, child 2 },
            TUPLE { parent 1, child 3 },
            TUPLE { parent 4, child 1 }
        } { parent, child }";
        let err = tclose_run(crowded, Some(1)).expect_err("same key");
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Memory));
        assert_eq!(err.message, "hash memory is exhausted");
    }

    #[test]
    fn tclose_stops_when_fuel_runs_out() {
        let tmp = TempDir::new();
        let mut db = Database::open(
            tmp.0.join("foo.rels"),
            OpenOptions {
                create: true,
                fuel: 4,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(
            &mut db,
            "RELATION Parts { parent INT, child INT } { KEY { parent, child } };",
        );
        let mut txn = db.begin().expect("begin");
        for (parent, child) in [(1, 2), (2, 3), (3, 4)] {
            txn.insert("Parts", &row(vec![Value::Int(parent), Value::Int(child)]))
                .expect("edge");
        }
        let mut cur = txn.query("TCLOSE Parts { parent, child }").expect("close");
        let mut yielded = 0;
        let err = loop {
            match cur.next() {
                Ok(Some(_)) => yielded += 1,
                Ok(None) => panic!("closure finished inside the fuel cap"),
                Err(err) => break err,
            }
        };
        assert_eq!(yielded, 1);
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Fuel));
        drop(cur);
        txn.rollback().expect("end");
    }

    #[test]
    fn tclose_view_dumps_and_reloads() {
        let tmp = TempDir::new();
        let mut db = Database::open(tmp.0.join("a.rels"), creating()).expect("create");
        exec(
            &mut db,
            "RELATION Parts { parent TEXT, child TEXT } { KEY { parent, child } };
             INSERT Parts RELATION {
               TUPLE { parent \"A\", child \"B\" },
               TUPLE { parent \"B\", child \"C\" }
             };
             VIEW Closed AS TCLOSE Parts { parent, child };",
        );
        let script = db.dump().expect("dump");
        assert!(script.contains("TCLOSE"));
        let mut loaded = Database::open(tmp.0.join("b.rels"), creating()).expect("load");
        loaded.execute_script(&script).expect("reload");
        let mut txn = loaded.begin().expect("begin");
        let rows = txn.query("Closed").expect("view").collect().expect("rows");
        assert_eq!(rows.len(), 3);
        txn.rollback().expect("end");
    }

    #[test]
    fn an_operator_is_shared_by_a_constraint_and_a_view() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "OPERATOR positive(n INT) RETURNS BOOL;
               n > 0
             ;
             RELATION S { id INT } { KEY { id } };
             CONSTRAINT pos (S WHERE NOT positive(id)) EQ (S WHERE FALSE);
             VIEW Pos AS S WHERE positive(id);
             INSERT S RELATION { TUPLE { id 1 } };",
        );
        let err = exec_err(&mut db, "INSERT S RELATION { TUPLE { id 0 } };");
        assert!(matches!(
            err.kind,
            ErrorKind::Constraint {
                kind: crate::error::ConstraintKind::Database,
                ..
            }
        ));
        let stored = query(&mut db, "S");
        assert_eq!(stored.len(), 1);
        assert_eq!(
            stored.iter().next().expect("row").values()[0],
            Value::Int(1)
        );
        let err = exec_err(&mut db, "DROP OPERATOR positive;");
        assert!(err.message.contains("still used"));
        exec(
            &mut db,
            "DROP VIEW Pos; DROP CONSTRAINT pos; DROP OPERATOR positive;",
        );
    }

    #[test]
    fn an_operator_parameter_hides_the_attribute() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION SP { sno TEXT, city TEXT } { KEY { sno } };
             INSERT SP RELATION {
               TUPLE { sno \"S1\", city \"London\" },
               TUPLE { sno \"S2\", city \"Paris\" }
             };
             OPERATOR supplied(wanted TEXT) RETURNS RELATION { sno TEXT, city TEXT };
               SP WHERE city = wanted
             ;
             OPERATOR both(city TEXT) RETURNS RELATION { sno TEXT, city TEXT };
               SP WHERE city = city
             ;",
        );
        assert_eq!(query(&mut db, "supplied(\"London\")").len(), 1);
        assert_eq!(query(&mut db, "both(\"London\")").len(), 2);
    }

    #[test]
    fn operator_recursion_and_clashes_are_type_errors() {
        let (_tmp, mut db) = fresh();
        let err = exec_err(
            &mut db,
            "OPERATOR loop(n INT) RETURNS INT;
               loop(n)
             ;",
        );
        assert!(err.message.contains("recursive"));
        let err = exec_err(
            &mut db,
            "TYPE Qty POSSREP { INT };
             OPERATOR Qty(n INT) RETURNS INT;
               n
             ;",
        );
        assert!(err.message.contains("clashes with a type"));
        exec(&mut db, "TYPE Qty POSSREP { INT };");
        assert!(matches!(
            query(&mut db, "TABLE_DEE EXTEND { v := Qty(1) }")
                .iter()
                .next()
                .expect("row")
                .values()[0],
            Value::Nominal { ref rep, .. } if matches!(rep.as_ref(), Value::Int(1))
        ));
        exec(
            &mut db,
            "RELATION S { id INT } { KEY { id } };
             OPERATOR S(n INT) RETURNS INT;
               n
             ;",
        );
        assert_eq!(
            query(&mut db, "TABLE_DEE EXTEND { v := S(1) }")
                .iter()
                .next()
                .expect("row")
                .values()[0],
            Value::Int(1)
        );
        let err = exec_err(&mut db, "S(1);");
        assert!(err.message.contains("clashes with a relation"));
    }

    #[test]
    fn sixteen_operators_inline_and_the_next_is_too_deep() {
        let (_tmp, mut db) = fresh();
        let mut src = String::from("OPERATOR o1() RETURNS INT;\n  1\n;\n");
        for n in 2..=16 {
            src.push_str(&format!(
                "OPERATOR o{n}() RETURNS INT;\n  o{}()\n;\n",
                n - 1
            ));
        }
        exec(&mut db, &src);
        let err = exec_err(&mut db, "OPERATOR o17() RETURNS INT;\n  o16()\n;");
        assert!(matches!(err.kind, ErrorKind::Limits(LimitKind::PlanNodes)));
        assert!(err.message.contains("operator is nested too deeply"));
        assert_eq!(
            query(&mut db, "TABLE_DEE EXTEND { n := o16() }")
                .iter()
                .next()
                .expect("row")
                .values()[0],
            Value::Int(1)
        );
    }

    #[test]
    fn operators_dump_before_constraints_and_reload() {
        let tmp = TempDir::new();
        let mut db = Database::open(tmp.0.join("a.rels"), creating()).expect("create");
        exec(
            &mut db,
            "OPERATOR positive(n INT) RETURNS BOOL;
               n > 0
             ;
             RELATION S { id INT } { KEY { id } };
             CONSTRAINT pos (S WHERE NOT positive(id)) EQ (S WHERE FALSE);
             VIEW Pos AS S WHERE positive(id);
             INSERT S RELATION { TUPLE { id 1 } };
             RELATION SP { sno TEXT, city TEXT } { KEY { sno } };
             OPERATOR supplied(wanted TEXT) RETURNS RELATION { sno TEXT, city TEXT };
               SP WHERE city = wanted
             ;",
        );
        let script = db.dump().expect("dump");
        let operator = script.find("OPERATOR").expect("operator");
        let constraint = script.find("CONSTRAINT").expect("constraint");
        let view = script.find("VIEW").expect("view");
        assert!(operator < constraint && constraint < view);
        assert!(script.contains("wanted"));
        let mut loaded = Database::open(tmp.0.join("b.rels"), creating()).expect("load");
        loaded.execute_script(&script).expect("reload");
        assert_eq!(query(&mut loaded, "Pos").len(), 1);
    }

    #[test]
    fn a_zero_operator_root_still_opens() {
        let tmp = TempDir::new();
        let path = tmp.0.join("old.rels");
        let mut db = Database::open(&path, creating()).expect("create");
        exec(
            &mut db,
            "RELATION S { id INT } { KEY { id } };
             INSERT S RELATION { TUPLE { id 1 } };",
        );
        let header = db.pager.header().expect("header");
        assert_ne!(header.roots.operators, 0);
        let page = header.encode().expect("encode");
        for offset in (124..168).step_by(4) {
            let word = u32::from_le_bytes(page[offset..offset + 4].try_into().expect("word"));
            assert_eq!(word, 0, "{offset}");
        }
        let mut cleared = header;
        cleared.roots.operators = 0;
        db.pager
            .write_page(0, cleared.encode().expect("encode"))
            .expect("write");
        db.checkpoint().expect("checkpoint");
        db.close().expect("close");
        let mut db = Database::open(&path, OpenOptions::default()).expect("reopen");
        assert_eq!(query(&mut db, "S").len(), 1);
        let rows = crate::catalog::catalog_rows(&mut db.pager, "sys.Operators").expect("catalog");
        assert!(rows.is_empty());
    }

    fn has_edge(relation: &RelationValue, parent: &str, child: &str) -> bool {
        relation.iter().any(|tuple| {
            tuple.values().get(0) == Some(&text(parent))
                && tuple.values().get(1) == Some(&text(child))
        })
    }

    #[derive(Debug)]
    struct TCloseRun {
        relation: RelationValue,
        fuel: u64,
        temps_during: bool,
        temps_after: Vec<PathBuf>,
    }

    fn tclose_run(src: &str, hash_memory: Option<usize>) -> Result<TCloseRun> {
        let tmp = TempDir::new();
        let mut options = OpenOptions {
            create: true,
            ..OpenOptions::default()
        };
        if let Some(hash_memory) = hash_memory {
            options.hash_memory = hash_memory;
        }
        let mut db = Database::open(tmp.0.join("foo.rels"), options).expect("create");
        let mut txn = db.begin().expect("begin");
        let mut cur = txn.query(src)?;
        let mut rows = Vec::new();
        let mut temps_during = false;
        loop {
            match cur.next() {
                Ok(Some(tuple)) => {
                    if !temps_during {
                        temps_during = !temp_runs(&tmp.0).is_empty();
                    }
                    rows.push(tuple);
                }
                Ok(None) => break,
                Err(err) => {
                    drop(cur);
                    let _ = txn.rollback();
                    assert!(temp_runs(&tmp.0).is_empty());
                    return Err(err);
                }
            }
        }
        if rows.is_empty() {
            temps_during = !temp_runs(&tmp.0).is_empty();
        }
        let relation = RelationValue::try_new(cur.heading().clone(), rows).expect(src);
        let fuel = cur.fuel_spent();
        drop(cur);
        let temps_after = temp_runs(&tmp.0);
        txn.rollback().expect("end");
        Ok(TCloseRun {
            relation,
            fuel,
            temps_during,
            temps_after,
        })
    }

    fn temp_runs(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).expect("dir") {
            let entry = entry.expect("entry");
            if entry
                .file_name()
                .as_encoded_bytes()
                .windows(5)
                .any(|window| window == b"-tmp-")
            {
                found.push(entry.path());
            }
        }
        found
    }

    fn int_row(id: i64) -> Tuple {
        Tuple::new(vec![Value::Int(id)])
    }

    #[test]
    fn sort_spills_runs_and_merges_in_value_order() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let encoded = crate::storage::codec::encode_tuple(&int_row(1)).expect("encode");
        let mut db = Database::open(
            &path,
            OpenOptions {
                create: true,
                sort_memory: encoded.len() * 2,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(&mut db, "RELATION S { id Int } { KEY { id } };");
        let mut txn = db.begin().expect("begin");
        for id in [4, -1, 3, 0] {
            txn.insert("S", &int_row(id)).expect("insert");
        }
        let mut cur = txn.query_sorted("S", &[0]).expect("sort");
        let first = cur.next().expect("first").expect("row");
        assert_eq!(first, int_row(-1));
        let runs = temp_runs(&tmp.0);
        assert_eq!(runs.len(), 2);
        for run in &runs {
            assert_eq!(mode_bits(run), 0o600);
        }
        let mut got = vec![first];
        while let Some(tuple) = cur.next().expect("next") {
            got.push(tuple);
        }
        assert_eq!(got, vec![int_row(-1), int_row(0), int_row(3), int_row(4)]);
        drop(cur);
        assert!(temp_runs(&tmp.0).is_empty());
        txn.rollback().expect("end");
    }

    #[test]
    fn dropping_a_sort_mid_scan_unlinks_its_runs() {
        let tmp = TempDir::new();
        let mut db = Database::open(
            tmp.0.join("foo.rels"),
            OpenOptions {
                create: true,
                sort_memory: 1,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(&mut db, "RELATION S { id Int } { KEY { id } };");
        let mut txn = db.begin().expect("begin");
        for id in [2, 1] {
            txn.insert("S", &int_row(id)).expect("insert");
        }
        let mut cur = txn.query_sorted("S", &[0]).expect("sort");
        assert_eq!(cur.next().expect("row"), Some(int_row(1)));
        assert!(!temp_runs(&tmp.0).is_empty());
        drop(cur);
        assert!(temp_runs(&tmp.0).is_empty());
        txn.rollback().expect("end");
    }

    #[test]
    fn sort_fuel_abort_unlinks_a_flushed_run() {
        let tmp = TempDir::new();
        let mut db = Database::open(
            tmp.0.join("foo.rels"),
            OpenOptions {
                create: true,
                fuel: 2,
                sort_memory: 1,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(&mut db, "RELATION S { id Int } { KEY { id } };");
        let mut txn = db.begin().expect("begin");
        for id in 1..=3 {
            txn.insert("S", &int_row(id)).expect("insert");
        }
        let mut cur = txn.query_sorted("S", &[0]).expect("sort");
        assert!(matches!(
            must_err(cur.next()).kind,
            ErrorKind::Limits(LimitKind::Fuel)
        ));
        assert!(!temp_runs(&tmp.0).is_empty());
        drop(cur);
        assert!(temp_runs(&tmp.0).is_empty());
        txn.rollback().expect("end");
    }

    #[test]
    fn sort_orders_a_composite_key_by_value_ord() {
        let (tmp, mut db) = fresh();
        exec(&mut db, "RELATION S { id Int, city Text } { KEY { id } };");
        let mut txn = db.begin().expect("begin");
        for (id, city) in [(2, "a"), (0, "b"), (1, "a")] {
            txn.insert(
                "S",
                &Tuple::new(vec![Value::Int(id), Value::Text(city.to_owned())]),
            )
            .expect("insert");
        }
        let mut cur = txn.query_sorted("S", &[1, 0]).expect("sort");
        let mut got = Vec::new();
        while let Some(tuple) = cur.next().expect("next") {
            got.push(tuple);
        }
        assert!(temp_runs(&tmp.0).is_empty());
        assert_eq!(
            got,
            vec![
                Tuple::new(vec![Value::Int(1), Value::Text("a".to_owned())]),
                Tuple::new(vec![Value::Int(2), Value::Text("a".to_owned())]),
                Tuple::new(vec![Value::Int(0), Value::Text("b".to_owned())]),
            ]
        );
        drop(cur);
        txn.rollback().expect("end");
    }

    #[test]
    fn sort_rejects_an_ordinal_past_the_heading() {
        let (_tmp, mut db) = fresh();
        exec(&mut db, "RELATION S { id Int } { KEY { id } };");
        let mut txn = db.begin().expect("begin");
        txn.insert("S", &int_row(1)).expect("insert");
        let err = must_err(txn.query_sorted("S", &[1]).expect("open").next());
        assert_eq!(err.kind, ErrorKind::Internal("ordinal"));
        txn.rollback().expect("end");
    }

    fn pair(id: i64, city: &str) -> Tuple {
        Tuple::new(vec![Value::Int(id), Value::Text(city.to_owned())])
    }

    fn ints_pair(sno: i64, city: i64) -> Tuple {
        Tuple::new(vec![Value::Int(sno), Value::Int(city)])
    }

    fn is_key(err: &Error) -> bool {
        matches!(
            err.kind,
            ErrorKind::Constraint {
                kind: ConstraintKind::Key,
                ..
            }
        )
    }

    fn run(txn: &mut Txn<'_>, src: &str) -> Vec<Outcome> {
        txn.execute_ast(&script(src)).expect(src)
    }

    fn run_err(txn: &mut Txn<'_>, src: &str) -> Error {
        must_err(txn.execute_ast(&script(src)))
    }

    fn expect_s(txn: &mut Txn<'_>, rows: &[Tuple]) {
        assert_eq!(txn.scan("S").expect("scan"), rows);
        let cities = ["a", "b", "c", "d", "e", "q", "z", "other", "missing"];
        for city in cities {
            let expect: Vec<Tuple> = rows
                .iter()
                .filter(|row| matches!(&row.values()[1], Value::Text(found) if found == city))
                .cloned()
                .collect();
            assert_eq!(
                txn.probe("S_city", &[Value::Text(city.to_owned())])
                    .expect("city"),
                expect,
                "{city}"
            );
        }
        for row in rows {
            let Value::Int(id) = row.values()[0] else {
                panic!("id");
            };
            assert_eq!(
                txn.probe("S_key_0", &[Value::Int(id)]).expect("id"),
                vec![row.clone()]
            );
        }
    }

    fn heading_names(txn: &mut Txn<'_>, src: &str) -> Vec<String> {
        txn.query(src)
            .expect(src)
            .heading()
            .attrs()
            .iter()
            .map(|attr| attr.name.as_str().to_owned())
            .collect()
    }

    #[test]
    fn single_target_writes_enforce_keys_and_count_rows() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { id Int, city Text } { KEY { id } };
             INDEX S_city ON S { city };
             RELATION T { id Int } { KEY { id } };
             RELATION P { sno Int, city Int } { KEY { sno } };
             RELATION U { id Int, city Text } { KEY { id }, KEY { city } };
             CONSTRAINT holds TRUE;",
        );
        let mut txn = db.begin().expect("begin");
        assert_eq!(
            run(
                &mut txn,
                "INSERT S RELATION { TUPLE { id 1, city \"a\" } };"
            ),
            vec![Outcome::Ack { rows_written: 1 }]
        );
        expect_s(&mut txn, &[pair(1, "a")]);
        assert_eq!(
            run(
                &mut txn,
                "INSERT S RELATION { TUPLE { id 2, city \"a\" } };"
            ),
            vec![Outcome::Ack { rows_written: 1 }]
        );
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "a")]);

        assert_eq!(
            run(&mut txn, "S := S UNION S;"),
            vec![Outcome::Ack { rows_written: 0 }]
        );
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "a")]);
        assert_eq!(
            run(&mut txn, "S := S UNION (S { city, id });"),
            vec![Outcome::Ack { rows_written: 0 }]
        );
        assert_eq!(
            run(
                &mut txn,
                "S := S UNION RELATION { TUPLE { id 2, city \"a\" }, TUPLE { id 3, city \"c\" } };"
            ),
            vec![Outcome::Ack { rows_written: 1 }]
        );
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "a"), pair(3, "c")]);

        let err = run_err(
            &mut txn,
            "S := S UNION RELATION { TUPLE { id 9, city \"z\" }, TUPLE { id 1, city \"other\" } };",
        );
        assert!(is_key(&err));
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "a"), pair(3, "c")]);
        assert_eq!(
            run(
                &mut txn,
                "S := S MINUS RELATION { TUPLE { id 1, city \"other\" } };"
            ),
            vec![Outcome::Ack { rows_written: 0 }]
        );
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "a"), pair(3, "c")]);
        assert_eq!(
            run(
                &mut txn,
                "S := S MINUS RELATION { TUPLE { id 3, city \"c\" }, TUPLE { id 3, city \"c\" } };"
            ),
            vec![Outcome::Ack { rows_written: 1 }]
        );
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "a")]);
        assert_eq!(
            run(&mut txn, "S := S MINUS (S { city, id });"),
            vec![Outcome::Ack { rows_written: 2 }]
        );
        assert!(txn.scan("S").expect("empty").is_empty());
        assert_eq!(heading_names(&mut txn, "S"), ["id", "city"]);
        expect_s(&mut txn, &[]);

        assert_eq!(
            run(
                &mut txn,
                "S := RELATION { TUPLE { city \"b\", id 2 }, TUPLE { city \"a\", id 1 } };"
            ),
            vec![Outcome::Ack { rows_written: 2 }]
        );
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "b")]);
        assert_eq!(
            run(&mut txn, "S := S { city, id };"),
            vec![Outcome::Ack { rows_written: 4 }]
        );
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "b")]);
        assert_eq!(
            run(&mut txn, "S := S;"),
            vec![Outcome::Ack { rows_written: 4 }]
        );
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "b")]);

        let err = run_err(
            &mut txn,
            "INSERT S RELATION { TUPLE { id 1, city \"a\" } };",
        );
        assert!(is_key(&err));
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "b")]);
        let err = run_err(&mut txn, "INSERT S S;");
        assert!(is_key(&err));
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "b")]);
        let err = run_err(
            &mut txn,
            "INSERT S RELATION { TUPLE { id 3, city \"c\" }, TUPLE { id 1, city \"a\" } };",
        );
        assert!(is_key(&err));
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "b")]);

        let err = run_err(
            &mut txn,
            "INSERT S RELATION { TUPLE { id 4, city \"d\" } };
             INSERT S RELATION { TUPLE { id 5, city \"e\" }, TUPLE { id 1, city \"a\" } };",
        );
        assert!(is_key(&err));
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "b"), pair(4, "d")]);

        assert_eq!(
            run(&mut txn, "DELETE S WHERE id = 1;"),
            vec![Outcome::Ack { rows_written: 1 }]
        );
        expect_s(&mut txn, &[pair(2, "b"), pair(4, "d")]);
        assert_eq!(
            run(&mut txn, "DELETE S;"),
            vec![Outcome::Ack { rows_written: 2 }]
        );
        expect_s(&mut txn, &[]);

        assert_eq!(
            run(
                &mut txn,
                "S := RELATION { TUPLE { id 1, city \"a\" }, TUPLE { id 2, city \"b\" } };"
            ),
            vec![Outcome::Ack { rows_written: 2 }]
        );
        assert_eq!(
            run(&mut txn, "UPDATE S WHERE id = 1 ( city := \"z\" );"),
            vec![Outcome::Ack { rows_written: 1 }]
        );
        expect_s(&mut txn, &[pair(1, "z"), pair(2, "b")]);
        assert_eq!(
            run(&mut txn, "UPDATE S ( city := \"q\" );"),
            vec![Outcome::Ack { rows_written: 2 }]
        );
        expect_s(&mut txn, &[pair(1, "q"), pair(2, "q")]);
        let err = run_err(&mut txn, "UPDATE S ( id := 1 / 0 );");
        assert_eq!(err.kind, ErrorKind::Arithmetic);
        expect_s(&mut txn, &[pair(1, "q"), pair(2, "q")]);
        assert_eq!(
            run(&mut txn, "UPDATE S WHERE id = 1 ( id := 8 );"),
            vec![Outcome::Ack { rows_written: 2 }]
        );
        expect_s(&mut txn, &[pair(2, "q"), pair(8, "q")]);
        let err = run_err(&mut txn, "UPDATE S ( id := 1, city := \"a\" );");
        assert!(is_key(&err));
        expect_s(&mut txn, &[pair(2, "q"), pair(8, "q")]);

        assert_eq!(
            run(
                &mut txn,
                "S := RELATION { TUPLE { id 1, city \"a\" }, TUPLE { id 2, city \"b\" } };"
            ),
            vec![Outcome::Ack { rows_written: 4 }]
        );
        assert_eq!(
            run(&mut txn, "UPDATE S ( id := 3 - id );"),
            vec![Outcome::Ack { rows_written: 4 }]
        );
        expect_s(&mut txn, &[pair(1, "b"), pair(2, "a")]);

        assert_eq!(
            run(
                &mut txn,
                "S := RELATION { TUPLE { id 1, city \"a\" }, TUPLE { id 1, city \"a\" } };"
            ),
            vec![Outcome::Ack { rows_written: 3 }]
        );
        expect_s(&mut txn, &[pair(1, "a")]);
        let err = run_err(
            &mut txn,
            "S := RELATION { TUPLE { id 1, city \"a\" }, TUPLE { id 1, city \"b\" } };",
        );
        assert!(is_key(&err));
        expect_s(&mut txn, &[pair(1, "a")]);
        assert_eq!(
            run(&mut txn, "S := RELATION { id Int, city Text } { };"),
            vec![Outcome::Ack { rows_written: 1 }]
        );
        expect_s(&mut txn, &[]);

        assert_eq!(
            run(
                &mut txn,
                "INSERT U RELATION { TUPLE { id 1, city \"a\" } };"
            ),
            vec![Outcome::Ack { rows_written: 1 }]
        );
        let err = run_err(
            &mut txn,
            "INSERT U RELATION { TUPLE { id 2, city \"a\" } };",
        );
        assert!(is_key(&err));
        assert_eq!(txn.scan("U").expect("U"), vec![pair(1, "a")]);
        assert_eq!(
            txn.probe("U_key_1", &[Value::Text("a".to_owned())])
                .expect("unique"),
            vec![pair(1, "a")]
        );

        assert_eq!(
            run(&mut txn, "INSERT P RELATION { TUPLE { sno 1, city 10 } };"),
            vec![Outcome::Ack { rows_written: 1 }]
        );
        assert_eq!(
            run(&mut txn, "UPDATE P ( sno := city, city := sno );"),
            vec![Outcome::Ack { rows_written: 2 }]
        );
        assert_eq!(txn.scan("P").expect("P"), vec![ints_pair(10, 1)]);

        let before = txn.scan("S").expect("S");
        assert_eq!(
            run(&mut txn, "DELETE S, DELETE T;"),
            vec![Outcome::Ack { rows_written: 0 }]
        );
        assert_eq!(txn.scan("S").expect("S"), before);
        assert!(txn.scan("T").expect("T").is_empty());
        let err = run_err(&mut txn, "DELETE S, DELETE S;");
        assert_eq!(err.kind, ErrorKind::Type);
        assert_eq!(txn.scan("S").expect("S"), before);
        match &run(&mut txn, "CHECK DATABASE;")[..] {
            [Outcome::Relation(rel)] => assert!(rel.is_empty(), "{rel:?}"),
            other => panic!("check, got {other:?}"),
        }
        match &run(&mut txn, "EXPLAIN S;")[..] {
            [Outcome::Relation(rel)] => assert!(
                rel.iter().any(|tuple| {
                    matches!(tuple.values().get(2), Some(Value::Text(op)) if op == "IndexScan")
                }),
                "{rel:?}"
            ),
            other => panic!("explain, got {other:?}"),
        }
        match &run(&mut txn, "EXPLAIN DELETE S WHERE id = 1;")[..] {
            [Outcome::Relation(rel)] => assert!(
                rel.iter().any(|tuple| {
                    matches!(tuple.values().get(1), Some(Value::Text(kind)) if kind == "physical")
                }),
                "{rel:?}"
            ),
            other => panic!("explain write, got {other:?}"),
        }
        match &run(&mut txn, "S;")[..] {
            [Outcome::Relation(rel)] => assert!(rel.is_empty()),
            other => panic!("query, got {other:?}"),
        }
        txn.rollback().expect("end");
    }

    #[test]
    fn a_crash_before_commit_drops_the_open_write() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let mut db = Database::open(&path, creating()).expect("create");
        exec(
            &mut db,
            "RELATION S { id Int, city Text } { KEY { id } };
             INDEX S_city ON S { city };",
        );
        exec(&mut db, "INSERT S RELATION { TUPLE { id 1, city \"a\" } };");
        {
            let mut txn = db.begin().expect("begin");
            assert_eq!(
                run(
                    &mut txn,
                    "INSERT S RELATION { TUPLE { id 2, city \"b\" } };"
                ),
                vec![Outcome::Ack { rows_written: 1 }]
            );
            assert_eq!(
                run(&mut txn, "S := RELATION { TUPLE { id 9, city \"z\" } };"),
                vec![Outcome::Ack { rows_written: 3 }]
            );
            expect_s(&mut txn, &[pair(9, "z")]);
            txn.finished = true;
        }
        drop(db);
        let mut db = Database::open(&path, OpenOptions::default()).expect("reopen");
        let mut txn = db.begin().expect("begin");
        expect_s(&mut txn, &[pair(1, "a")]);
        txn.rollback().expect("end");
    }

    #[test]
    fn fuel_stops_a_write_before_it_mutates() {
        let tmp = TempDir::new();
        let mut db = Database::open(
            tmp.0.join("foo.rels"),
            OpenOptions {
                create: true,
                fuel: 1,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        exec(
            &mut db,
            "RELATION S { id Int, city Text } { KEY { id } };
             INDEX S_city ON S { city };",
        );
        let mut txn = db.begin().expect("begin");
        txn.insert("S", &pair(1, "a")).expect("row");
        let err = run_err(
            &mut txn,
            "INSERT S RELATION { TUPLE { id 2, city \"b\" }, TUPLE { id 3, city \"c\" } };",
        );
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Fuel));
        expect_s(&mut txn, &[pair(1, "a")]);
        txn.insert("S", &pair(2, "b")).expect("row");
        let err = run_err(&mut txn, "DELETE S;");
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Fuel));
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "b")]);
        let err = run_err(&mut txn, "UPDATE S ( city := \"z\" );");
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Fuel));
        expect_s(&mut txn, &[pair(1, "a"), pair(2, "b")]);
        txn.rollback().expect("end");
    }

    fn text_row(sno: &str) -> Tuple {
        Tuple::new(vec![Value::Text(sno.to_owned())])
    }

    fn sp_row(sno: &str, pno: i64) -> Tuple {
        Tuple::new(vec![Value::Text(sno.to_owned()), Value::Int(pno)])
    }

    fn ship(db: &mut Database) {
        exec(
            db,
            "RELATION S { sno Text } { KEY { sno } };
             RELATION SP { sno Text, pno Int } { KEY { sno, pno } };
             CONSTRAINT fk (SP { sno }) SUBSET_OF (S { sno });
             INSERT S RELATION { TUPLE { sno \"S1\" } };
             INSERT SP RELATION { TUPLE { sno \"S1\", pno 1 } };",
        );
    }

    fn assert_seed(db: &mut Database) {
        let mut txn = db.begin().expect("begin");
        assert_eq!(txn.scan("S").expect("S"), vec![text_row("S1")]);
        assert_eq!(txn.scan("SP").expect("SP"), vec![sp_row("S1", 1)]);
        txn.rollback().expect("end");
    }

    fn assert_inclusion(err: &Error, name: &str) {
        assert_eq!(
            err.kind,
            ErrorKind::Constraint {
                name: name.to_owned(),
                kind: ConstraintKind::Inclusion,
            }
        );
        assert_eq!(err.message, format!("inclusion `{name}` is false"));
        let sample = err.offenders.as_ref().expect("offenders");
        assert!(
            (1..=16).contains(&sample.len()),
            "offenders {}",
            sample.len()
        );
    }

    #[test]
    fn multiple_assignment_reads_the_pre_statement_snapshot() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION A { id Int } { KEY { id } };
             RELATION B { id Int } { KEY { id } };
             INSERT A RELATION { TUPLE { id 1 } };",
        );
        let mut txn = db.begin().expect("begin");
        assert_eq!(
            run(&mut txn, "A := RELATION { TUPLE { id 2 } }, B := A;"),
            vec![Outcome::Ack { rows_written: 3 }]
        );
        assert_eq!(txn.scan("A").expect("A"), vec![int_row(2)]);
        assert_eq!(txn.scan("B").expect("B"), vec![int_row(1)]);
        txn.rollback().expect("end");

        let mut txn = db.begin().expect("begin");
        assert_eq!(
            run(&mut txn, "B := A, A := RELATION { TUPLE { id 2 } };"),
            vec![Outcome::Ack { rows_written: 3 }]
        );
        assert_eq!(txn.scan("A").expect("A"), vec![int_row(2)]);
        assert_eq!(txn.scan("B").expect("B"), vec![int_row(1)]);
        txn.rollback().expect("end");
    }

    #[test]
    fn multiple_assignment_installs_every_arm_before_inclusion() {
        let (_tmp, mut db) = fresh();
        ship(&mut db);
        assert_eq!(
            exec(
                &mut db,
                "DELETE SP WHERE sno = \"S1\", DELETE S WHERE sno = \"S1\";"
            ),
            vec![Outcome::Ack { rows_written: 2 }]
        );
        let mut txn = db.begin().expect("begin");
        assert!(txn.scan("S").expect("S").is_empty());
        assert!(txn.scan("SP").expect("SP").is_empty());
        txn.rollback().expect("end");

        assert_eq!(
            exec(
                &mut db,
                "INSERT SP RELATION { TUPLE { sno \"S9\", pno 9 } },
                 INSERT S RELATION { TUPLE { sno \"S9\" } };"
            ),
            vec![Outcome::Ack { rows_written: 2 }]
        );
        let mut txn = db.begin().expect("begin");
        assert_eq!(txn.scan("S").expect("S"), vec![text_row("S9")]);
        assert_eq!(txn.scan("SP").expect("SP"), vec![sp_row("S9", 9)]);
        txn.rollback().expect("end");
    }

    #[test]
    fn inclusion_failure_follows_the_three_entry_points() {
        let (_tmp, mut db) = fresh();
        ship(&mut db);
        let src = "INSERT S RELATION { TUPLE { sno \"S2\" } };
                   DELETE S WHERE sno = \"S1\";";

        let err = must_err(db.execute_script(src));
        assert_inclusion(&err, "fk");
        assert_seed(&mut db);

        let mut txn = db.begin().expect("begin");
        let err = must_err(txn.execute_script(src));
        assert_inclusion(&err, "fk");
        assert_eq!(
            txn.scan("S").expect("S"),
            vec![text_row("S1"), text_row("S2")]
        );
        assert_eq!(txn.scan("SP").expect("SP"), vec![sp_row("S1", 1)]);
        txn.rollback().expect("end");
        assert_seed(&mut db);

        db.transaction(|txn| {
            let err = must_err(txn.execute_script(src));
            assert_inclusion(&err, "fk");
            assert_eq!(
                txn.scan("S").expect("kept"),
                vec![text_row("S1"), text_row("S2")]
            );
            Ok(())
        })
        .expect("commit");
        let mut txn = db.begin().expect("begin");
        assert_eq!(
            txn.scan("S").expect("S"),
            vec![text_row("S1"), text_row("S2")]
        );
        assert_eq!(txn.scan("SP").expect("SP"), vec![sp_row("S1", 1)]);
        txn.rollback().expect("end");
    }

    #[test]
    fn inclusion_scans_when_the_attributes_are_not_an_index_prefix() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION P { id Int, city Text } { KEY { id } };
             RELATION R { id Int, city Text } { KEY { id } };
             CONSTRAINT c (P { city }) SUBSET_OF (R { city });
             INSERT R RELATION { TUPLE { id 1, city \"London\" } };
             INSERT P RELATION { TUPLE { id 1, city \"London\" } };",
        );
        let err = exec_err(
            &mut db,
            "INSERT P RELATION { TUPLE { id 2, city \"Paris\" } };",
        );
        assert_inclusion(&err, "c");
        let mut txn = db.begin().expect("begin");
        assert_eq!(txn.scan("P").expect("P"), vec![pair(1, "London")]);
        txn.rollback().expect("end");
    }

    #[test]
    fn inclusion_follows_a_rename() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION A { id Int, city Text } { KEY { id } };
             RELATION B { id Int, town Text } { KEY { id } };
             CONSTRAINT c (B RENAME { town AS city } { city }) SUBSET_OF (A { city });
             INSERT A RELATION { TUPLE { id 1, city \"a\" } };
             INSERT B RELATION { TUPLE { id 1, town \"a\" } };",
        );
        let err = exec_err(&mut db, "INSERT B RELATION { TUPLE { id 2, town \"b\" } };");
        assert_inclusion(&err, "c");
        let mut txn = db.begin().expect("begin");
        assert_eq!(txn.scan("B").expect("B"), vec![pair(1, "a")]);
        txn.rollback().expect("end");
    }

    #[test]
    fn superset_of_is_the_same_inclusion_swapped() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { sno Text } { KEY { sno } };
             RELATION SP { sno Text, pno Int } { KEY { sno, pno } };
             CONSTRAINT up (S { sno }) SUPERSET_OF (SP { sno });
             INSERT S RELATION { TUPLE { sno \"S1\" } };
             INSERT SP RELATION { TUPLE { sno \"S1\", pno 1 } };",
        );
        let err = exec_err(&mut db, "DELETE S WHERE sno = \"S1\";");
        assert_inclusion(&err, "up");
        assert_seed(&mut db);
    }

    #[test]
    fn a_general_boolean_constraint_rejects_a_false_database() {
        let (_tmp, mut db) = fresh();
        let err = exec_err(
            &mut db,
            "RELATION S { sno Text } { KEY { sno } };
             CONSTRAINT never FALSE;",
        );
        assert_eq!(
            err.kind,
            ErrorKind::Constraint {
                name: "never".to_owned(),
                kind: ConstraintKind::Database,
            }
        );
        exec(
            &mut db,
            "RELATION S { sno Text } { KEY { sno } };
             RELATION SP { sno Text } { KEY { sno } };
             CONSTRAINT same (S { sno }) EQ (SP { sno });
             CONSTRAINT wrapped ((S { sno }) SUBSET_OF (SP { sno })) AND TRUE;
             CONSTRAINT filtered (S WHERE sno = \"S1\") SUBSET_OF (SP);
             INSERT S RELATION { TUPLE { sno \"S1\" } },
             INSERT SP RELATION { TUPLE { sno \"S1\" } };",
        );
        let err = exec_err(&mut db, "INSERT S RELATION { TUPLE { sno \"S2\" } };");
        assert_eq!(
            err.kind,
            ErrorKind::Constraint {
                name: "same".to_owned(),
                kind: ConstraintKind::Database,
            }
        );
        let mut txn = db.begin().expect("begin");
        assert_eq!(txn.scan("S").expect("S"), vec![text_row("S1")]);
        txn.rollback().expect("end");
    }

    #[test]
    fn an_inlined_view_inclusion_is_still_checked() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { sno Text } { KEY { sno } };
             RELATION T { sno Text } { KEY { sno } };
             VIEW v AS S;
             CONSTRAINT via (v { sno }) SUBSET_OF (T { sno });
             INSERT T RELATION { TUPLE { sno \"ok\" } };
             INSERT S RELATION { TUPLE { sno \"ok\" } };",
        );
        let err = exec_err(&mut db, "INSERT S RELATION { TUPLE { sno \"no\" } };");
        assert_inclusion(&err, "via");
    }

    #[test]
    fn a_constraint_added_over_bad_data_is_rejected() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { id Int } { KEY { id } };
             RELATION T { id Int } { KEY { id } };
             INSERT S RELATION { TUPLE { id 1 } };",
        );
        let err = exec_err(&mut db, "CONSTRAINT fk (S { id }) SUBSET_OF (T { id });");
        assert_inclusion(&err, "fk");
        let mut txn = db.begin().expect("begin");
        assert_eq!(txn.scan("S").expect("S"), vec![int_row(1)]);
        assert!(txn.scan("T").expect("T").is_empty());
        txn.rollback().expect("end");
        assert_eq!(
            exec(
                &mut db,
                "INSERT T RELATION { TUPLE { id 1 } };
                 CONSTRAINT fk (S { id }) SUBSET_OF (T { id });
                 INSERT T RELATION { TUPLE { id 2 } },
                 INSERT S RELATION { TUPLE { id 2 } };"
            ),
            vec![
                Outcome::Ack { rows_written: 1 },
                Outcome::Ack { rows_written: 0 },
                Outcome::Ack { rows_written: 2 },
            ]
        );
    }

    #[test]
    fn inclusion_reports_at_most_sixteen_offenders() {
        let (_tmp, mut db) = fresh();
        ship(&mut db);
        let tuples: Vec<_> = (0..20)
            .map(|i| format!("TUPLE {{ sno \"X{i}\", pno 1 }}"))
            .collect();
        let err = exec_err(
            &mut db,
            &format!("INSERT SP RELATION {{ {} }};", tuples.join(", ")),
        );
        assert_inclusion(&err, "fk");
        let sample = err.offenders.as_ref().expect("offenders");
        assert_eq!(sample.len(), 16);
        assert_eq!(sample.heading().len(), 1);
        for tuple in sample.iter() {
            assert!(matches!(
                tuple.values().first(),
                Some(Value::Text(text)) if text.starts_with('X')
            ));
        }
        assert_seed(&mut db);
    }

    #[test]
    fn execute_script_rejects_a_source_past_one_mebibyte() {
        let (_tmp, mut db) = fresh();
        let before = names(&mut db);
        let err = must_err(db.execute_script(&"x".repeat(MAX_SCRIPT_BYTES + 1)));
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::ScriptBytes));
        assert_eq!(err.message, "script is too long");
        assert_eq!(names(&mut db), before);

        let body = "RELATION S { id Int } { KEY { id } };";
        let exact = format!("{}{body}", " ".repeat(MAX_SCRIPT_BYTES - body.len()));
        assert_eq!(exact.len(), MAX_SCRIPT_BYTES);
        db.execute_script(&exact).expect("one mebibyte");
        assert!(names(&mut db).iter().any(|name| name == "S"));

        let mut txn = db.begin().expect("begin");
        let err = must_err(txn.execute_script(&"y".repeat(MAX_SCRIPT_BYTES + 1)));
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::ScriptBytes));
        txn.rollback().expect("end");
    }

    #[test]
    fn a_query_statement_in_a_script_returns_a_relation() {
        let (_tmp, mut db) = fresh();
        let got = db
            .execute_script(
                "RELATION Q { n Int } { KEY { n } };
                 INSERT Q RELATION { TUPLE { n 1 } };
                 Q;",
            )
            .expect("script");
        assert_eq!(got[0], Outcome::Ack { rows_written: 0 });
        assert_eq!(got[1], Outcome::Ack { rows_written: 1 });
        match &got[2] {
            Outcome::Relation(rel) => assert_eq!(rel.sorted(), vec![int_row(1)]),
            other => panic!("relation, got {other:?}"),
        }
    }

    #[test]
    fn a_crash_between_statements_drops_both() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let mut db = Database::open(&path, creating()).expect("create");
        ship(&mut db);
        {
            let mut txn = db.begin().expect("begin");
            txn.execute_script("INSERT S RELATION { TUPLE { sno \"S2\" } };")
                .expect("insert");
            txn.execute_script("INSERT SP RELATION { TUPLE { sno \"S2\", pno 2 } };")
                .expect("child");
            txn.finished = true;
        }
        drop(db);
        let mut db = Database::open(&path, OpenOptions::default()).expect("reopen");
        assert_seed(&mut db);
    }

    struct Tape(Arc<Mutex<Vec<Event>>>);

    impl Observer for Tape {
        fn on_event(&mut self, event: &Event) {
            self.0.lock().expect("tape").push(event.clone());
        }
    }

    fn parse_one(src: &str) -> crate::ast::Statement {
        let program = crate::ast::Program::parse(src).expect("parse");
        program.statements.into_iter().next().expect("statement")
    }

    fn rel_root(db: &mut Database, name: &str) -> u32 {
        let root = db.pager.header().expect("header").roots.relations;
        let rows = rows_of(
            db,
            root,
            &[Layout::Text, Layout::Int, Layout::Text, Layout::Int],
        );
        let row = named(&rows, name);
        u32::try_from(cell_int(row, 3)).expect("root")
    }

    #[test]
    fn prepared_and_the_cancel_token_are_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Prepared>();
        assert_send_sync::<CancelToken>();
    }

    #[test]
    fn prepare_types_parameters_and_rejects_a_stale_plan() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { id Int, city Text } { KEY { id } };
             INSERT S RELATION { TUPLE { id 1, city \"a\" }, TUPLE { id 2, city \"b\" } };",
        );
        let mut txn = db.begin().expect("begin");
        let query = parse_one("S WHERE id = $1;");
        let crate::ast::Statement::Expr(expr) = &query else {
            panic!("query");
        };
        let prepared = txn.prepare_query(expr).expect("prepare");
        let again = txn.prepare(&query).expect("cached");
        assert_eq!(prepared.schema_version, again.schema_version);
        match txn.execute(&prepared, &[Value::Int(1)]).expect("execute") {
            Outcome::Relation(rel) => assert_eq!(rel.len(), 1),
            other => panic!("relation, got {other:?}"),
        }
        let err = must_err(txn.execute(&prepared, &[Value::Text("a".to_owned())]));
        assert_eq!(err.kind, ErrorKind::Type);
        let err = must_err(txn.execute(&prepared, &[]));
        assert_eq!(err.kind, ErrorKind::Type);
        assert!(err.message.contains("parameter count"));

        let cast = parse_one("S WHERE city = CAST($1 AS Text);");
        let cast = txn.prepare(&cast).expect("cast");
        match txn
            .execute(&cast, &[Value::Text("b".to_owned())])
            .expect("cast execute")
        {
            Outcome::Relation(rel) => assert_eq!(rel.len(), 1),
            other => panic!("relation, got {other:?}"),
        }

        let named = parse_one("S WHERE id = $1 AND city = :city;");
        let named = txn.prepare(&named).expect("named");
        match txn
            .execute(&named, &[Value::Int(1), Value::Text("a".to_owned())])
            .expect("named execute")
        {
            Outcome::Relation(rel) => assert_eq!(rel.len(), 1),
            other => panic!("relation, got {other:?}"),
        }

        let ambiguous = parse_one("S WHERE id = $1 + 1;");
        let err = must_err(txn.prepare(&ambiguous));
        assert_eq!(err.kind, ErrorKind::Type);
        assert!(err.message.contains("ambiguous"), "{}", err.message);

        let insert =
            parse_one("INSERT S RELATION { id Int, city Text } { TUPLE { id $1, city \"c\" } };");
        let insert = txn.prepare(&insert).expect("insert");
        assert_eq!(
            txn.execute(&insert, &[Value::Int(3)]).expect("write"),
            Outcome::Ack { rows_written: 1 }
        );

        let held = txn.prepare_query(expr).expect("held");
        txn.execute_script("RELATION Extra { id Int } { KEY { id } };")
            .expect("ddl");
        let err = must_err(txn.execute(&held, &[Value::Int(1)]));
        assert_eq!(err.kind, ErrorKind::SchemaChanged);
        let fresh_plan = txn.prepare_query(expr).expect("again");
        txn.execute(&fresh_plan, &[Value::Int(2)])
            .expect("reprepared");

        let first = txn.prepare_query(expr).expect("first");
        for n in 0..17 {
            let src = format!("S WHERE id = $1 AND id >= {n};");
            txn.prepare(&parse_one(&src)).expect("fill");
        }
        txn.execute(&first, &[Value::Int(1)])
            .expect("evicted plan still runs");
        txn.rollback().expect("end");
    }

    #[test]
    fn a_second_thread_cancels_the_next_tuple() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { id Int } { KEY { id } };
             INSERT S RELATION { TUPLE { id 1 }, TUPLE { id 2 } };",
        );
        let token = db.cancel_handle();
        let mut txn = db.begin().expect("begin");
        let mut cur = txn.query("S").expect("query");
        assert!(cur.next().expect("row").is_some());
        let flag = token.clone();
        thread::spawn(move || flag.cancel())
            .join()
            .expect("cancel thread");
        let err = must_err(cur.next());
        assert_eq!(err.kind, ErrorKind::Aborted);
        drop(cur);
        txn.rollback().expect("end");
    }

    #[test]
    fn check_reports_sequential_inclusion_and_low_fanout() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION S { id Int } { KEY { id } };
             RELATION T { id Int } { KEY { id } };
             CONSTRAINT fk (S { id }) SUBSET_OF (T { id });
             CONSTRAINT never TRUE;
             RELATION P { id Int, city Text } { KEY { id } };
             RELATION R { id Int, city Text } { KEY { id } };
             CONSTRAINT cities (P { city }) SUBSET_OF (R { city });",
        );
        match &exec(&mut db, "CHECK DATABASE;")[..] {
            [Outcome::Relation(rel)] => {
                let rows: Vec<_> = rel
                    .iter()
                    .map(|tuple| {
                        let values = tuple.values();
                        (
                            match &values[0] {
                                Value::Text(text) => text.clone(),
                                other => panic!("kind {other:?}"),
                            },
                            match &values[1] {
                                Value::Text(text) => text.clone(),
                                other => panic!("detail {other:?}"),
                            },
                        )
                    })
                    .collect();
                assert!(
                    rows.iter()
                        .any(|(kind, detail)| kind == "sequential inclusion" && detail == "cities")
                );
                assert!(
                    !rows
                        .iter()
                        .any(|(kind, detail)| kind == "sequential inclusion" && detail == "fk")
                );
                assert!(!rows.iter().any(|(kind, _)| kind == "low fanout"));
                assert!(!rows.iter().any(|(_, detail)| detail.contains("never")));
            }
            other => panic!("check, got {other:?}"),
        }
        {
            let mut txn = db.begin().expect("begin");
            let rows = crate::catalog::catalog_rows(&mut txn.db.pager, "sys.Constraints")
                .expect("constraints");
            let mut values = rows
                .into_iter()
                .find(|row| matches!(row.values().first(), Some(Value::Text(name)) if name == "never"))
                .expect("never")
                .values()
                .to_vec();
            values[2] = Value::Bytes(
                crate::logical::encode_pred(&crate::logical::BoundBool::Lit(false)).expect("blob"),
            );
            values[3] = Value::Text("FALSE".to_owned());
            crate::catalog::catalog_replace_row(&mut txn.db.pager, "sys.Constraints", values)
                .expect("plant");
            match &txn.execute_script("CHECK DATABASE;").expect("check")[..] {
                [Outcome::Relation(rel)] => {
                    assert!(rel.iter().any(|tuple| {
                        matches!(
                            tuple.values(),
                            [
                                Value::Text(kind),
                                Value::Text(detail),
                            ] if kind == "constraint" && detail == "never"
                        )
                    }));
                }
                other => panic!("check, got {other:?}"),
            }
            txn.rollback().expect("end");
        }

        exec(
            &mut db,
            "RELATION Wide { id Int, city Text } { KEY { id } };",
        );
        let mut txn = db.begin().expect("begin");
        for id in 0..400 {
            txn.insert(
                "Wide",
                &Tuple::new(vec![Value::Int(id), Value::Text("x".to_owned())]),
            )
            .expect("insert");
        }
        let root = rel_root(txn.db, "Wide");
        btree::plant_sparse_leaf(&mut txn.db.pager, root).expect("thin");
        match &txn.execute_script("CHECK DATABASE;").expect("check")[..] {
            [Outcome::Relation(rel)] => {
                assert!(rel.iter().any(|tuple| {
                    matches!(tuple.values().first(), Some(Value::Text(kind)) if kind == "low fanout")
                }));
            }
            other => panic!("check, got {other:?}"),
        }
        txn.rollback().expect("end");
    }

    #[test]
    fn check_reports_a_planted_distinct_count_and_ignores_an_honest_one() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION Place { name Text, country Text } { KEY { name } };
             INSERT Place RELATION {
               TUPLE { name \"London\", country \"UK\" },
               TUPLE { name \"Paris\", country \"France\" },
               TUPLE { name \"Lyon\", country \"France\" }
             };
             INDEX place_country ON Place { country } DISTINCT BY \"HASH\";",
        );
        let honest = check_pairs(&mut db);
        assert!(
            honest.iter().all(|(kind, _)| kind != "structural"),
            "{honest:?}"
        );

        let mut txn = db.begin().expect("begin");
        let root = index_root(&mut txn, "place_country");
        hash::plant_wrong_count(&mut txn.db.pager, root).expect("plant");
        match &txn.execute_script("CHECK DATABASE;").expect("check")[..] {
            [Outcome::Relation(rel)] => {
                let structural: Vec<_> = rel
                    .iter()
                    .filter_map(|tuple| match tuple.values() {
                        [Value::Text(kind), Value::Text(detail)] if kind == "structural" => {
                            Some(detail.clone())
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    structural,
                    vec!["place_country: distinct count does not match the relation".to_owned()]
                );
            }
            other => panic!("check, got {other:?}"),
        }
        txn.rollback().expect("end");

        let after = check_pairs(&mut db);
        assert!(
            after.iter().all(|(kind, _)| kind != "structural"),
            "{after:?}"
        );
    }

    fn check_pairs(db: &mut Database) -> Vec<(String, String)> {
        match &exec(db, "CHECK DATABASE;")[..] {
            [Outcome::Relation(rel)] => rel
                .iter()
                .map(|tuple| {
                    let values = tuple.values();
                    (
                        match &values[0] {
                            Value::Text(text) => text.clone(),
                            other => panic!("kind {other:?}"),
                        },
                        match &values[1] {
                            Value::Text(text) => text.clone(),
                            other => panic!("detail {other:?}"),
                        },
                    )
                })
                .collect(),
            other => panic!("check, got {other:?}"),
        }
    }

    fn index_root(txn: &mut Txn<'_>, name: &str) -> u32 {
        let src = format!("sys.Indexes WHERE name = \"{name}\";");
        match &txn.execute_script(&src).expect("index")[..] {
            [Outcome::Relation(rel)] => {
                let tuple = rel
                    .iter()
                    .next()
                    .unwrap_or_else(|| panic!("missing {name}"));
                match tuple.values().get(3) {
                    Some(Value::Int(id)) => u32::try_from(*id).expect("root"),
                    other => panic!("root, got {other:?}"),
                }
            }
            other => panic!("index, got {other:?}"),
        }
    }

    #[test]
    fn backup_copies_the_main_file_after_checkpoint() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let mut db = Database::open(&path, creating()).expect("create");
        exec(
            &mut db,
            "RELATION S { id Int } { KEY { id } };
             INSERT S RELATION { TUPLE { id 1 } };",
        );
        let dest = tmp.0.join("copy.rels");
        db.backup(&dest).expect("backup");
        let mode = std::fs::metadata(&dest).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!tmp.0.join("copy.rels-wal").exists());
        drop(db);
        let mut copy = Database::open(&dest, OpenOptions::default()).expect("restore");
        match &exec(&mut copy, "S;")[..] {
            [Outcome::Relation(rel)] => assert_eq!(rel.len(), 1),
            other => panic!("restored, got {other:?}"),
        }
    }

    #[test]
    fn observer_sees_commit_rollback_checkpoint_and_recovery() {
        let tmp = TempDir::new();
        let path = tmp.0.join("foo.rels");
        let tape = Arc::new(Mutex::new(Vec::new()));
        let mut db = Database::open(
            &path,
            OpenOptions {
                create: true,
                observer: Some(Box::new(Tape(Arc::clone(&tape)))),
                ..OpenOptions::default()
            },
        )
        .expect("create");
        assert!(tape.lock().expect("tape").is_empty());
        db.execute_script(
            "RELATION S { id Int } { KEY { id } };
             INSERT S RELATION { TUPLE { id 1 } };",
        )
        .expect("script");
        {
            let events = tape.lock().expect("tape");
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, Event::Statement { .. }))
            );
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, Event::TxnCommit { .. }))
            );
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, Event::Recovered { .. }))
            );
        }
        {
            let mut txn = db.begin().expect("begin");
            txn.execute_script("INSERT S RELATION { TUPLE { id 9 } };")
                .expect("insert");
            txn.rollback().expect("rollback");
        }
        assert!(
            tape.lock()
                .expect("tape")
                .iter()
                .any(|event| matches!(event, Event::TxnRollback { .. }))
        );
        db.checkpoint().expect("checkpoint");
        assert!(
            tape.lock()
                .expect("tape")
                .iter()
                .any(|event| matches!(event, Event::Checkpoint { .. }))
        );
        db.execute_script("INSERT S RELATION { TUPLE { id 2 } };")
            .expect("wal");
        drop(db);

        tape.lock().expect("tape").clear();
        let db = Database::open(
            &path,
            OpenOptions {
                observer: Some(Box::new(Tape(Arc::clone(&tape)))),
                ..OpenOptions::default()
            },
        )
        .expect("recover");
        match tape.lock().expect("tape").as_slice() {
            [Event::Recovered { frames_redone, .. }] => assert!(*frames_redone > 0),
            other => panic!("recovery, got {other:?}"),
        }
        drop(db);

        db_close_and_flip(&path);
        tape.lock().expect("tape").clear();
        let err = must_err(Database::open(
            &path,
            OpenOptions {
                observer: Some(Box::new(Tape(Arc::clone(&tape)))),
                ..OpenOptions::default()
            },
        ));
        assert!(matches!(
            err.kind,
            ErrorKind::Corruption { page_id: Some(0) }
        ));
        match tape.lock().expect("tape").as_slice() {
            [Event::Corruption { page_id: Some(0) }] => {}
            other => panic!("corruption event, got {other:?}"),
        }
    }

    fn db_close_and_flip(path: &Path) {
        let db = Database::open(path, OpenOptions::default()).expect("open");
        db.close().expect("close");
        let mut bytes = std::fs::read(path).expect("bytes");
        bytes[80] ^= 0xff;
        std::fs::write(path, bytes).expect("flip");
    }

    #[test]
    fn a_secondary_equality_matches_the_index_probe() {
        let (_tmp, mut db) = fresh();
        exec(
            &mut db,
            "RELATION R { a Int, b Int } { KEY { a, b } };
             INDEX r_b ON R { b };
             INSERT R RELATION {
               TUPLE { a 1, b 10 },
               TUPLE { a 2, b 10 },
               TUPLE { a 2, b 20 }
             };",
        );
        let mut txn = db.begin().expect("begin");
        let probed = txn.probe("r_b", &[Value::Int(20)]).expect("probe");
        let queried = txn
            .query("R WHERE b = 20")
            .expect("query")
            .collect()
            .expect("rows");
        assert_eq!(probed.len(), 1, "probe {probed:?}");
        assert_eq!(queried.len(), 1, "query {queried:?}");
        txn.rollback().expect("end");

        exec(
            &mut db,
            "RELATION Q { a Int, b Int } { KEY { a, b } };
             INSERT Q RELATION { TUPLE { a 2, b 20 }, TUPLE { a 3, b 30 } };
             INDEX q_b ON Q { b };",
        );
        let mut txn = db.begin().expect("begin");
        assert_eq!(
            txn.query("Q WHERE b = 20")
                .expect("late index")
                .collect()
                .expect("rows")
                .len(),
            1
        );
        assert_eq!(txn.probe("q_b", &[Value::Int(30)]).expect("probe").len(), 1);
        txn.rollback().expect("end");
    }

    /// The interpreter generator, run against a `SyncMode::Off` database.
    #[test]
    fn generated_identities_match_the_interpreter() {
        for seed in [1_u64, 7, 11, 42] {
            let mut rng = SplitMix(seed);
            for _ in 0..4 {
                let tmp = TempDir::new();
                let mut db = Database::open(
                    tmp.0.join("gen.rels"),
                    OpenOptions {
                        create: true,
                        sync: SyncMode::Off,
                        ..OpenOptions::default()
                    },
                )
                .expect("create");
                let r = gen_ints(&mut rng);
                let s = gen_ints(&mut rng);
                let t = gen_ints(&mut rng);
                install_ints(&mut db, "r", &r);
                install_ints(&mut db, "s", &s);
                install_ints(&mut db, "t", &t);
                let types = load_type_env(&mut db.pager).expect("types");
                let mut env = Env::with_types(types);
                env.insert_rel("r", r.clone()).expect("r");
                env.insert_rel("s", s.clone()).expect("s");
                env.insert_rel("t", t.clone()).expect("t");
                let mut txn = db.begin().expect("begin");

                let union = agree(&mut txn, &mut env, "r UNION r");
                assert_eq!(union, r);
                let cleared = agree(&mut txn, &mut env, "r MINUS r");
                assert!(cleared.is_empty());
                assert_eq!(cleared.heading(), r.heading());
                assert_eq!(agree(&mut txn, &mut env, "r JOIN TABLE_DEE"), r);
                assert!(agree(&mut txn, &mut env, "r JOIN TABLE_DUM").is_empty());
                assert_eq!(
                    agree(&mut txn, &mut env, "r JOIN s"),
                    agree(&mut txn, &mut env, "s JOIN r")
                );
                assert_eq!(
                    agree(&mut txn, &mut env, "(r JOIN s) JOIN t"),
                    agree(&mut txn, &mut env, "r JOIN (s JOIN t)")
                );
                let name = r.heading().attrs()[0].name.as_str();
                let by = r
                    .heading()
                    .attrs()
                    .iter()
                    .map(|attr| attr.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                agree(&mut txn, &mut env, &format!("r TOP 1 BY {{ {by} }}"));
                agree(
                    &mut txn,
                    &mut env,
                    &format!("r TOP 1 TO 3 BY {{ {by} }} AS ord"),
                );
                let projected = format!("r {{ {name} }}");
                assert_eq!(
                    agree(&mut txn, &mut env, &projected),
                    agree(&mut txn, &mut env, &format!("{projected} {{ {name} }}"))
                );
                assert_eq!(
                    agree(
                        &mut txn,
                        &mut env,
                        "(r MATCHING s) UNION (r NOT MATCHING s)"
                    ),
                    r
                );
                assert!(
                    agree(
                        &mut txn,
                        &mut env,
                        "(r MATCHING s) INTERSECT (r NOT MATCHING s)"
                    )
                    .is_empty()
                );
                if r.heading() == s.heading() {
                    agree(&mut txn, &mut env, "r INTERSECT s");
                    agree(&mut txn, &mut env, "r MINUS s");
                } else if !shares(&r, &s) {
                    agree(&mut txn, &mut env, "r TIMES s");
                }
                agree(&mut txn, &mut env, "SUMMARIZE r : { n := COUNT() }");
                agree(&mut txn, &mut env, &format!("r GROUP {{ {name} }} AS g"));
                agree(
                    &mut txn,
                    &mut env,
                    &format!("r GROUP {{ {name} }} AS g UNGROUP g"),
                );
                if r.heading().get(&Ident::new("a").expect("a")).is_some() {
                    assert_eq!(
                        agree(&mut txn, &mut env, "r WHERE a >= 1 AND a <= 2"),
                        agree(&mut txn, &mut env, "r WHERE a >= 1 WHERE a <= 2")
                    );
                    agree(&mut txn, &mut env, "r WHERE a = 1 OR a = 2");
                    agree(&mut txn, &mut env, "r WHERE NOT (a = 1)");
                    agree(&mut txn, &mut env, "r EXTEND { n := a } EXTEND { m := n }");
                    if r.is_empty() {
                        assert!(agree(&mut txn, &mut env, "r EXTEND { x := 1 / 0 }").is_empty());
                    } else {
                        agree_outcome(&mut txn, &mut env, "r EXTEND { x := 1 / 0 }");
                    }
                }
                txn.rollback().expect("end");
            }
        }
    }

    struct SplitMix(u64);

    impl SplitMix {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
    }

    fn gen_ints(rng: &mut SplitMix) -> RelationValue {
        let mask = rng.below(7) + 1;
        let mut names = Vec::new();
        for (index, name) in ["a", "b", "c"].into_iter().enumerate() {
            if mask & (1 << index) != 0 {
                names.push(name);
            }
        }
        let mut rows = Vec::new();
        for _ in 0..rng.below(7) {
            rows.push(
                (0..names.len())
                    .map(|_| rng.below(4) as i64)
                    .collect::<Vec<_>>(),
            );
        }
        RelationValue::try_new(
            heading(
                names
                    .iter()
                    .map(|name| (*name, int_ty()))
                    .collect::<Vec<_>>(),
            ),
            rows.into_iter().map(|row: Vec<i64>| {
                Tuple::new(row.into_iter().map(Value::Int).collect::<Vec<_>>())
            }),
        )
        .expect("relation")
    }

    fn shares(left: &RelationValue, right: &RelationValue) -> bool {
        left.heading()
            .attrs()
            .iter()
            .any(|attr| right.heading().get(&attr.name).is_some())
    }

    fn install_ints(db: &mut Database, name: &str, relation: &RelationValue) {
        let cols: Vec<_> = relation
            .heading()
            .attrs()
            .iter()
            .map(|attr| attr.name.as_str().to_owned())
            .collect();
        let listed = cols.join(", ");
        let typed = cols
            .iter()
            .map(|col| format!("{col} Int"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut tuples = Vec::new();
        for tuple in relation.iter() {
            let fields = cols
                .iter()
                .zip(tuple.values())
                .map(|(col, value)| {
                    let Value::Int(n) = value else {
                        panic!("int");
                    };
                    format!("{col} {n}")
                })
                .collect::<Vec<_>>()
                .join(", ");
            tuples.push(format!("TUPLE {{ {fields} }}"));
        }
        let insert = if tuples.is_empty() {
            String::new()
        } else {
            format!("INSERT {name} RELATION {{ {} }};", tuples.join(", "))
        };
        exec(
            db,
            &format!("RELATION {name} {{ {typed} }} {{ KEY {{ {listed} }} }};{insert}"),
        );
    }
}
