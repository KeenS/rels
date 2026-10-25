//! The only page map. A write replaces the resident image. Abort puts the old one back.
//!
//! Clock drops a clean unpinned page. A dirty page spills instead of being written to the
//! database file. `write_page` is how tests and the freelist change an image; commit logs
//! the images that are already dirty and does not build them here.
//!
//! Commit appends those images to the WAL. The main file receives a page only at checkpoint,
//! except the salt handshake, which writes a copy of the last committed page 0.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::limits::{
    ALLOWED_PAGE_SIZES, DEFAULT_BUFFER_POOL, DEFAULT_CHECKPOINT_FRAMES, DEFAULT_OVERLAY_SPILL,
    DEFAULT_PAGE_SIZE, MAX_MEMORY_CAP,
};
use crate::storage::freelist::{Trunk, decode_trunk, encode_trunk, trunk_capacity};
use crate::storage::page::{Page0, verify};
use crate::storage::vfs::Storage;
use crate::storage::wal::{self, FrameSpec, Scan, SyncMode};

const DB_NAME: &str = "db";
const WAL_NAME: &str = "db.rels-wal";
/// Bytes charged to one spill-index entry. Eight mebibytes of entries is the cap.
const SPILL_ENTRY_BYTES: usize = 32;
/// Acknowledged `Normal` commits that make the next call sync the WAL.
const NORMAL_SYNC_COMMITS: u32 = 100;
/// How long acknowledged `Normal` commits may sit unsynced.
const NORMAL_SYNC_WAIT: Duration = Duration::from_millis(10);

/// Where a test stops a durable operation. The pager returns [`ErrorKind::Aborted`] and does not roll back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Halt {
    /// WAL header and handshake frame are durable. The main file is unchanged.
    HandshakeWalSync,
    /// The handshake image has been synced to the main file. No commit frame yet.
    HandshakeMainSync,
    /// A failed commit restored the pre-handshake page 0. The WAL still holds the handshake frame.
    RestoreMainSync,
    /// Recovery has synced replayed pages. The WAL is not truncated yet.
    ReplayMainSync,
    /// Checkpoint has synced the WAL and has not written the main file.
    CheckpointWalSync,
    /// Checkpoint has synced the main file and has not truncated the WAL.
    CheckpointMainSync,
    /// Recovery truncated a WAL with no commit and has not synced the directory.
    NoCommitTruncate,
}

/// What `open` did with a WAL. A clean file leaves [`OpenRecovery::happened`] false.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OpenRecovery {
    /// A non-empty WAL was replayed or discarded.
    pub happened: bool,
    /// Page frames in the committed prefix.
    pub frames_redone: u64,
    /// Frames after the commit, or every frame when the log has no commit.
    pub frames_dropped: u64,
}

/// Numbers for one successful `commit_frames` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CommitReport {
    /// Transaction id written into the commit frame, or the current id when nothing was dirty.
    pub txn_id: u64,
    /// Bytes appended to the WAL for this transaction.
    pub wal_bytes: u64,
    /// Page frames logged.
    pub dirty_pages: u32,
    /// Microseconds inside the WAL sync.
    pub sync_micros: u64,
}

/// Numbers for one successful checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CheckpointReport {
    /// Page frames copied into the main file.
    pub frames: u64,
    /// Bytes of those page images.
    pub bytes: u64,
    /// Microseconds spent in the checkpoint.
    pub micros: u64,
}

/// Knobs for the pool. `open` of a database checks the same floors later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PagerOptions {
    /// 4096, 8192, 16384, or 32768.
    pub page_size: u32,
    /// Resident bytes, clean and dirty.
    pub pool_budget: usize,
    /// Resident dirty bytes before a page is appended to the spill area.
    pub overlay_spill: usize,
    /// Spill-index entries before [`ErrorKind::Limits`].
    pub spill_entries: usize,
    /// When the WAL is synced. The default is [`SyncMode::Full`].
    pub sync: SyncMode,
    /// Page frames plus the commit frame. The default is 1024.
    pub checkpoint_frames: u32,
    /// Test stop. Production opens leave this empty.
    pub halt: Option<Halt>,
}

impl Default for PagerOptions {
    fn default() -> Self {
        Self {
            page_size: DEFAULT_PAGE_SIZE,
            pool_budget: DEFAULT_BUFFER_POOL,
            overlay_spill: DEFAULT_OVERLAY_SPILL,
            spill_entries: (8 * 1024 * 1024) / SPILL_ENTRY_BYTES,
            sync: SyncMode::Full,
            checkpoint_frames: DEFAULT_CHECKPOINT_FRAMES,
            halt: None,
        }
    }
}

/// One page image. Callers share it with [`Arc`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageImage {
    /// `page_size` bytes, including the trailer when the page is sealed.
    pub bytes: Vec<u8>,
}

/// Where a spilled generation lives. Undo keeps this after a later write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SpillLoc {
    /// Increases every time a page is appended.
    pub generation: u64,
    /// Byte offset in the spill area.
    pub offset: u64,
    /// Byte length. A page image.
    pub len: u32,
}

#[derive(Clone, Debug)]
enum Undo {
    Image(Arc<PageImage>),
    Spilled(SpillLoc),
    Absent,
}

struct Slot {
    image: Arc<PageImage>,
    pins: u32,
    referenced: bool,
}

/// Buffer pool over one [`Storage`] directory.
pub(crate) struct Pager<S> {
    storage: S,
    page_size: u32,
    committed_page_count: u32,
    pool: HashMap<u32, Slot>,
    clock: Vec<u32>,
    hand: usize,
    spill_index: HashMap<u32, SpillLoc>,
    spill: Vec<u8>,
    next_generation: u64,
    txn_undo: HashMap<u32, Undo>,
    stmt_undo: HashMap<u32, Undo>,
    pool_budget: usize,
    overlay_spill: usize,
    spill_entries: usize,
    sync: SyncMode,
    checkpoint_frames: u32,
    halt: Option<Halt>,
    read_only: bool,
    poisoned: bool,
    /// Page id to the offset of its latest frame header.
    wal_index: HashMap<u32, u64>,
    /// Byte length of the current incarnation, including the header.
    wal_end: u64,
    /// Chain CRC of the last frame in this incarnation.
    chain_crc: u32,
    /// Salt of the open incarnation. `None` after checkpoint or open.
    incarnation_salt: Option<u64>,
    /// Page frames and commit frames since the last checkpoint.
    frames_since_checkpoint: u32,
    unsynced_commits: u32,
    unsynced_since: Option<Instant>,
    /// Pre-handshake page 0, kept until this incarnation's first commit is durable.
    handshake_restore: Option<Vec<u8>>,
    recovery: OpenRecovery,
    commit_report: Option<CommitReport>,
    checkpoint_report: Option<CheckpointReport>,
}

impl<S: Storage> Pager<S> {
    /// Create `db` and seal a fresh page 0.
    pub(crate) fn create(mut storage: S, options: PagerOptions) -> Result<Self> {
        let options = checked(options)?;
        let bytes = Page0::fresh(options.page_size)?.encode()?;
        let path = db_path();
        storage.create(path)?;
        storage.write_at(path, &bytes, 0)?;
        storage.sync(path)?;
        storage.sync_dir()?;
        let mut pager = Self::empty(storage, &options, 1);
        pager.insert_new(0, Arc::new(PageImage { bytes }))?;
        Ok(pager)
    }

    /// Recover if needed, then read page 0.
    pub(crate) fn open(storage: S, options: PagerOptions) -> Result<Self> {
        Self::open_mode(storage, options, false)
    }

    /// Open without replaying. A non-empty WAL is [`ErrorKind::NeedsRecovery`].
    pub(crate) fn open_read_only(storage: S, options: PagerOptions) -> Result<Self> {
        Self::open_mode(storage, options, true)
    }

    fn open_mode(storage: S, options: PagerOptions, read_only: bool) -> Result<Self> {
        let options = checked(options)?;
        let mut pager = Self::boot(storage, &options, read_only);
        pager.recover()?;
        Ok(pager)
    }

    fn boot(storage: S, options: &PagerOptions, read_only: bool) -> Self {
        let mut pager = Self::empty(storage, options, 0);
        pager.read_only = read_only;
        pager
    }

    /// Give the directory back. The pool is dropped.
    pub(crate) fn into_storage(self) -> S {
        self.storage
    }

    /// Recovery performed by `open`. Create leaves this empty.
    pub(crate) fn recovery(&self) -> OpenRecovery {
        self.recovery
    }

    /// The commit report from the last successful [`Self::commit_frames`], if the caller has not taken it.
    pub(crate) fn take_commit_report(&mut self) -> Option<CommitReport> {
        self.commit_report.take()
    }

    /// The checkpoint report from the last successful [`Self::checkpoint`], if the caller has not taken it.
    pub(crate) fn take_checkpoint_report(&mut self) -> Option<CheckpointReport> {
        self.checkpoint_report.take()
    }

    /// The visible page 0 header.
    pub(crate) fn header(&mut self) -> Result<Page0> {
        let image = self.fetch(0)?;
        Page0::decode(&image.bytes)
    }

    /// Load a page into the pool and return the visible image.
    pub(crate) fn get(&mut self, id: u32) -> Result<Arc<PageImage>> {
        self.load(id)
    }

    /// Pin a page. A pinned page is not evicted or spilled.
    pub(crate) fn pin(&mut self, id: u32) -> Result<Arc<PageImage>> {
        let image = self.load(id)?;
        let slot = self.pool.get_mut(&id).ok_or_else(|| internal("pin"))?;
        slot.pins = slot
            .pins
            .checked_add(1)
            .ok_or_else(|| internal("pin overflow"))?;
        Ok(image)
    }

    /// Drop one pin.
    pub(crate) fn unpin(&mut self, id: u32) -> Result<()> {
        let slot = self.pool.get_mut(&id).ok_or_else(|| internal("unpin"))?;
        if slot.pins == 0 {
            return Err(internal("unpin"));
        }
        slot.pins -= 1;
        Ok(())
    }

    /// Replace the visible image and remember the previous one for abort.
    ///
    /// Commit does not call this. It logs pages that are already dirty.
    pub(crate) fn write_page(&mut self, id: u32, bytes: Vec<u8>) -> Result<()> {
        if self.read_only {
            return Err(Error::new(
                ErrorKind::Unsupported("read-only"),
                "database is read-only",
            ));
        }
        if bytes.len() != self.page_size as usize {
            return Err(internal("page width"));
        }
        self.check_id(id)?;
        self.touch(id)?;
        let image = Arc::new(PageImage { bytes });
        if let Some(slot) = self.pool.get_mut(&id) {
            slot.image = image;
            slot.referenced = true;
        } else {
            self.ensure_slots(1)?;
            self.pool.insert(
                id,
                Slot {
                    image,
                    pins: 0,
                    referenced: true,
                },
            );
            self.clock.push(id);
        }
        self.spill_index.remove(&id);
        self.spill_overflow()
    }

    /// Append one dirty page to the spill area and drop its resident image.
    pub(crate) fn spill(&mut self, id: u32) -> Result<()> {
        if self.pins_of(id) > 0 {
            return Err(internal("spill of a pinned page"));
        }
        if !self.is_dirty(id) || !self.pool.contains_key(&id) {
            return Err(internal("spill of a clean page"));
        }
        self.spill_one(id)
    }

    /// Allocate a zero page from the freelist, or by extending the file one page.
    pub(crate) fn alloc(&mut self) -> Result<u32> {
        self.pin(0)?;
        let result = self.alloc_body();
        self.unpin(0)?;
        let id = result?;
        self.assert_partition()?;
        Ok(id)
    }

    /// Push `id` onto the freelist. The page's old image stays available to abort.
    pub(crate) fn free(&mut self, id: u32) -> Result<()> {
        if id == 0 {
            return Err(corrupt(Some(0), "page 0 is not freeable"));
        }
        self.check_id(id)?;
        if self.pins_of(id) > 0 {
            return Err(internal("pinned free"));
        }
        if self.freelist_members()?.contains(&id) {
            return Err(corrupt(Some(id), "page is already free"));
        }
        self.pin(0)?;
        let head = self.header()?.freelist_head;
        if head != 0 {
            self.pin(head)?;
        }
        let result = self.release(id, head);
        if head != 0 {
            self.unpin(head)?;
        }
        self.unpin(0)?;
        result?;
        self.assert_partition()
    }

    /// Keep the statement's writes. The transaction can still abort them.
    pub(crate) fn stmt_success(&mut self) {
        self.stmt_undo.clear();
    }

    /// Put this statement's pages back. The spill area keeps older generations.
    pub(crate) fn stmt_abort(&mut self) -> Result<()> {
        let undo = std::mem::take(&mut self.stmt_undo);
        self.restore(undo)
    }

    /// Put the transaction's pages back and truncate growth past the last baseline.
    pub(crate) fn txn_abort(&mut self) -> Result<()> {
        self.guard()?;
        self.rollback_pool()
    }

    /// Append one frame per dirty page, then a commit frame.
    ///
    /// An empty dirty set writes nothing. `SyncMode::Full` syncs the WAL before `Ok`.
    pub(crate) fn commit_frames(&mut self) -> Result<()> {
        self.guard()?;
        self.flush_unsynced_wal()?;
        if self.txn_undo.is_empty() && self.spill_index.is_empty() {
            let txn_id = self.header()?.next_txn_id;
            self.commit_report = Some(CommitReport {
                txn_id,
                wal_bytes: 0,
                dirty_pages: 0,
                sync_micros: 0,
            });
            return Ok(());
        }
        let txn_id = self.header()?.next_txn_id;
        self.ensure_incarnation()?;
        let wal_before = self.wal_end;
        let crc_before = self.chain_crc;
        let page_count = match self.stamp_page0(txn_id) {
            Ok(count) => count,
            Err(err) => return self.fail_uncommitted(wal_before, crc_before, err),
        };
        let logged = match self.append_txn_frames(txn_id, page_count) {
            Ok(logged) => logged,
            Err(err) => return self.fail_uncommitted(wal_before, crc_before, err),
        };
        let sync_started = Instant::now();
        if let Err(err) = self.sync_commit_frames() {
            return self.fail_uncommitted(wal_before, crc_before, err);
        }
        let wal_bytes = self.wal_end.saturating_sub(wal_before);
        let dirty_pages = u32::try_from(logged.len()).unwrap_or(u32::MAX);
        self.commit_report = Some(CommitReport {
            txn_id,
            wal_bytes,
            dirty_pages,
            sync_micros: elapsed_micros(sync_started),
        });
        self.acknowledge(page_count, logged);
        if self.frames_since_checkpoint >= self.checkpoint_frames
            && let Err(err) = self.checkpoint()
            && is_aborted(&err)
        {
            return Err(err);
        }
        Ok(())
    }

    /// Copy committed frames into the main file, then truncate the WAL to length 0.
    pub(crate) fn checkpoint(&mut self) -> Result<()> {
        let started = Instant::now();
        self.guard()?;
        self.flush_unsynced_wal()?;
        if self.wal_index.is_empty() {
            self.note_checkpoint(0, 0, started);
            return Ok(());
        }
        let frames = u64::try_from(self.wal_index.len()).unwrap_or(u64::MAX);
        let bytes = frames.saturating_mul(u64::from(self.page_size));
        self.storage.sync(wal_path())?;
        self.unsynced_commits = 0;
        self.unsynced_since = None;
        self.halt_at(Halt::CheckpointWalSync)?;
        let image = self.write_checkpoint_pages()?;
        self.storage.sync(db_path())?;
        self.halt_at(Halt::CheckpointMainSync)?;
        let page_count = Page0::decode(&image)?.page_count;
        self.append_frame(wal::FLAG_CHECKPOINT, 0, 0, page_count, &[])?;
        self.storage.sync(wal_path())?;
        self.storage
            .truncate(wal_path(), 0)
            .map_err(|err| self.mark_poison(err))?;
        self.storage
            .sync_dir()
            .map_err(|err| self.mark_poison(err))?;
        self.wal_index.clear();
        self.wal_end = 0;
        self.chain_crc = 0;
        self.incarnation_salt = None;
        self.frames_since_checkpoint = 0;
        self.install_clean_page0(image);
        self.note_checkpoint(frames, bytes, started);
        Ok(())
    }

    /// Sync the WAL through the last acknowledged commit. Does not checkpoint.
    pub(crate) fn sync_log(&mut self) -> Result<()> {
        self.guard()?;
        if self.wal_len()? > 0 {
            self.storage.sync(wal_path())?;
        }
        self.unsynced_commits = 0;
        self.unsynced_since = None;
        Ok(())
    }

    /// Checkpoint when a log is open, then unlink a zero-length WAL. Does not write page 0 itself.
    pub(crate) fn close(&mut self) -> Result<()> {
        self.guard()?;
        self.flush_unsynced_wal()?;
        if self.wal_len()? > 0 {
            self.checkpoint()?;
        }
        if self.wal_exists()? {
            self.storage.unlink(wal_path())?;
            self.storage.sync_dir()?;
        }
        Ok(())
    }

    fn ensure_incarnation(&mut self) -> Result<()> {
        if self.wal_len_checked()? > 0 {
            return Ok(());
        }
        let preimage = self.read_db_page0()?;
        verify(0, &preimage)?;
        let mut header = Page0::decode(&preimage)?;
        let salt = next_salt(header.wal_salt);
        header.wal_salt = salt;
        header.checkpoint_covers_wal = false;
        let patched = header.encode()?;
        let chain = self.write_handshake(&patched, salt)?;
        if let Err(err) = self.storage.sync(wal_path()) {
            self.abandon_new_wal()?;
            self.rollback_pool()?;
            return Err(err);
        }
        self.storage.sync_dir()?;
        self.halt_at(Halt::HandshakeWalSync)?;
        self.storage.write_at(db_path(), &patched, 0)?;
        if let Err(err) = self.storage.sync(db_path()) {
            self.handshake_restore = Some(preimage);
            return self.fail_uncommitted(0, 0, err);
        }
        let end = wal::HEADER_LEN
            .checked_add(wal::FRAME_HEADER_LEN)
            .and_then(|n| n.checked_add(u64::from(self.page_size)))
            .ok_or_else(|| internal("wal length"))?;
        self.incarnation_salt = Some(salt);
        self.chain_crc = chain;
        self.wal_end = end;
        self.handshake_restore = Some(preimage);
        self.halt_at(Halt::HandshakeMainSync)?;
        Ok(())
    }

    fn write_handshake(&mut self, patched: &[u8], salt: u64) -> Result<u32> {
        self.ensure_wal_file()?;
        let header = wal::encode_header(self.page_size, salt);
        let prev = wal::stored_header_crc(&header);
        let (frame, chain) = wal::encode_frame(
            prev,
            FrameSpec {
                page_id: 0,
                txn_id: 0,
                flags: wal::FLAG_PAGE,
                page_count: 0,
            },
            patched,
        )?;
        self.storage.write_at(wal_path(), &header, 0)?;
        self.storage.write_at(wal_path(), &frame, wal::HEADER_LEN)?;
        Ok(chain)
    }

    fn stamp_page0(&mut self, txn_id: u64) -> Result<u32> {
        let salt = self.incarnation_salt.ok_or_else(|| internal("salt"))?;
        let undo = self.current_undo(0);
        self.txn_undo.entry(0).or_insert(undo);
        let bytes = self.fetch(0)?.bytes.clone();
        let mut header = Page0::decode(&bytes)?;
        header.wal_salt = salt;
        header.checkpoint_covers_wal = false;
        header.next_txn_id = txn_id.checked_add(1).ok_or_else(|| internal("txn id"))?;
        let page_count = header.page_count;
        let image = Arc::new(PageImage {
            bytes: header.encode()?,
        });
        if let Some(slot) = self.pool.get_mut(&0) {
            slot.image = image;
            slot.referenced = true;
        } else {
            self.insert_new(0, image)?;
        }
        self.spill_index.remove(&0);
        Ok(page_count)
    }

    fn append_txn_frames(&mut self, txn_id: u64, page_count: u32) -> Result<Vec<(u32, u64)>> {
        let mut ids: Vec<u32> = self.txn_undo.keys().copied().collect();
        ids.sort_unstable();
        let mut logged = Vec::with_capacity(ids.len());
        for id in ids {
            let image = self.log_image(id)?;
            let offset = self.append_frame(wal::FLAG_PAGE, id, txn_id, page_count, &image)?;
            logged.push((id, offset));
        }
        self.append_frame(wal::FLAG_COMMIT, 0, txn_id, page_count, &[])?;
        Ok(logged)
    }

    fn append_frame(
        &mut self,
        flags: u32,
        page_id: u32,
        txn_id: u64,
        page_count: u32,
        image: &[u8],
    ) -> Result<u64> {
        let offset = self.wal_end;
        if offset < wal::HEADER_LEN {
            return Err(internal("frame at offset 0"));
        }
        let (bytes, chain) = wal::encode_frame(
            self.chain_crc,
            FrameSpec {
                page_id,
                txn_id,
                flags,
                page_count,
            },
            image,
        )?;
        self.storage.write_at(wal_path(), &bytes, offset)?;
        let len = u64::try_from(bytes.len()).map_err(|_| internal("frame length"))?;
        self.wal_end = offset
            .checked_add(len)
            .ok_or_else(|| internal("wal length"))?;
        self.chain_crc = chain;
        Ok(offset)
    }

    fn sync_commit_frames(&mut self) -> Result<()> {
        match self.sync {
            SyncMode::Full => self.storage.sync(wal_path()),
            SyncMode::Normal => {
                if self.unsynced_since.is_none() {
                    self.unsynced_since = Some(Instant::now());
                }
                self.unsynced_commits = self.unsynced_commits.saturating_add(1);
                Ok(())
            }
            SyncMode::Off => Ok(()),
        }
    }

    fn acknowledge(&mut self, page_count: u32, logged: Vec<(u32, u64)>) {
        let frames = u32::try_from(logged.len())
            .unwrap_or(u32::MAX)
            .saturating_add(1);
        self.frames_since_checkpoint = self.frames_since_checkpoint.saturating_add(frames);
        for (id, offset) in logged {
            self.wal_index.insert(id, offset);
        }
        self.spill_index.clear();
        self.spill.clear();
        self.next_generation = 1;
        self.txn_undo.clear();
        self.stmt_undo.clear();
        self.committed_page_count = page_count;
        self.handshake_restore = None;
    }

    fn fail_uncommitted(&mut self, wal_before: u64, crc_before: u32, err: Error) -> Result<()> {
        if is_aborted(&err) {
            return Err(err);
        }
        self.fail_commit(wal_before, crc_before)?;
        Err(err)
    }

    fn fail_commit(&mut self, wal_before: u64, crc_before: u32) -> Result<()> {
        if let Some(preimage) = self.handshake_restore.take() {
            self.storage
                .write_at(db_path(), &preimage, 0)
                .map_err(|err| self.mark_poison(err))?;
            self.storage
                .sync(db_path())
                .map_err(|err| self.mark_poison(err))?;
            self.halt_at(Halt::RestoreMainSync)?;
            self.storage
                .truncate(wal_path(), 0)
                .map_err(|err| self.mark_poison(err))?;
            self.storage
                .sync_dir()
                .map_err(|err| self.mark_poison(err))?;
            self.wal_end = 0;
            self.chain_crc = 0;
            self.incarnation_salt = None;
            self.wal_index.clear();
            self.frames_since_checkpoint = 0;
        } else if self.wal_exists()? {
            self.storage
                .truncate(wal_path(), wal_before)
                .map_err(|err| self.mark_poison(err))?;
            self.storage
                .sync_dir()
                .map_err(|err| self.mark_poison(err))?;
            self.wal_end = wal_before;
            self.chain_crc = crc_before;
        }
        self.rollback_pool()
    }

    fn write_checkpoint_pages(&mut self) -> Result<Vec<u8>> {
        let mut ids: Vec<u32> = self.wal_index.keys().copied().collect();
        ids.sort_unstable();
        let mut page0 = None;
        for id in ids {
            let offset = *self
                .wal_index
                .get(&id)
                .ok_or_else(|| internal("checkpoint page"))?;
            let image = self.read_wal_image(offset, id)?;
            if id == 0 {
                page0 = Some(image);
                continue;
            }
            let at = u64::from(id) * u64::from(self.page_size);
            self.storage.write_at(db_path(), &image, at)?;
        }
        let Some(image) = page0 else {
            return Err(internal("checkpoint has no page 0"));
        };
        let mut header = Page0::decode(&image)?;
        header.checkpoint_covers_wal = true;
        let image = header.encode()?;
        self.storage.write_at(db_path(), &image, 0)?;
        Ok(image)
    }

    fn install_clean_page0(&mut self, bytes: Vec<u8>) {
        if self.is_dirty(0) {
            return;
        }
        if let Some(slot) = self.pool.get_mut(&0) {
            slot.image = Arc::new(PageImage { bytes });
            slot.referenced = true;
        }
    }

    fn recover(&mut self) -> Result<()> {
        let wal_len = self.wal_len()?;
        if self.read_only && wal_len > 0 {
            return Err(Error::new(
                ErrorKind::NeedsRecovery,
                "read-only database has a WAL",
            ));
        }
        if (1..wal::HEADER_LEN).contains(&wal_len) {
            return Err(corrupt(None, "WAL header is truncated"));
        }
        let page0 = self.read_db_page0()?;
        if verify(0, &page0).is_err() {
            if wal_len == 0 {
                return Err(corrupt(Some(0), "page checksum does not match"));
            }
            let scan = self.read_scan()?;
            let image = repair_source(&scan)?;
            self.storage.write_at(db_path(), &image, 0)?;
            self.storage.sync(db_path())?;
            return self.recover_chain(image, scan);
        }
        let header = Page0::decode(&page0)?;
        if header.page_size != self.page_size {
            return Err(corrupt(Some(0), "page size does not match the image"));
        }
        self.truncate_extension(header.page_count)?;
        if wal_len == 0 {
            return self.finish_open(page0, header.page_count);
        }
        let scan = self.read_scan()?;
        self.recover_chain(page0, scan)
    }

    fn recover_chain(&mut self, page0: Vec<u8>, scan: Scan) -> Result<()> {
        let header = Page0::decode(&page0)?;
        let commit_at = scan
            .frames
            .iter()
            .rposition(|frame| frame.flags & wal::FLAG_COMMIT != 0);
        let salt_ok = header.wal_salt != 0 && header.wal_salt == scan.header.salt;
        if !salt_ok {
            if commit_at.is_some() {
                return Err(corrupt(None, "WAL salt does not match page 0"));
            }
            return self.drop_wal_trust_main(page0, header.page_count, scan.frames.len());
        }
        let Some(commit_at) = commit_at else {
            return self.drop_wal_trust_main(page0, header.page_count, scan.frames.len());
        };
        let redone = scan
            .frames
            .iter()
            .take(commit_at.saturating_add(1))
            .filter(|frame| frame.flags & wal::FLAG_PAGE != 0)
            .count();
        let dropped = scan
            .frames
            .len()
            .saturating_sub(commit_at.saturating_add(1));
        self.replay(&scan, commit_at)?;
        self.halt_at(Halt::ReplayMainSync)?;
        self.truncate_wal_raw(0)?;
        self.storage.sync_dir()?;
        let bytes = self.read_db_page0()?;
        let header = Page0::decode(&bytes)?;
        self.note_recovery(redone, dropped);
        self.finish_open(bytes, header.page_count)
    }

    fn drop_wal_trust_main(
        &mut self,
        page0: Vec<u8>,
        page_count: u32,
        dropped: usize,
    ) -> Result<()> {
        if self.wal_exists()? {
            self.storage.truncate(wal_path(), 0)?;
        }
        self.halt_at(Halt::NoCommitTruncate)?;
        self.storage.sync_dir()?;
        self.note_recovery(0, dropped);
        self.finish_open(page0, page_count)
    }

    fn replay(&mut self, scan: &Scan, commit_at: usize) -> Result<()> {
        let mut latest: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
        for frame in scan.frames.iter().take(commit_at + 1) {
            if frame.flags & wal::FLAG_PAGE != 0 {
                latest.insert(frame.page_id, frame.image.clone());
            }
        }
        let commit = &scan.frames[commit_at];
        let page_count = commit.page_count;
        if page_count == 0 {
            return Err(corrupt(Some(0), "commit page_count is zero"));
        }
        let raw = latest
            .get(&0)
            .ok_or_else(|| corrupt(Some(0), "commit has no page 0"))?;
        let mut header = Page0::decode(raw)?;
        header.page_count = page_count;
        header.next_txn_id = header.next_txn_id.max(commit.txn_id.saturating_add(1));
        let page0 = header.encode()?;
        for (id, image) in &latest {
            if *id == 0 || *id >= page_count {
                continue;
            }
            verify(*id, image)?;
        }
        for (id, image) in &latest {
            if *id == 0 || *id >= page_count {
                continue;
            }
            let at = u64::from(*id) * u64::from(self.page_size);
            self.storage.write_at(db_path(), image, at)?;
        }
        self.storage.write_at(db_path(), &page0, 0)?;
        self.storage.sync(db_path())?;
        let len = u64::from(page_count) * u64::from(self.page_size);
        if self.storage.len(db_path())? != len {
            self.storage.truncate(db_path(), len)?;
        }
        Ok(())
    }

    fn finish_open(&mut self, page0: Vec<u8>, page_count: u32) -> Result<()> {
        self.committed_page_count = page_count;
        self.pool.clear();
        self.clock.clear();
        self.hand = 0;
        self.wal_index.clear();
        self.wal_end = 0;
        self.chain_crc = 0;
        self.incarnation_salt = None;
        self.frames_since_checkpoint = 0;
        self.handshake_restore = None;
        self.insert_new(0, Arc::new(PageImage { bytes: page0 }))
    }

    fn truncate_extension(&mut self, page_count: u32) -> Result<()> {
        let expect = u64::from(page_count) * u64::from(self.page_size);
        let len = self.storage.len(db_path())?;
        if len == expect {
            return Ok(());
        }
        if len < expect {
            return Err(corrupt(Some(0), "file length does not match page_count"));
        }
        let mut rest = expect;
        while rest < len {
            let chunk = usize::try_from((len - rest).min(8192))
                .map_err(|_| corrupt(Some(0), "file is too large"))?;
            let mut buf = vec![0u8; chunk];
            self.storage.read_at(db_path(), &mut buf, rest)?;
            if buf.iter().any(|byte| *byte != 0) {
                return Err(corrupt(Some(0), "file tail is not zero"));
            }
            rest = rest
                .checked_add(chunk as u64)
                .ok_or_else(|| corrupt(Some(0), "file is too large"))?;
        }
        if self.read_only {
            return Ok(());
        }
        // Publish the shorter length before replay syncs. A pending truncate would
        // keep that sync from becoming durable.
        self.storage.truncate(db_path(), expect)?;
        self.storage.sync_dir()
    }

    fn read_scan(&mut self) -> Result<Scan> {
        let len = self.wal_len_checked()?;
        let len_usize = usize::try_from(len).map_err(|_| corrupt(None, "WAL is too large"))?;
        let mut bytes = vec![0u8; len_usize];
        self.storage.read_at(wal_path(), &mut bytes, 0)?;
        let scan = wal::scan(&bytes)?;
        if scan.header.page_size != self.page_size {
            return Err(corrupt(None, "WAL page size does not match"));
        }
        Ok(scan)
    }

    fn rollback_pool(&mut self) -> Result<()> {
        let undo = std::mem::take(&mut self.txn_undo);
        self.stmt_undo.clear();
        self.restore(undo)?;
        self.spill_index.clear();
        self.spill.clear();
        self.next_generation = 1;
        if self.read_only {
            return Ok(());
        }
        let len = u64::from(self.committed_page_count) * u64::from(self.page_size);
        if self.storage.len(db_path())? != len {
            self.storage.truncate(db_path(), len)?;
            self.storage.sync_dir()?;
        }
        Ok(())
    }

    fn abandon_new_wal(&mut self) -> Result<()> {
        if let Err(err) = self.truncate_wal_raw(0) {
            return Err(self.mark_poison(err));
        }
        if let Err(err) = self.storage.sync_dir() {
            return Err(self.mark_poison(err));
        }
        self.wal_end = 0;
        self.chain_crc = 0;
        self.incarnation_salt = None;
        Ok(())
    }

    fn truncate_wal_raw(&mut self, len: u64) -> Result<()> {
        if self.wal_exists()? {
            self.storage.truncate(wal_path(), len)?;
        }
        Ok(())
    }

    fn log_image(&mut self, id: u32) -> Result<Vec<u8>> {
        if let Some(slot) = self.pool.get(&id) {
            return Ok(slot.image.bytes.clone());
        }
        if let Some(loc) = self.spill_index.get(&id).copied() {
            return self.read_spill(loc);
        }
        Err(internal("dirty page has no image"))
    }

    fn read_wal_image(&mut self, offset: u64, id: u32) -> Result<Vec<u8>> {
        let at = offset
            .checked_add(wal::FRAME_HEADER_LEN)
            .ok_or_else(|| corrupt(Some(id), "WAL frame offset is too large"))?;
        let mut image = vec![0u8; self.page_size as usize];
        self.storage.read_at(wal_path(), &mut image, at)?;
        verify(id, &image)?;
        Ok(image)
    }

    fn read_db_page0(&mut self) -> Result<Vec<u8>> {
        let mut bytes = vec![0u8; self.page_size as usize];
        self.storage.read_at(db_path(), &mut bytes, 0)?;
        Ok(bytes)
    }

    fn flush_unsynced_wal(&mut self) -> Result<()> {
        if self.sync != SyncMode::Normal {
            return Ok(());
        }
        let aged = self
            .unsynced_since
            .is_some_and(|start| start.elapsed() >= NORMAL_SYNC_WAIT);
        if self.unsynced_commits < NORMAL_SYNC_COMMITS && !aged {
            return Ok(());
        }
        if self.wal_len()? > 0 {
            self.storage.sync(wal_path())?;
        }
        self.unsynced_commits = 0;
        self.unsynced_since = None;
        Ok(())
    }

    fn ensure_wal_file(&mut self) -> Result<()> {
        if self.wal_exists()? {
            Ok(())
        } else {
            self.storage.create(wal_path())
        }
    }

    fn wal_exists(&self) -> Result<bool> {
        match self.storage.len(wal_path()) {
            Ok(_) => Ok(true),
            Err(err) if is_not_found(&err) => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn wal_len(&self) -> Result<u64> {
        match self.storage.len(wal_path()) {
            Ok(len) => Ok(len),
            Err(err) if is_not_found(&err) => Ok(0),
            Err(err) => Err(err),
        }
    }

    fn wal_len_checked(&self) -> Result<u64> {
        let len = self.wal_len()?;
        if (1..wal::HEADER_LEN).contains(&len) {
            return Err(corrupt(None, "WAL header is truncated"));
        }
        Ok(len)
    }

    fn halt_at(&self, point: Halt) -> Result<()> {
        if self.halt == Some(point) {
            Err(Error::new(ErrorKind::Aborted, "simulated crash"))
        } else {
            Ok(())
        }
    }

    fn guard(&self) -> Result<()> {
        if self.poisoned {
            Err(Error::new(ErrorKind::Poisoned, "pager is poisoned"))
        } else {
            Ok(())
        }
    }

    fn mark_poison(&mut self, err: Error) -> Error {
        self.poisoned = true;
        err
    }

    fn alloc_body(&mut self) -> Result<u32> {
        let head = self.header()?.freelist_head;
        if head == 0 {
            self.alloc_extend()
        } else {
            self.alloc_from_trunk(head)
        }
    }

    fn alloc_extend(&mut self) -> Result<u32> {
        let count = self.header()?.page_count;
        if count == u32::MAX {
            return Err(corrupt(None, "page_count is exhausted"));
        }
        self.ensure_slots(1)?;
        self.extend_file(count)?;
        self.update_header(|header| header.page_count = count + 1)?;
        self.install_fresh(count)?;
        Ok(count)
    }

    fn alloc_from_trunk(&mut self, head: u32) -> Result<u32> {
        let image = self.fetch(head)?;
        let mut trunk = decode_trunk(head, &image.bytes)?;
        if trunk.ids.is_empty() {
            let next = trunk.next;
            self.update_header(|header| header.freelist_head = next)?;
            self.install_fresh(head)?;
            return Ok(head);
        }
        let id = trunk.ids.pop().ok_or_else(|| internal("freelist pop"))?;
        self.pin(head)?;
        let result = if trunk.ids.is_empty() {
            self.popped_last(head, trunk.next, id)
        } else {
            self.popped_one(head, &trunk, id)
        };
        self.unpin(head)?;
        result
    }

    fn popped_one(&mut self, head: u32, trunk: &Trunk, id: u32) -> Result<u32> {
        self.ensure_slots(usize::from(!self.pool.contains_key(&id)))?;
        self.store_trunk(head, trunk)?;
        self.install_fresh(id)?;
        Ok(id)
    }

    fn popped_last(&mut self, head: u32, next: u32, id: u32) -> Result<u32> {
        let extra = usize::from(!self.pool.contains_key(&id))
            + usize::from(next != 0 && !self.pool.contains_key(&next));
        self.ensure_slots(extra)?;
        self.update_header(|header| header.freelist_head = next)?;
        self.release_unlinked(head, next)?;
        self.install_fresh(id)?;
        Ok(id)
    }

    fn release(&mut self, id: u32, head: u32) -> Result<()> {
        if head == 0 {
            if !self.pool.contains_key(&id) {
                self.ensure_slots(1)?;
            }
            self.store_trunk(
                id,
                &Trunk {
                    next: 0,
                    ids: Vec::new(),
                },
            )?;
            self.update_header(|header| header.freelist_head = id)?;
            return Ok(());
        }
        let image = self.fetch(head)?;
        let trunk = decode_trunk(head, &image.bytes)?;
        if trunk.ids.len() >= trunk_capacity(self.page_size) {
            if !self.pool.contains_key(&id) {
                self.ensure_slots(1)?;
            }
            self.store_trunk(
                id,
                &Trunk {
                    next: head,
                    ids: Vec::new(),
                },
            )?;
            self.update_header(|header| header.freelist_head = id)?;
            return Ok(());
        }
        let mut trunk = trunk;
        trunk.ids.push(id);
        self.store_trunk(head, &trunk)
    }

    /// `id` was just unlinked. `head` is the freelist head after that unlink.
    fn release_unlinked(&mut self, id: u32, head: u32) -> Result<()> {
        if head == 0 || self.trunk_len(head)? >= trunk_capacity(self.page_size) {
            let next = head;
            self.store_trunk(
                id,
                &Trunk {
                    next,
                    ids: Vec::new(),
                },
            )?;
            self.update_header(|header| header.freelist_head = id)?;
            return Ok(());
        }
        self.push_onto(head, id)
    }

    fn trunk_len(&mut self, id: u32) -> Result<usize> {
        let image = self.fetch(id)?;
        Ok(decode_trunk(id, &image.bytes)?.ids.len())
    }

    fn push_onto(&mut self, trunk_id: u32, id: u32) -> Result<()> {
        let image = self.fetch(trunk_id)?;
        let mut trunk = decode_trunk(trunk_id, &image.bytes)?;
        trunk.ids.push(id);
        self.store_trunk(trunk_id, &trunk)
    }

    fn install_fresh(&mut self, id: u32) -> Result<()> {
        if self.pins_of(id) > 0 {
            return Err(internal("pinned alloc"));
        }
        if !self.is_dirty(id) {
            self.pool.remove(&id);
            self.untrack(id);
            self.spill_index.remove(&id);
        }
        self.write_page(id, vec![0u8; self.page_size as usize])
    }

    fn store_trunk(&mut self, id: u32, trunk: &Trunk) -> Result<()> {
        self.write_page(id, encode_trunk(id, self.page_size, trunk)?)
    }

    fn update_header(&mut self, change: impl FnOnce(&mut Page0)) -> Result<()> {
        let image = self.fetch(0)?;
        let mut header = Page0::decode(&image.bytes)?;
        change(&mut header);
        self.write_page(0, header.encode()?)
    }

    fn extend_file(&mut self, id: u32) -> Result<()> {
        let offset = u64::from(id) * u64::from(self.page_size);
        let zeros = vec![0u8; self.page_size as usize];
        self.storage.write_at(db_path(), &zeros, offset)
    }

    fn load(&mut self, id: u32) -> Result<Arc<PageImage>> {
        self.check_id(id)?;
        self.fetch(id)
    }

    fn check_id(&mut self, id: u32) -> Result<()> {
        let count = self.header()?.page_count;
        if id >= count {
            Err(corrupt(Some(id), "page id is past the end"))
        } else {
            Ok(())
        }
    }

    fn fetch(&mut self, id: u32) -> Result<Arc<PageImage>> {
        if let Some(slot) = self.pool.get_mut(&id) {
            slot.referenced = true;
            return Ok(Arc::clone(&slot.image));
        }
        let bytes = if let Some(loc) = self.spill_index.get(&id).copied() {
            self.read_spill(loc)?
        } else if let Some(offset) = self.wal_index.get(&id).copied() {
            self.read_wal_image(offset, id)?
        } else {
            self.read_file(id)?
        };
        let image = Arc::new(PageImage { bytes });
        self.insert_new(id, Arc::clone(&image))?;
        Ok(image)
    }

    fn read_file(&mut self, id: u32) -> Result<Vec<u8>> {
        let mut bytes = vec![0u8; self.page_size as usize];
        let offset = u64::from(id) * u64::from(self.page_size);
        self.storage.read_at(db_path(), &mut bytes, offset)?;
        verify(id, &bytes)?;
        Ok(bytes)
    }

    fn read_spill(&self, loc: SpillLoc) -> Result<Vec<u8>> {
        let start =
            usize::try_from(loc.offset).map_err(|_| corrupt(None, "spill offset is too large"))?;
        let len =
            usize::try_from(loc.len).map_err(|_| corrupt(None, "spill length is too large"))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| corrupt(None, "spill offset is too large"))?;
        self.spill
            .get(start..end)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| corrupt(None, "spill record is out of range"))
    }

    fn insert_new(&mut self, id: u32, image: Arc<PageImage>) -> Result<()> {
        self.ensure_slots(1)?;
        self.pool.insert(
            id,
            Slot {
                image,
                pins: 0,
                referenced: true,
            },
        );
        self.clock.push(id);
        Ok(())
    }

    fn touch(&mut self, id: u32) -> Result<()> {
        if self.stmt_undo.contains_key(&id) {
            return Ok(());
        }
        let undo = self.current_undo(id);
        self.txn_undo.entry(id).or_insert_with(|| undo.clone());
        self.stmt_undo.insert(id, undo);
        Ok(())
    }

    fn current_undo(&self, id: u32) -> Undo {
        if let Some(slot) = self.pool.get(&id) {
            Undo::Image(Arc::clone(&slot.image))
        } else if let Some(loc) = self.spill_index.get(&id) {
            Undo::Spilled(*loc)
        } else {
            Undo::Absent
        }
    }

    fn restore(&mut self, undo: HashMap<u32, Undo>) -> Result<()> {
        for (id, version) in undo {
            match version {
                Undo::Image(image) => {
                    self.spill_index.remove(&id);
                    self.place(id, image)?;
                }
                Undo::Spilled(loc) => {
                    self.pool.remove(&id);
                    self.untrack(id);
                    self.spill_index.insert(id, loc);
                }
                Undo::Absent => {
                    self.pool.remove(&id);
                    self.untrack(id);
                    self.spill_index.remove(&id);
                }
            }
        }
        Ok(())
    }

    fn place(&mut self, id: u32, image: Arc<PageImage>) -> Result<()> {
        if let Some(slot) = self.pool.get_mut(&id) {
            slot.image = image;
            slot.referenced = true;
            return Ok(());
        }
        self.insert_new(id, image)
    }

    fn spill_overflow(&mut self) -> Result<()> {
        while self.dirty_resident() > self.overlay_spill {
            let Some(id) = self.spill_candidate() else {
                return Err(memory("dirty pages are pinned"));
            };
            self.spill_one(id)?;
        }
        Ok(())
    }

    fn spill_candidate(&self) -> Option<u32> {
        self.pool
            .iter()
            .filter(|(id, slot)| slot.pins == 0 && self.is_dirty(**id))
            .map(|(id, _)| *id)
            .min()
    }

    fn spill_one(&mut self, id: u32) -> Result<()> {
        if !self.spill_index.contains_key(&id) && self.spill_index.len() >= self.spill_entries {
            return Err(memory("spill index is full"));
        }
        let bytes = self
            .pool
            .get(&id)
            .ok_or_else(|| internal("spill"))?
            .image
            .bytes
            .clone();
        let len = u32::try_from(bytes.len()).map_err(|_| internal("page width"))?;
        let offset =
            u64::try_from(self.spill.len()).map_err(|_| memory("spill file is too large"))?;
        self.spill.extend_from_slice(&bytes);
        let generation = self.next_generation;
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .ok_or_else(|| internal("spill generation"))?;
        self.spill_index.insert(
            id,
            SpillLoc {
                generation,
                offset,
                len,
            },
        );
        self.pool.remove(&id);
        self.untrack(id);
        Ok(())
    }

    fn ensure_slots(&mut self, extra: usize) -> Result<()> {
        if extra == 0 {
            return Ok(());
        }
        let page = self.page_size as usize;
        let need = page.saturating_mul(extra);
        while self.resident_bytes().saturating_add(need) > self.pool_budget {
            if !self.evict_one_clean() {
                return Err(memory("buffer pool is full of pinned pages"));
            }
        }
        Ok(())
    }

    fn evict_one_clean(&mut self) -> bool {
        let passes = self.clock.len().saturating_mul(2);
        for _ in 0..passes {
            if self.clock.is_empty() {
                return false;
            }
            if self.hand >= self.clock.len() {
                self.hand = 0;
            }
            let id = self.clock[self.hand];
            let Some(slot) = self.pool.get(&id) else {
                self.untrack(id);
                continue;
            };
            if slot.pins > 0 || self.is_dirty(id) {
                self.advance_hand();
                continue;
            }
            if slot.referenced {
                if let Some(slot) = self.pool.get_mut(&id) {
                    slot.referenced = false;
                }
                self.advance_hand();
                continue;
            }
            self.pool.remove(&id);
            self.untrack(id);
            return true;
        }
        false
    }

    fn advance_hand(&mut self) {
        if self.clock.is_empty() {
            self.hand = 0;
        } else {
            self.hand = (self.hand + 1) % self.clock.len();
        }
    }

    fn untrack(&mut self, id: u32) {
        let Some(index) = self.clock.iter().position(|page| *page == id) else {
            return;
        };
        self.clock.remove(index);
        if self.clock.is_empty() {
            self.hand = 0;
            return;
        }
        if self.hand > index {
            self.hand -= 1;
        } else if self.hand == self.clock.len() {
            self.hand = 0;
        }
    }

    fn is_dirty(&self, id: u32) -> bool {
        self.txn_undo.contains_key(&id) || self.stmt_undo.contains_key(&id)
    }

    fn pins_of(&self, id: u32) -> u32 {
        self.pool.get(&id).map(|slot| slot.pins).unwrap_or(0)
    }

    fn resident_bytes(&self) -> usize {
        self.pool.len().saturating_mul(self.page_size as usize)
    }

    fn dirty_resident(&self) -> usize {
        self.pool
            .keys()
            .filter(|id| self.is_dirty(**id))
            .count()
            .saturating_mul(self.page_size as usize)
    }

    fn freelist_members(&mut self) -> Result<Vec<u32>> {
        let count = self.header()?.page_count;
        let mut head = self.header()?.freelist_head;
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        while head != 0 {
            if head >= count || !seen.insert(head) {
                return Err(corrupt(Some(head), "freelist trunk is not in the file"));
            }
            out.push(head);
            let image = self.fetch(head)?;
            let trunk = decode_trunk(head, &image.bytes)?;
            for id in trunk.ids {
                if id == 0 || id >= count || !seen.insert(id) {
                    return Err(corrupt(Some(id), "freelist lists a page twice"));
                }
                out.push(id);
            }
            head = trunk.next;
        }
        Ok(out)
    }

    fn assert_partition(&mut self) -> Result<()> {
        #[cfg(debug_assertions)]
        {
            let count = self.header()?.page_count;
            let members = self.freelist_members()?;
            if members.into_iter().any(|id| id == 0 || id >= count) {
                return Err(corrupt(None, "freelist is not a partition"));
            }
        }
        Ok(())
    }

    fn empty(storage: S, options: &PagerOptions, committed: u32) -> Self {
        Self {
            storage,
            page_size: options.page_size,
            committed_page_count: committed,
            pool: HashMap::new(),
            clock: Vec::new(),
            hand: 0,
            spill_index: HashMap::new(),
            spill: Vec::new(),
            next_generation: 1,
            txn_undo: HashMap::new(),
            stmt_undo: HashMap::new(),
            pool_budget: options.pool_budget,
            overlay_spill: options.overlay_spill,
            spill_entries: options.spill_entries,
            sync: options.sync,
            checkpoint_frames: options.checkpoint_frames,
            halt: options.halt,
            read_only: false,
            poisoned: false,
            wal_index: HashMap::new(),
            wal_end: 0,
            chain_crc: 0,
            incarnation_salt: None,
            frames_since_checkpoint: 0,
            unsynced_commits: 0,
            unsynced_since: None,
            handshake_restore: None,
            recovery: OpenRecovery::default(),
            commit_report: None,
            checkpoint_report: None,
        }
    }

    fn note_recovery(&mut self, redone: usize, dropped: usize) {
        self.recovery = OpenRecovery {
            happened: true,
            frames_redone: u64::try_from(redone).unwrap_or(u64::MAX),
            frames_dropped: u64::try_from(dropped).unwrap_or(u64::MAX),
        };
    }

    fn note_checkpoint(&mut self, frames: u64, bytes: u64, started: Instant) {
        self.checkpoint_report = Some(CheckpointReport {
            frames,
            bytes,
            micros: elapsed_micros(started),
        });
    }

    /// Treat the visible header as the baseline. This is not a durable commit.
    #[cfg(test)]
    fn baseline(&mut self) -> Result<()> {
        if !self.spill_index.is_empty() {
            return Err(internal("baseline with spill"));
        }
        self.committed_page_count = self.header()?.page_count;
        self.txn_undo.clear();
        self.stmt_undo.clear();
        self.spill.clear();
        self.next_generation = 1;
        Ok(())
    }

    /// Copy one pool image onto the file so a later eviction can load it.
    #[cfg(test)]
    fn publish(&mut self, id: u32) -> Result<()> {
        let bytes = self.load(id)?.bytes.clone();
        let offset = u64::from(id) * u64::from(self.page_size);
        self.storage.write_at(db_path(), &bytes, offset)?;
        self.storage.sync(db_path())
    }
}

fn db_path() -> &'static Path {
    Path::new(DB_NAME)
}

fn wal_path() -> &'static Path {
    Path::new(WAL_NAME)
}

fn next_salt(current: u64) -> u64 {
    match current.wrapping_add(1) {
        0 => 1,
        salt => salt,
    }
}

fn repair_source(scan: &Scan) -> Result<Vec<u8>> {
    let end = scan
        .frames
        .iter()
        .rposition(|frame| frame.flags & wal::FLAG_COMMIT != 0);
    let considered = match end {
        Some(index) => &scan.frames[..=index],
        None => scan.frames.as_slice(),
    };
    let mut found = None;
    for frame in considered {
        if frame.flags & wal::FLAG_PAGE == 0 || frame.page_id != 0 {
            continue;
        }
        let Ok(header) = Page0::decode(&frame.image) else {
            continue;
        };
        if header.wal_salt == scan.header.salt {
            found = Some(frame.image.clone());
        }
    }
    found.ok_or_else(|| corrupt(Some(0), "WAL has no page 0 frame for this salt"))
}

fn elapsed_micros(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn is_aborted(err: &Error) -> bool {
    matches!(err.kind, ErrorKind::Aborted)
}

fn is_not_found(err: &Error) -> bool {
    matches!(
        err.kind,
        ErrorKind::Io {
            kind: std::io::ErrorKind::NotFound
        }
    )
}

fn checked(options: PagerOptions) -> Result<PagerOptions> {
    if !ALLOWED_PAGE_SIZES.contains(&options.page_size) {
        return Err(Error::new(
            ErrorKind::Type,
            "page size must be 4096, 8192, 16384, or 32768",
        ));
    }
    let page = options.page_size as usize;
    if options.pool_budget < page {
        return Err(memory("buffer pool is smaller than a page"));
    }
    if options.pool_budget > MAX_MEMORY_CAP || options.overlay_spill > MAX_MEMORY_CAP {
        return Err(memory("memory cap is above 1 GiB"));
    }
    if options.spill_entries == 0 {
        return Err(memory("spill index is empty"));
    }
    if options.checkpoint_frames == 0 || options.checkpoint_frames > 1_000_000 {
        return Err(memory("checkpoint frame cap is out of range"));
    }
    Ok(options)
}

fn corrupt(page_id: Option<u32>, message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Corruption { page_id }, message)
}

fn memory(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Limits(LimitKind::Memory), message)
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::page::seal;
    use crate::storage::vfs::SimDisk;

    fn sized(pool_pages: usize, overlay_pages: usize) -> Pager<SimDisk> {
        let page = DEFAULT_PAGE_SIZE as usize;
        Pager::create(
            SimDisk::new(),
            PagerOptions {
                pool_budget: page * pool_pages,
                overlay_spill: page * overlay_pages,
                ..PagerOptions::default()
            },
        )
        .expect("create")
    }

    fn fresh() -> Pager<SimDisk> {
        sized(64, 64)
    }

    fn marker(id: u32, byte: u8) -> Vec<u8> {
        let mut page = vec![0u8; DEFAULT_PAGE_SIZE as usize];
        page[40] = byte;
        seal(id, &mut page).expect("seal");
        page
    }

    fn file_page(pager: &mut Pager<SimDisk>, id: u32) -> Vec<u8> {
        let mut buf = vec![0u8; DEFAULT_PAGE_SIZE as usize];
        let offset = u64::from(id) * u64::from(DEFAULT_PAGE_SIZE);
        pager
            .storage
            .read_at(db_path(), &mut buf, offset)
            .expect("read");
        buf
    }

    #[test]
    fn update_after_read_keeps_the_new_image_in_the_pool() {
        let mut pager = fresh();
        let id = pager.alloc().expect("alloc");
        let image = marker(id, 1);
        pager.write_page(id, image.clone()).expect("write");
        let first = pager.get(id).expect("read");
        assert_eq!(first.bytes, image);
        let mut next = image.clone();
        next[40] = 2;
        seal(id, &mut next).expect("seal");
        pager.write_page(id, next.clone()).expect("rewrite");
        assert_eq!(pager.get(id).expect("reread").bytes, next);
        assert_ne!(
            pager.get(id).expect("pool").bytes,
            file_page(&mut pager, id)
        );
    }

    #[test]
    fn free_then_realloc_abort_restores_the_undo_image() {
        let mut pager = fresh();
        let id = pager.alloc().expect("alloc");
        let image = marker(id, 5);
        pager.write_page(id, image.clone()).expect("write");
        pager.baseline().expect("baseline");
        pager.free(id).expect("free");
        let again = pager.alloc().expect("realloc");
        assert_eq!(again, id);
        assert!(
            pager
                .get(id)
                .expect("zero")
                .bytes
                .iter()
                .all(|byte| *byte == 0)
        );
        assert!(file_page(&mut pager, id).iter().all(|byte| *byte == 0));
        pager.txn_abort().expect("abort");
        assert_eq!(pager.get(id).expect("restored").bytes, image);
        assert!(file_page(&mut pager, id).iter().all(|byte| *byte == 0));
    }

    #[test]
    fn abort_of_a_clean_reuse_reloads_the_file_image() {
        let mut pager = fresh();
        let trunk = pager.alloc().expect("trunk");
        let id = pager.alloc().expect("page");
        let image = marker(id, 4);
        pager.write_page(id, image.clone()).expect("write");
        pager.baseline().expect("baseline");
        pager.publish(id).expect("publish");
        pager.free(trunk).expect("free trunk");
        pager.free(id).expect("free page");
        let reused = pager.alloc().expect("reuse");
        assert_eq!(reused, id);
        assert!(
            pager
                .get(id)
                .expect("zero")
                .bytes
                .iter()
                .all(|byte| *byte == 0)
        );
        assert_eq!(file_page(&mut pager, id), image);
        pager.txn_abort().expect("abort");
        assert_eq!(pager.get(id).expect("file").bytes, image);
    }

    #[test]
    fn cow_of_a_spilled_page_keeps_the_old_spill_location() {
        let mut pager = fresh();
        let id = pager.alloc().expect("alloc");
        let first = marker(id, 1);
        pager.write_page(id, first.clone()).expect("v1");
        pager.baseline().expect("baseline");
        let second = marker(id, 2);
        pager.write_page(id, second).expect("v2");
        pager.spill(id).expect("spill");
        let loc = pager.spill_index[&id];
        pager.stmt_success();
        let third = marker(id, 3);
        pager.write_page(id, third.clone()).expect("v3");
        assert!(!pager.spill_index.contains_key(&id));
        assert!(matches!(pager.stmt_undo[&id], Undo::Spilled(got) if got == loc));
        match &pager.txn_undo[&id] {
            Undo::Image(image) => assert_eq!(image.bytes, first),
            other => panic!("transaction undo lost the pre-image: {other:?}"),
        }
        assert_eq!(pager.get(id).expect("pool").bytes, third);
    }

    #[test]
    fn clock_evicts_a_clean_unpinned_page_and_reloads_it() {
        let mut pager = sized(2, 64);
        let id = pager.alloc().expect("alloc");
        let image = marker(id, 9);
        pager.write_page(id, image.clone()).expect("write");
        pager.baseline().expect("baseline");
        pager.publish(id).expect("publish");
        pager.pin(0).expect("pin");
        let grown = pager.alloc().expect("grow");
        assert_ne!(grown, id);
        assert!(!pager.pool.contains_key(&id));
        assert!(pager.pool.contains_key(&0));
        pager.spill(grown).expect("free a slot");
        assert_eq!(pager.get(id).expect("reload").bytes, image);
        pager.unpin(0).expect("unpin");
    }

    #[test]
    fn a_pool_full_of_dirty_pages_does_not_grow() {
        let mut pager = sized(2, 64);
        pager.alloc().expect("first");
        let err = pager.alloc().expect_err("full");
        assert!(matches!(err.kind, ErrorKind::Limits(LimitKind::Memory)));
        assert_eq!(pager.header().expect("header").page_count, 2);
    }

    #[test]
    fn freelist_pops_the_last_id_and_growth_is_whole_pages() {
        let mut pager = fresh();
        let first = pager.alloc().expect("a");
        let second = pager.alloc().expect("b");
        let third = pager.alloc().expect("c");
        assert_eq!(
            pager.storage.len(db_path()).expect("len"),
            u64::from(DEFAULT_PAGE_SIZE) * 4
        );
        pager.baseline().expect("baseline");
        pager.free(first).expect("free a");
        pager.free(second).expect("free b");
        pager.free(third).expect("free c");
        assert_eq!(pager.alloc().expect("pop"), third);
        assert_eq!(pager.alloc().expect("pop"), second);
        assert_eq!(pager.alloc().expect("pop"), first);
        assert_eq!(pager.header().expect("header").page_count, 4);
    }

    #[test]
    fn abort_truncates_growth_and_a_statement_abort_keeps_the_earlier_write() {
        let mut pager = fresh();
        pager.alloc().expect("grow");
        assert_eq!(pager.storage.len(db_path()).expect("len"), 8192);
        pager.txn_abort().expect("abort");
        assert_eq!(pager.storage.len(db_path()).expect("len"), 4096);
        assert!(pager.get(1).is_err());

        let mut pager = fresh();
        let id = pager.alloc().expect("alloc");
        let image = marker(id, 6);
        pager.write_page(id, image.clone()).expect("write");
        pager.baseline().expect("baseline");
        pager.write_page(id, marker(id, 7)).expect("rewrite");
        pager.stmt_abort().expect("stmt");
        assert_eq!(pager.get(id).expect("kept").bytes, image);
    }

    #[test]
    fn open_reads_the_header_back() {
        let pager = fresh();
        let storage = pager.into_storage();
        let mut pager = Pager::open(storage, PagerOptions::default()).expect("open");
        assert_eq!(pager.header().expect("header").page_count, 1);
        assert_eq!(pager.header().expect("header").next_txn_id, 1);
    }

    fn make(options: PagerOptions) -> Pager<SimDisk> {
        Pager::create(SimDisk::new(), options).expect("create")
    }

    fn options_of(pager: &Pager<SimDisk>) -> PagerOptions {
        PagerOptions {
            page_size: pager.page_size,
            pool_budget: pager.pool_budget,
            overlay_spill: pager.overlay_spill,
            spill_entries: pager.spill_entries,
            sync: pager.sync,
            checkpoint_frames: pager.checkpoint_frames,
            halt: None,
        }
    }

    fn plant(pager: &mut Pager<SimDisk>, byte: u8) -> (u32, Vec<u8>) {
        let id = pager.alloc().expect("alloc");
        let image = marker(id, byte);
        pager.write_page(id, image.clone()).expect("write");
        (id, image)
    }

    fn wal_len_of(pager: &Pager<SimDisk>) -> u64 {
        match pager.storage.len(wal_path()) {
            Ok(len) => len,
            Err(err) if is_not_found(&err) => 0,
            Err(err) => panic!("wal length: {err}"),
        }
    }

    fn file_header(pager: &mut Pager<SimDisk>) -> Page0 {
        Page0::decode(&file_page(pager, 0)).expect("file header")
    }

    fn reopen(pager: Pager<SimDisk>) -> Pager<SimDisk> {
        let options = options_of(&pager);
        Pager::open(pager.into_storage(), options).expect("open")
    }

    fn crash_open(pager: Pager<SimDisk>) -> Pager<SimDisk> {
        let options = options_of(&pager);
        let mut disk = pager.into_storage();
        disk.crash();
        Pager::open(disk, options).expect("recover")
    }

    fn open_halted(disk: SimDisk, halt: Halt, base: PagerOptions) -> (Pager<SimDisk>, Error) {
        let options = checked(PagerOptions {
            halt: Some(halt),
            ..base
        })
        .expect("options");
        let mut pager = Pager::boot(disk, &options, false);
        match pager.recover() {
            Ok(()) => panic!("halt did not fire"),
            Err(err) => (pager, err),
        }
    }

    fn assert_abort(err: &Error) {
        assert!(matches!(err.kind, ErrorKind::Aborted), "{err:?}");
    }

    fn assert_corrupt(err: &Error) {
        assert!(matches!(err.kind, ErrorKind::Corruption { .. }), "{err:?}");
    }

    fn assert_io(err: &Error) {
        assert!(matches!(err.kind, ErrorKind::Io { .. }), "{err:?}");
    }

    #[test]
    fn commit_keeps_the_pool_image_and_leaves_the_file_page_alone() {
        let mut pager = fresh();
        let (id, image) = plant(&mut pager, 4);
        pager.commit_frames().expect("commit");
        assert_eq!(pager.get(id).expect("pool").bytes, image);
        assert_ne!(file_page(&mut pager, id), image);
        assert_eq!(pager.header().expect("header").wal_salt, 1);
        assert_eq!(pager.header().expect("header").next_txn_id, 2);
        assert!(wal_len_of(&pager) > wal::HEADER_LEN);
        let mut magic = [0u8; 8];
        pager
            .storage
            .read_at(wal_path(), &mut magic, 0)
            .expect("magic");
        assert_eq!(&magic, b"RELSWAL\x01");
    }

    #[test]
    fn an_evicted_page_reloads_from_the_wal() {
        let mut pager = sized(2, 64);
        let (id, image) = plant(&mut pager, 4);
        pager.commit_frames().expect("commit");
        pager.pin(0).expect("pin");
        let grown = pager.alloc().expect("grow");
        pager.spill(grown).expect("spill");
        assert!(!pager.pool.contains_key(&id));
        assert_eq!(pager.get(id).expect("wal").bytes, image);
        pager.unpin(0).expect("unpin");
    }

    #[test]
    fn a_crash_between_statements_loses_both() {
        let mut pager = fresh();
        let (first, _) = plant(&mut pager, 1);
        pager.stmt_success();
        let (second, _) = plant(&mut pager, 2);
        assert_ne!(first, second);
        let mut pager = crash_open(pager);
        assert!(pager.get(first).is_err());
        assert!(pager.get(second).is_err());
        assert_eq!(pager.header().expect("header").page_count, 1);
    }

    #[test]
    fn delete_reuse_crash_before_commit_keeps_the_old_image() {
        let mut pager = fresh();
        let (id, image) = plant(&mut pager, 1);
        pager.commit_frames().expect("commit");
        pager.free(id).expect("free");
        assert_eq!(pager.alloc().expect("reuse"), id);
        pager.write_page(id, marker(id, 2)).expect("rewrite");
        let mut pager = crash_open(pager);
        assert_eq!(pager.get(id).expect("old").bytes, image);
    }

    #[test]
    fn recovery_is_idempotent() {
        let mut pager = fresh();
        let (id, image) = plant(&mut pager, 8);
        pager.commit_frames().expect("commit");
        let mut pager = crash_open(pager);
        assert_eq!(pager.get(id).expect("once").bytes, image);
        assert_eq!(wal_len_of(&pager), 0);
        let mut pager = reopen(pager);
        assert_eq!(pager.get(id).expect("twice").bytes, image);
        assert_ne!(pager.header().expect("header").wal_salt, 0);
    }

    #[test]
    fn commit_past_the_checkpoint_threshold_starts_a_new_log() {
        let mut pager = make(PagerOptions {
            checkpoint_frames: 4,
            ..PagerOptions::default()
        });
        let (id, _) = plant(&mut pager, 1);
        pager.commit_frames().expect("first");
        assert!(wal_len_of(&pager) > wal::HEADER_LEN);
        pager.write_page(id, marker(id, 2)).expect("rewrite");
        pager.commit_frames().expect("checkpoint");
        assert_eq!(wal_len_of(&pager), 0);
        assert!(pager.header().expect("header").checkpoint_covers_wal);
        let second = marker(id, 3);
        pager.write_page(id, second.clone()).expect("rewrite");
        pager.commit_frames().expect("after");
        assert!(wal_len_of(&pager) > wal::HEADER_LEN);
        let mut magic = [0u8; 8];
        pager
            .storage
            .read_at(wal_path(), &mut magic, 0)
            .expect("magic");
        assert_eq!(&magic, b"RELSWAL\x01");
        let mut pager = crash_open(pager);
        assert_eq!(pager.get(id).expect("post").bytes, second);
    }

    #[test]
    fn a_later_commit_in_the_incarnation_keeps_the_salt() {
        let mut pager = fresh();
        let (id, _) = plant(&mut pager, 1);
        pager.commit_frames().expect("first");
        let salt = pager.header().expect("header").wal_salt;
        pager.write_page(id, marker(id, 2)).expect("rewrite");
        pager.commit_frames().expect("second");
        assert_eq!(pager.header().expect("header").wal_salt, salt);
        let mut stored = [0u8; 8];
        pager
            .storage
            .read_at(wal_path(), &mut stored, 16)
            .expect("salt");
        assert_eq!(u64::from_le_bytes(stored), salt);
    }

    #[test]
    fn handshake_crash_before_the_main_pwrite_trusts_the_main_file() {
        let mut pager = make(PagerOptions {
            checkpoint_frames: 1,
            ..PagerOptions::default()
        });
        let (id, image) = plant(&mut pager, 5);
        pager.commit_frames().expect("checkpoint");
        let salt = pager.header().expect("header").wal_salt;
        pager.halt = Some(Halt::HandshakeWalSync);
        pager.write_page(id, marker(id, 6)).expect("dirty");
        assert_abort(&pager.commit_frames().expect_err("halt"));
        let mut pager = crash_open(pager);
        assert_eq!(pager.get(id).expect("old").bytes, image);
        assert_eq!(pager.header().expect("header").wal_salt, salt);
        assert_eq!(wal_len_of(&pager), 0);
    }

    #[test]
    fn a_second_recovery_after_a_replayed_page_zero_reads_the_commit() {
        let mut pager = fresh();
        let (id, image) = plant(&mut pager, 7);
        pager.commit_frames().expect("commit");
        let options = options_of(&pager);
        let mut disk = pager.into_storage();
        disk.crash();
        let (pager, err) = open_halted(disk, Halt::ReplayMainSync, options.clone());
        assert_abort(&err);
        let mut disk = pager.into_storage();
        disk.crash();
        let mut pager = Pager::open(disk, options).expect("again");
        assert_eq!(pager.get(id).expect("row").bytes, image);
        assert_ne!(pager.header().expect("header").wal_salt, 0);
    }

    #[test]
    fn checkpoint_crash_after_the_main_sync_keeps_the_pages() {
        let mut pager = fresh();
        let (id, image) = plant(&mut pager, 3);
        pager.commit_frames().expect("commit");
        pager.halt = Some(Halt::CheckpointMainSync);
        assert_abort(&pager.checkpoint().expect_err("halt"));
        let mut pager = crash_open(pager);
        assert!(pager.header().is_ok());
        assert_eq!(pager.get(id).expect("row").bytes, image);
    }

    #[test]
    fn a_spilled_commit_survives_a_crash_during_recovery() {
        let page = DEFAULT_PAGE_SIZE as usize;
        let mut pager = make(PagerOptions {
            pool_budget: page * 16,
            overlay_spill: page,
            ..PagerOptions::default()
        });
        let planted: Vec<_> = (1..=3).map(|byte| plant(&mut pager, byte)).collect();
        pager.commit_frames().expect("commit");
        let options = options_of(&pager);
        let mut disk = pager.into_storage();
        disk.crash();
        let (pager, err) = open_halted(disk, Halt::ReplayMainSync, options.clone());
        assert_abort(&err);
        let mut disk = pager.into_storage();
        disk.crash();
        let mut pager = Pager::open(disk, options).expect("again");
        for (id, image) in planted {
            assert_eq!(pager.get(id).expect("row").bytes, image);
        }
    }

    #[test]
    fn a_torn_checkpoint_page_zero_is_repaired_from_the_frame() {
        let mut pager = fresh();
        let (id, image) = plant(&mut pager, 9);
        pager.commit_frames().expect("commit");
        pager.storage.set_tear_only(db_path()).expect("tear");
        pager.halt = Some(Halt::CheckpointMainSync);
        assert_abort(&pager.checkpoint().expect_err("halt"));
        let options = options_of(&pager);
        let mut disk = pager.into_storage();
        disk.set_tear_writes(false);
        disk.crash();
        let mut pager = Pager::open(disk, options).expect("repair");
        assert_eq!(pager.get(id).expect("row").bytes, image);
    }

    #[test]
    fn a_torn_recovery_page_zero_is_repaired_from_the_frame() {
        let mut pager = fresh();
        let (id, image) = plant(&mut pager, 9);
        pager.commit_frames().expect("commit");
        let options = options_of(&pager);
        let mut disk = pager.into_storage();
        disk.crash();
        disk.set_tear_only(db_path()).expect("tear");
        let (pager, err) = open_halted(disk, Halt::ReplayMainSync, options.clone());
        assert_abort(&err);
        let mut disk = pager.into_storage();
        disk.set_tear_writes(false);
        disk.crash();
        let mut pager = Pager::open(disk, options).expect("repair");
        assert_eq!(pager.get(id).expect("row").bytes, image);
    }

    #[test]
    fn crash_after_the_no_commit_truncate_leaves_page_zero_unpatched() {
        let mut pager = make(PagerOptions {
            checkpoint_frames: 1,
            ..PagerOptions::default()
        });
        let (id, image) = plant(&mut pager, 5);
        pager.commit_frames().expect("checkpoint");
        pager.halt = Some(Halt::HandshakeMainSync);
        pager.write_page(id, marker(id, 6)).expect("dirty");
        assert_abort(&pager.commit_frames().expect_err("halt"));
        let options = options_of(&pager);
        let mut disk = pager.into_storage();
        disk.crash();
        let mut before = vec![0; DEFAULT_PAGE_SIZE as usize];
        disk.read_at(db_path(), &mut before, 0).expect("before");
        let (pager, err) = open_halted(disk, Halt::NoCommitTruncate, options.clone());
        assert_abort(&err);
        let mut disk = pager.into_storage();
        disk.crash();
        let mut after = vec![0; DEFAULT_PAGE_SIZE as usize];
        disk.read_at(db_path(), &mut after, 0).expect("after");
        assert_eq!(before, after);
        let mut pager = Pager::open(disk, options).expect("open");
        assert_eq!(pager.get(id).expect("row").bytes, image);
    }

    #[test]
    fn close_under_a_torn_prefix_does_not_write_page_zero() {
        let mut pager = make(PagerOptions {
            checkpoint_frames: 1,
            ..PagerOptions::default()
        });
        let (id, image) = plant(&mut pager, 4);
        pager.commit_frames().expect("checkpoint");
        let salt = file_header(&mut pager).wal_salt;
        let before = file_page(&mut pager, 0);
        pager.storage.set_tear_only(db_path()).expect("tear");
        pager.close().expect("close");
        assert_eq!(file_page(&mut pager, 0), before);
        assert_eq!(file_header(&mut pager).wal_salt, salt);
        assert_eq!(pager.get(id).expect("row").bytes, image);
        assert_eq!(wal_len_of(&pager), 0);
    }

    #[test]
    fn opening_a_zero_length_wal_does_not_pwrite_page_zero() {
        let mut pager = make(PagerOptions {
            checkpoint_frames: 1,
            ..PagerOptions::default()
        });
        let (id, image) = plant(&mut pager, 4);
        pager.commit_frames().expect("checkpoint");
        assert_eq!(wal_len_of(&pager), 0);
        let salt = file_header(&mut pager).wal_salt;
        assert_ne!(salt, 0);
        let before = file_page(&mut pager, 0);
        let options = options_of(&pager);
        let mut disk = pager.into_storage();
        disk.set_tear_only(db_path()).expect("tear");
        let mut pager = Pager::open(disk, options).expect("open");
        assert_eq!(file_page(&mut pager, 0), before);
        assert_eq!(pager.header().expect("header").wal_salt, salt);
        assert_eq!(pager.get(id).expect("row").bytes, image);
    }

    #[test]
    fn a_torn_handshake_pwrite_replays_nothing() {
        let mut pager = make(PagerOptions {
            checkpoint_frames: 1,
            ..PagerOptions::default()
        });
        let (id, image) = plant(&mut pager, 5);
        pager.commit_frames().expect("checkpoint");
        pager.storage.set_tear_only(db_path()).expect("tear");
        pager.halt = Some(Halt::HandshakeMainSync);
        pager.write_page(id, marker(id, 9)).expect("dirty");
        assert_abort(&pager.commit_frames().expect_err("halt"));
        let options = options_of(&pager);
        let mut disk = pager.into_storage();
        disk.set_tear_writes(false);
        disk.crash();
        let mut pager = Pager::open(disk, options).expect("repair");
        assert_eq!(pager.get(id).expect("old").bytes, image);
        assert_eq!(wal_len_of(&pager), 0);
    }

    #[test]
    fn a_salt_mismatch_with_a_commit_is_corruption() {
        let mut pager = make(PagerOptions {
            checkpoint_frames: 1,
            ..PagerOptions::default()
        });
        let (id, image) = plant(&mut pager, 3);
        pager.commit_frames().expect("checkpoint");
        let salt = pager.header().expect("header").wal_salt;
        let options = options_of(&pager);
        let mut disk = pager.into_storage();
        let header = wal::encode_header(DEFAULT_PAGE_SIZE, salt.wrapping_add(9));
        let prev = wal::stored_header_crc(&header);
        let (frame, _) = wal::encode_frame(
            prev,
            FrameSpec {
                page_id: 0,
                txn_id: 1,
                flags: wal::FLAG_COMMIT,
                page_count: 1,
            },
            &[],
        )
        .expect("frame");
        disk.write_at(wal_path(), &header, 0).expect("header");
        disk.write_at(wal_path(), &frame, wal::HEADER_LEN)
            .expect("frame");
        disk.sync(wal_path()).expect("sync");
        let options = checked(options).expect("options");
        let mut pager = Pager::boot(disk, &options, false);
        assert_corrupt(&pager.recover().expect_err("mismatch"));
        assert!(wal_len_of(&pager) > wal::HEADER_LEN);
        assert_eq!(file_header(&mut pager).wal_salt, salt);
        assert_eq!(file_page(&mut pager, id), image);
        let disk = pager.into_storage();
        match Pager::open(disk, options) {
            Err(err) => assert_corrupt(&err),
            Ok(_) => panic!("expected corruption"),
        }
    }

    #[test]
    fn a_salt_mismatch_without_a_commit_drops_the_wal() {
        let mut pager = make(PagerOptions {
            checkpoint_frames: 1,
            ..PagerOptions::default()
        });
        let (id, image) = plant(&mut pager, 3);
        pager.commit_frames().expect("checkpoint");
        let salt = pager.header().expect("header").wal_salt;
        let options = options_of(&pager);
        let mut disk = pager.into_storage();
        let header = wal::encode_header(DEFAULT_PAGE_SIZE, salt.wrapping_add(9));
        disk.write_at(wal_path(), &header, 0).expect("header");
        disk.sync(wal_path()).expect("sync");
        disk.sync_dir().expect("dir");
        let mut pager = Pager::open(disk, options).expect("drop");
        assert_eq!(wal_len_of(&pager), 0);
        assert_eq!(pager.header().expect("header").wal_salt, salt);
        assert_eq!(pager.get(id).expect("row").bytes, image);
    }

    #[test]
    fn read_only_open_of_a_non_empty_wal_does_not_pwrite() {
        let mut pager = fresh();
        let (id, image) = plant(&mut pager, 1);
        pager.commit_frames().expect("commit");
        let before = file_page(&mut pager, 0);
        let options = options_of(&pager);
        let disk = pager.into_storage();
        let checked = checked(options.clone()).expect("options");
        let mut pager = Pager::boot(disk, &checked, true);
        let err = pager.recover().expect_err("needs recovery");
        assert!(matches!(err.kind, ErrorKind::NeedsRecovery), "{err:?}");
        let mut after = vec![0; DEFAULT_PAGE_SIZE as usize];
        pager
            .storage
            .read_at(db_path(), &mut after, 0)
            .expect("read");
        assert_eq!(after, before);
        let disk = pager.into_storage();
        match Pager::open_read_only(disk, options) {
            Err(err) => assert!(matches!(err.kind, ErrorKind::NeedsRecovery), "{err:?}"),
            Ok(_) => panic!("expected NeedsRecovery"),
        }
        let _ = (id, image);
    }

    #[test]
    fn read_only_open_trusts_an_empty_wal() {
        let mut pager = make(PagerOptions {
            checkpoint_frames: 1,
            ..PagerOptions::default()
        });
        let (id, image) = plant(&mut pager, 1);
        pager.commit_frames().expect("checkpoint");
        let options = options_of(&pager);
        let disk = pager.into_storage();
        let mut pager = Pager::open_read_only(disk, options).expect("open");
        assert_eq!(pager.get(id).expect("row").bytes, image);
    }

    #[test]
    fn a_torn_page_zero_with_an_empty_wal_is_corruption() {
        let mut pager = make(PagerOptions {
            checkpoint_frames: 1,
            ..PagerOptions::default()
        });
        let (_id, _) = plant(&mut pager, 1);
        pager.commit_frames().expect("checkpoint");
        assert_eq!(wal_len_of(&pager), 0);
        let mut bytes = file_page(&mut pager, 0);
        bytes[100] ^= 0x01;
        pager.storage.write_at(db_path(), &bytes, 0).expect("tear");
        pager.storage.sync(db_path()).expect("sync");
        let options = options_of(&pager);
        match Pager::open(pager.into_storage(), options) {
            Err(err) => assert_corrupt(&err),
            Ok(_) => panic!("expected corruption"),
        }
    }

    #[test]
    fn a_short_wal_is_corruption() {
        let pager = fresh();
        let mut disk = pager.into_storage();
        disk.create(wal_path()).expect("create");
        disk.write_at(wal_path(), &[1, 2, 3, 4], 0).expect("write");
        disk.sync(wal_path()).expect("sync");
        disk.sync_dir().expect("dir");
        match Pager::open(disk, PagerOptions::default()) {
            Err(err) => assert_corrupt(&err),
            Ok(_) => panic!("expected corruption"),
        }
    }

    #[test]
    fn a_failed_handshake_sync_does_not_pwrite_or_keep_the_write() {
        let mut pager = fresh();
        let (id, _) = plant(&mut pager, 1);
        pager.storage.fail_after_syncs(0);
        assert_io(&pager.commit_frames().expect_err("sync"));
        assert_eq!(file_header(&mut pager).wal_salt, 0);
        assert_eq!(pager.header().expect("header").page_count, 1);
        assert!(pager.get(id).is_err());
        assert_eq!(wal_len_of(&pager), 0);
    }

    #[test]
    fn a_failed_frame_sync_restores_the_pre_handshake_page_while_the_frame_remains() {
        let mut pager = fresh();
        let (_id, _) = plant(&mut pager, 1);
        pager.halt = Some(Halt::RestoreMainSync);
        pager.storage.fail_after_syncs(2);
        assert_abort(&pager.commit_frames().expect_err("halt"));
        assert!(wal_len_of(&pager) > wal::HEADER_LEN);
        assert_eq!(file_header(&mut pager).wal_salt, 0);
        let options = options_of(&pager);
        let mut disk = pager.into_storage();
        disk.crash();
        let mut pager = Pager::open(disk, options).expect("trust");
        assert_eq!(pager.header().expect("header").wal_salt, 0);
        assert_eq!(pager.header().expect("header").page_count, 1);
        assert_eq!(wal_len_of(&pager), 0);
    }

    #[test]
    fn a_later_failed_sync_truncates_to_the_previous_commit() {
        let mut pager = fresh();
        let (id, image) = plant(&mut pager, 1);
        pager.storage.fail_after_syncs(3);
        pager.commit_frames().expect("first");
        let salt = file_header(&mut pager).wal_salt;
        pager.write_page(id, marker(id, 2)).expect("rewrite");
        assert_io(&pager.commit_frames().expect_err("sync"));
        assert_eq!(file_header(&mut pager).wal_salt, salt);
        assert_eq!(pager.get(id).expect("kept").bytes, image);
        assert!(wal_len_of(&pager) > wal::HEADER_LEN);
        let mut pager = crash_open(pager);
        assert_eq!(pager.get(id).expect("recovered").bytes, image);
    }

    #[test]
    fn a_failed_restore_poisons_the_pager() {
        let mut pager = fresh();
        let (_id, _) = plant(&mut pager, 1);
        pager.storage.fail_syncs_after(2, 2);
        assert_io(&pager.commit_frames().expect_err("sync"));
        let err = pager.commit_frames().expect_err("poison");
        assert!(matches!(err.kind, ErrorKind::Poisoned), "{err:?}");
    }

    #[test]
    fn normal_checkpoint_syncs_the_wal_before_truncating_it() {
        let mut pager = make(PagerOptions {
            sync: SyncMode::Normal,
            ..PagerOptions::default()
        });
        let (id, image) = plant(&mut pager, 1);
        pager.commit_frames().expect("commit");
        pager.halt = Some(Halt::CheckpointWalSync);
        assert_abort(&pager.checkpoint().expect_err("halt"));
        let mut pager = crash_open(pager);
        assert_eq!(pager.get(id).expect("row").bytes, image);
    }

    #[test]
    fn normal_mode_syncs_an_aged_commit_before_the_next_one() {
        let mut pager = make(PagerOptions {
            sync: SyncMode::Normal,
            ..PagerOptions::default()
        });
        let (id, first) = plant(&mut pager, 1);
        pager.commit_frames().expect("first");
        std::thread::sleep(std::time::Duration::from_millis(50));
        pager.write_page(id, marker(id, 2)).expect("rewrite");
        pager.commit_frames().expect("second");
        let mut pager = crash_open(pager);
        assert_eq!(pager.get(id).expect("first").bytes, first);
    }

    #[test]
    fn sync_log_makes_a_normal_commit_durable() {
        let mut pager = make(PagerOptions {
            sync: SyncMode::Normal,
            ..PagerOptions::default()
        });
        let (id, image) = plant(&mut pager, 1);
        pager.commit_frames().expect("commit");
        pager.sync_log().expect("sync");
        let mut pager = crash_open(pager);
        assert_eq!(pager.get(id).expect("row").bytes, image);
    }

    #[test]
    fn off_mode_loses_an_unsynced_commit_and_close_keeps_it() {
        let mut pager = make(PagerOptions {
            sync: SyncMode::Off,
            ..PagerOptions::default()
        });
        let (id, _) = plant(&mut pager, 1);
        pager.commit_frames().expect("commit");
        let mut pager = crash_open(pager);
        assert!(pager.get(id).is_err());

        let mut pager = make(PagerOptions {
            sync: SyncMode::Off,
            ..PagerOptions::default()
        });
        let (id, image) = plant(&mut pager, 1);
        pager.commit_frames().expect("commit");
        pager.close().expect("close");
        let mut pager = crash_open(pager);
        assert_eq!(pager.get(id).expect("row").bytes, image);
    }

    #[test]
    fn an_empty_commit_does_not_start_an_incarnation() {
        let mut pager = fresh();
        pager.commit_frames().expect("empty");
        assert_eq!(wal_len_of(&pager), 0);
        assert_eq!(pager.header().expect("header").wal_salt, 0);
    }
}
