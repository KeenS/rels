//! The only page map. A write replaces the resident image. Abort puts the old one back.
//!
//! Clock drops a clean unpinned page. A dirty page spills instead of being written to the
//! database file. `write_page` is how tests and the freelist change an image; commit logs
//! the images that are already dirty and does not build them here.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::limits::{
    ALLOWED_PAGE_SIZES, DEFAULT_BUFFER_POOL, DEFAULT_OVERLAY_SPILL, DEFAULT_PAGE_SIZE,
    MAX_MEMORY_CAP,
};
use crate::storage::freelist::{Trunk, decode_trunk, encode_trunk, trunk_capacity};
use crate::storage::page::{Page0, verify};
use crate::storage::vfs::Storage;

const DB_NAME: &str = "db";
/// Bytes charged to one spill-index entry. Eight mebibytes of entries is the cap.
const SPILL_ENTRY_BYTES: usize = 32;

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
}

impl Default for PagerOptions {
    fn default() -> Self {
        Self {
            page_size: DEFAULT_PAGE_SIZE,
            pool_budget: DEFAULT_BUFFER_POOL,
            overlay_spill: DEFAULT_OVERLAY_SPILL,
            spill_entries: (8 * 1024 * 1024) / SPILL_ENTRY_BYTES,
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

    /// Read page 0. The file length must be `page_count * page_size`.
    pub(crate) fn open(mut storage: S, options: PagerOptions) -> Result<Self> {
        let path = db_path();
        let mut size_buf = [0u8; 4];
        storage.read_at(path, &mut size_buf, 12)?;
        let page_size = u32::from_le_bytes(size_buf);
        if page_size != options.page_size {
            return Err(corrupt(Some(0), "page size does not match the image"));
        }
        let options = checked(options)?;
        let mut bytes = vec![0u8; page_size as usize];
        storage.read_at(path, &mut bytes, 0)?;
        let header = Page0::decode(&bytes)?;
        let expect = u64::from(header.page_count) * u64::from(page_size);
        if storage.len(path)? != expect {
            return Err(corrupt(Some(0), "file length does not match page_count"));
        }
        let committed = header.page_count;
        let mut pager = Self::empty(storage, &options, committed);
        pager.insert_new(0, Arc::new(PageImage { bytes }))?;
        Ok(pager)
    }

    /// Give the directory back. The pool is dropped.
    pub(crate) fn into_storage(self) -> S {
        self.storage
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
        let undo = std::mem::take(&mut self.txn_undo);
        self.stmt_undo.clear();
        self.restore(undo)?;
        self.spill_index.clear();
        self.spill.clear();
        self.next_generation = 1;
        let len = u64::from(self.committed_page_count) * u64::from(self.page_size);
        self.storage.truncate(db_path(), len)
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
        }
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
}
