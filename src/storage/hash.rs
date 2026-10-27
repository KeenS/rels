//! Distinct index. One cell per key, with a fixed-width count.
//!
//! Kind 4 is a freelist trunk, so the directory is kind 5 and a bucket is kind 6.
//! The directory root's `tuple_count` slot holds the number of distinct keys.
//! A bucket cell is `key_len:u16`, the memcomparable key, and `count:u64`.
//! The bucket is the low `global_depth` bits of CRC32C. Equality is the key bytes.
//! Global depth stops at 16. Past that a full bucket chains kind 6 pages.

use std::collections::{BTreeSet, HashSet};

use crate::error::{Error, ErrorKind, LimitKind, Result};
use crate::limits::MAX_ENCODED_KEY;
use crate::storage::checksum::crc32c;
use crate::storage::freelist::decode_trunk;
use crate::storage::page::{seal, verify};
use crate::storage::pager::Pager;
use crate::storage::vfs::Storage;

/// Directory root of a distinct index.
pub(crate) const KIND_DIRECTORY: u8 = 5;
/// One bucket, or a chained overflow page of a bucket at global depth 16.
pub(crate) const KIND_BUCKET: u8 = 6;

const FLAG_ROOT: u8 = 1;
const HEADER: usize = 32;
const TRAILER: usize = 8;
const MAX_GLOBAL_DEPTH: u8 = 16;
const COUNT_LEN: usize = 8;

struct Cell {
    key: Vec<u8>,
    count: u64,
}

struct Directory {
    global_depth: u8,
    slots: Vec<u32>,
    groups: u64,
    pages: Vec<u32>,
}

struct Bucket {
    local_depth: u8,
    cells: Vec<Cell>,
    chain: Vec<u32>,
}

/// An empty directory at depth 0 and one empty bucket.
pub(crate) fn create<S: Storage>(pager: &mut Pager<S>) -> Result<u32> {
    let bucket = pager.alloc()?;
    write_bucket(pager, bucket, 0, &[], &[], usize::MAX)?;
    let root = pager.alloc()?;
    let dir = Directory {
        global_depth: 0,
        slots: vec![bucket],
        groups: 0,
        pages: vec![root],
    };
    write_directory(pager, root, &dir)?;
    Ok(root)
}

/// Free the directory and every bucket. The root page is freed too.
pub(crate) fn destroy<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<()> {
    let dir = load_directory(pager, root)?;
    let mut seen = HashSet::new();
    for id in &dir.slots {
        if seen.insert(*id) {
            let bucket = load_bucket(pager, *id)?;
            for page in bucket.chain {
                pager.free(page)?;
            }
            pager.free(*id)?;
        }
    }
    for page in dir.pages {
        pager.free(page)?;
    }
    Ok(())
}

/// Insert `key` or add one to its count. A `u64` overflow is [`ErrorKind::Arithmetic`].
pub(crate) fn insert<S: Storage>(pager: &mut Pager<S>, root: u32, key: &[u8]) -> Result<()> {
    insert_limited(pager, root, key, usize::MAX)
}

/// Delete one occurrence. A missing key is [`ErrorKind::Internal`]. Count 0 drops the cell.
pub(crate) fn remove<S: Storage>(pager: &mut Pager<S>, root: u32, key: &[u8]) -> Result<()> {
    check_key(key)?;
    let mut dir = load_directory(pager, root)?;
    let id = *slot(&dir, crc32c(key))?;
    let mut bucket = load_bucket(pager, id)?;
    let Some(index) = bucket.cells.iter().position(|cell| cell.key == key) else {
        return Err(internal("distinct group is missing"));
    };
    if bucket.cells[index].count == 0 {
        return Err(internal("distinct group is missing"));
    }
    if bucket.cells[index].count == 1 {
        bucket.cells.remove(index);
        dir.groups = dir
            .groups
            .checked_sub(1)
            .ok_or_else(|| internal("distinct group is missing"))?;
        write_bucket(
            pager,
            id,
            bucket.local_depth,
            &bucket.cells,
            &bucket.chain,
            usize::MAX,
        )?;
        write_directory(pager, root, &dir)?;
    } else {
        bucket.cells[index].count -= 1;
        write_bucket(
            pager,
            id,
            bucket.local_depth,
            &bucket.cells,
            &bucket.chain,
            usize::MAX,
        )?;
    }
    Ok(())
}

/// Whether `key` is present with a count above zero.
pub(crate) fn contains<S: Storage>(pager: &mut Pager<S>, root: u32, key: &[u8]) -> Result<bool> {
    check_key(key)?;
    let dir = load_directory(pager, root)?;
    let id = *slot(&dir, crc32c(key))?;
    let bucket = load_bucket(pager, id)?;
    Ok(bucket
        .cells
        .iter()
        .any(|cell| cell.key == key && cell.count > 0))
}

/// Every cell, in directory order. Chained pages follow their head.
pub(crate) fn groups<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<Vec<(Vec<u8>, u64)>> {
    let dir = load_directory(pager, root)?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in &dir.slots {
        if !seen.insert(*id) {
            continue;
        }
        let bucket = load_bucket(pager, *id)?;
        for cell in bucket.cells {
            out.push((cell.key, cell.count));
        }
    }
    Ok(out)
}

/// Distinct keys stored on the directory root.
pub(crate) fn group_count<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<u64> {
    let page = page_bytes(pager, root)?;
    if page.first().copied() != Some(KIND_DIRECTORY) || page.get(1).copied() != Some(FLAG_ROOT) {
        return Err(corrupt(root, "page is not a distinct index"));
    }
    read_u64(&page, 24)
}

/// `true` when `root` is a distinct directory. Kinds 1 and 2 are a B+tree.
pub(crate) fn is_distinct<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<bool> {
    let page = page_bytes(pager, root)?;
    match page.first().copied() {
        Some(KIND_DIRECTORY) => Ok(true),
        Some(1 | 2) => Ok(false),
        _ => Err(corrupt(root, "index root has an unknown kind")),
    }
}

/// Directory shape, bucket placement, and the stored group count.
pub(crate) fn audit<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<()> {
    let freelist = freelist_ids(pager)?;
    let dir = load_directory(pager, root)?;
    if dir.global_depth > MAX_GLOBAL_DEPTH {
        return Err(corrupt(root, "distinct directory is too deep"));
    }
    let width = directory_width(dir.global_depth)?;
    if dir.slots.len() != width {
        return Err(corrupt(root, "distinct directory has the wrong width"));
    }
    let mut seen_pages = HashSet::new();
    for id in &dir.pages {
        if freelist.contains(id) || !seen_pages.insert(*id) {
            return Err(corrupt(*id, "distinct directory page is free or repeated"));
        }
    }
    let mut seen_buckets = HashSet::new();
    let mut keys = 0u64;
    for id in &dir.slots {
        if !seen_buckets.insert(*id) {
            continue;
        }
        if freelist.contains(id) || dir.pages.contains(id) {
            return Err(corrupt(
                *id,
                "distinct bucket is free or is a directory page",
            ));
        }
        let bucket = load_bucket(pager, *id)?;
        if bucket.local_depth > dir.global_depth {
            return Err(corrupt(*id, "bucket is deeper than the directory"));
        }
        if !bucket.chain.is_empty() && dir.global_depth != MAX_GLOBAL_DEPTH {
            return Err(corrupt(*id, "bucket chain is below the depth cap"));
        }
        for page in &bucket.chain {
            if freelist.contains(page) || !seen_pages.insert(*page) || dir.pages.contains(page) {
                return Err(corrupt(
                    *page,
                    "bucket page is free, shared, or a directory page",
                ));
            }
        }
        if !seen_pages.insert(*id) {
            return Err(corrupt(*id, "bucket page is repeated"));
        }
        let mask = depth_mask(bucket.local_depth)?;
        let prefix = dir
            .slots
            .iter()
            .position(|slot| slot == id)
            .ok_or_else(|| internal("distinct directory"))? as u32
            & mask;
        for (index, slot) in dir.slots.iter().enumerate() {
            let matches = (index as u32 & mask) == prefix;
            if matches != (*slot == *id) {
                return Err(corrupt(*id, "directory does not match the bucket depth"));
            }
        }
        let mut seen_keys = BTreeSet::new();
        for cell in &bucket.cells {
            if cell.key.len() > MAX_ENCODED_KEY || cell.count == 0 {
                return Err(corrupt(*id, "bucket cell is empty or outside the key cap"));
            }
            if !seen_keys.insert(cell.key.clone()) {
                return Err(corrupt(*id, "bucket key is repeated"));
            }
            let hash = crc32c(&cell.key);
            let at = hash as usize & (width - 1);
            if dir.slots.get(at).copied() != Some(*id) {
                return Err(corrupt(*id, "key is in the wrong bucket"));
            }
            keys = keys
                .checked_add(1)
                .ok_or_else(|| internal("distinct index"))?;
        }
    }
    if keys != dir.groups || group_count(pager, root)? != dir.groups {
        return Err(corrupt(
            root,
            "distinct group count does not match the buckets",
        ));
    }
    Ok(())
}

fn insert_limited<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    key: &[u8],
    limit: usize,
) -> Result<()> {
    check_key(key)?;
    let mut dir = load_directory(pager, root)?;
    let id = *slot(&dir, crc32c(key))?;
    let mut bucket = load_bucket(pager, id)?;
    if let Some(cell) = bucket.cells.iter_mut().find(|cell| cell.key == key) {
        cell.count = cell
            .count
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorKind::Arithmetic, "distinct count overflowed"))?;
        write_bucket(
            pager,
            id,
            bucket.local_depth,
            &bucket.cells,
            &bucket.chain,
            usize::MAX,
        )?;
        return Ok(());
    }
    bucket.cells.push(Cell {
        key: key.to_vec(),
        count: 1,
    });
    dir.groups = dir
        .groups
        .checked_add(1)
        .ok_or_else(|| Error::new(ErrorKind::Arithmetic, "distinct count overflowed"))?;
    install(
        pager,
        &mut dir,
        id,
        bucket.local_depth,
        bucket.cells,
        bucket.chain,
        limit,
    )?;
    write_directory(pager, root, &dir)?;
    Ok(())
}

fn install<S: Storage>(
    pager: &mut Pager<S>,
    dir: &mut Directory,
    id: u32,
    local: u8,
    cells: Vec<Cell>,
    chain: Vec<u32>,
    limit: usize,
) -> Result<()> {
    let capped = local >= MAX_GLOBAL_DEPTH && dir.global_depth >= MAX_GLOBAL_DEPTH;
    if cells_fit(pager, &cells, limit)? || capped {
        write_bucket(pager, id, local, &cells, &chain, limit)?;
        return Ok(());
    }
    if local >= dir.global_depth {
        if dir.global_depth >= MAX_GLOBAL_DEPTH {
            write_bucket(pager, id, local, &cells, &chain, limit)?;
            return Ok(());
        }
        double(dir)?;
    }
    split(pager, dir, id, local, cells, chain, limit)
}

fn split<S: Storage>(
    pager: &mut Pager<S>,
    dir: &mut Directory,
    id: u32,
    local: u8,
    cells: Vec<Cell>,
    chain: Vec<u32>,
    limit: usize,
) -> Result<()> {
    let bit = 1u32
        .checked_shl(u32::from(local))
        .ok_or_else(|| internal("distinct directory"))?;
    let new_local = local
        .checked_add(1)
        .ok_or_else(|| internal("distinct directory"))?;
    let mut left = Vec::new();
    let mut right = Vec::new();
    for cell in cells {
        if crc32c(&cell.key) & bit == 0 {
            left.push(cell);
        } else {
            right.push(cell);
        }
    }
    let new_id = pager.alloc()?;
    for (index, slot_id) in dir.slots.iter_mut().enumerate() {
        if *slot_id == id && (index as u32 & bit) != 0 {
            *slot_id = new_id;
        }
    }
    install(pager, dir, id, new_local, left, chain, limit)?;
    install(pager, dir, new_id, new_local, right, Vec::new(), limit)
}

fn double(dir: &mut Directory) -> Result<()> {
    if dir.global_depth >= MAX_GLOBAL_DEPTH {
        return Err(internal("distinct directory"));
    }
    let old = std::mem::take(&mut dir.slots);
    dir.slots.reserve(old.len().saturating_mul(2));
    dir.slots.extend_from_slice(&old);
    dir.slots.extend_from_slice(&old);
    dir.global_depth += 1;
    if dir.slots.len() != directory_width(dir.global_depth)? {
        return Err(internal("distinct directory"));
    }
    Ok(())
}

fn slot(dir: &Directory, hash: u32) -> Result<&u32> {
    let width = directory_width(dir.global_depth)?;
    let index = if width == 1 {
        0
    } else {
        (hash as usize) & (width - 1)
    };
    dir.slots
        .get(index)
        .ok_or_else(|| corrupt(0, "distinct directory is short"))
}

fn directory_width(depth: u8) -> Result<usize> {
    if depth > MAX_GLOBAL_DEPTH {
        return Err(internal("distinct directory"));
    }
    1usize
        .checked_shl(u32::from(depth))
        .ok_or_else(|| internal("distinct directory"))
}

fn depth_mask(depth: u8) -> Result<u32> {
    if depth == 0 {
        Ok(0)
    } else if depth > MAX_GLOBAL_DEPTH {
        Err(internal("distinct directory"))
    } else {
        Ok((1u32 << depth) - 1)
    }
}

fn cells_fit<S: Storage>(pager: &mut Pager<S>, cells: &[Cell], limit: usize) -> Result<bool> {
    if cells.len() > limit {
        return Ok(false);
    }
    let usable = usable(page_size(pager)?)?;
    let mut used = 0usize;
    for cell in cells {
        let len = cell_len(&cell.key)?;
        if len > usable {
            return Err(Error::new(
                ErrorKind::Limits(LimitKind::Memory),
                format!("distinct key is {len} bytes; a bucket page holds {usable}"),
            ));
        }
        used = used
            .checked_add(len)
            .ok_or_else(|| internal("distinct index"))?;
    }
    Ok(used <= usable)
}

fn cell_len(key: &[u8]) -> Result<usize> {
    2usize
        .checked_add(key.len())
        .and_then(|len| len.checked_add(COUNT_LEN))
        .ok_or_else(|| internal("distinct index"))
}

fn write_bucket<S: Storage>(
    pager: &mut Pager<S>,
    id: u32,
    local: u8,
    cells: &[Cell],
    old_chain: &[u32],
    limit: usize,
) -> Result<()> {
    let size = page_size(pager)?;
    let usable = usable(size)?;
    let mut chunks: Vec<Vec<&Cell>> = Vec::new();
    let mut current = Vec::new();
    let mut used = 0usize;
    for cell in cells {
        let len = cell_len(&cell.key)?;
        if len > usable {
            return Err(Error::new(
                ErrorKind::Limits(LimitKind::Memory),
                format!("distinct key is {len} bytes; a bucket page holds {usable}"),
            ));
        }
        let full = !current.is_empty() && (current.len() >= limit || used + len > usable);
        if full {
            chunks.push(std::mem::take(&mut current));
            used = 0;
        }
        current.push(cell);
        used += len;
    }
    chunks.push(current);
    let mut ids = vec![id];
    for chain_id in old_chain.iter().take(chunks.len().saturating_sub(1)) {
        ids.push(*chain_id);
    }
    while ids.len() < chunks.len() {
        ids.push(pager.alloc()?);
    }
    for (index, chunk) in chunks.iter().enumerate() {
        let next = ids.get(index + 1).copied().unwrap_or(0);
        write_bucket_page(pager, ids[index], local, chunk, next)?;
    }
    for chain_id in old_chain.iter().skip(chunks.len().saturating_sub(1)) {
        pager.free(*chain_id)?;
    }
    Ok(())
}

fn write_bucket_page<S: Storage>(
    pager: &mut Pager<S>,
    id: u32,
    local: u8,
    cells: &[&Cell],
    next: u32,
) -> Result<()> {
    let size = page_size(pager)? as usize;
    let mut page = vec![0u8; size];
    page[0] = KIND_BUCKET;
    write_u16(&mut page, 2, u16_len(cells.len())?)?;
    page[4] = local;
    write_u32(&mut page, 8, next)?;
    let mut cursor = HEADER;
    for cell in cells {
        write_u16(&mut page, cursor, u16_len(cell.key.len())?)?;
        cursor += 2;
        page.get_mut(cursor..cursor + cell.key.len())
            .ok_or_else(|| internal("distinct index"))?
            .copy_from_slice(&cell.key);
        cursor += cell.key.len();
        write_u64(&mut page, cursor, cell.count)?;
        cursor += COUNT_LEN;
    }
    if cursor > size - TRAILER {
        return Err(internal("distinct index"));
    }
    seal(id, &mut page)?;
    pager.write_page(id, page)
}

fn load_bucket<S: Storage>(pager: &mut Pager<S>, id: u32) -> Result<Bucket> {
    let mut cells = Vec::new();
    let mut chain = Vec::new();
    let mut local = 0u8;
    let mut next = id;
    let mut seen = HashSet::new();
    let mut first = true;
    while next != 0 {
        if !seen.insert(next) {
            return Err(corrupt(next, "bucket chain cycles"));
        }
        let page = page_bytes(pager, next)?;
        if page.first().copied() != Some(KIND_BUCKET) {
            return Err(corrupt(next, "page is not a bucket"));
        }
        if page.get(1).copied() != Some(0) || read_u16(&page, 6)? != 0 || read_u64(&page, 24)? != 0
        {
            return Err(corrupt(next, "bucket header is not empty"));
        }
        let depth = page
            .get(4)
            .copied()
            .ok_or_else(|| corrupt(next, "bucket header is truncated"))?;
        if first {
            local = depth;
            first = false;
        } else if depth != local {
            return Err(corrupt(next, "bucket chain changed depth"));
        }
        let count = usize::from(read_u16(&page, 2)?);
        let mut cursor = HEADER;
        let end = page.len() - TRAILER;
        for _ in 0..count {
            if cursor + 2 + COUNT_LEN > end {
                return Err(corrupt(next, "bucket cell is truncated"));
            }
            let key_len = usize::from(read_u16(&page, cursor)?);
            cursor += 2;
            if key_len > MAX_ENCODED_KEY || cursor + key_len + COUNT_LEN > end {
                return Err(corrupt(next, "bucket cell is outside the key cap"));
            }
            let key = page[cursor..cursor + key_len].to_vec();
            cursor += key_len;
            let count = read_u64(&page, cursor)?;
            cursor += COUNT_LEN;
            cells.push(Cell { key, count });
        }
        if page[cursor..end].iter().any(|byte| *byte != 0) {
            return Err(corrupt(next, "bucket page has trailing bytes"));
        }
        let link = read_u32(&page, 8)?;
        if link == next {
            return Err(corrupt(next, "bucket chain points at itself"));
        }
        if next != id {
            chain.push(next);
        }
        next = link;
    }
    Ok(Bucket {
        local_depth: local,
        cells,
        chain,
    })
}

fn write_directory<S: Storage>(pager: &mut Pager<S>, root: u32, dir: &Directory) -> Result<()> {
    let size = page_size(pager)?;
    let cap = dir_capacity(size)?;
    if dir.slots.is_empty() || dir.pages.first().copied() != Some(root) {
        return Err(internal("distinct directory"));
    }
    let chunks: Vec<&[u32]> = dir.slots.chunks(cap).collect();
    let mut pages = dir.pages.clone();
    while pages.len() < chunks.len() {
        pages.push(pager.alloc()?);
    }
    let extra = pages.split_off(chunks.len());
    for (index, chunk) in chunks.iter().enumerate() {
        let next = pages.get(index + 1).copied().unwrap_or(0);
        let start =
            u32::try_from(index.saturating_mul(cap)).map_err(|_| internal("distinct directory"))?;
        write_dir_page(
            pager,
            pages[index],
            DirHeader {
                root: index == 0,
                depth: dir.global_depth,
                groups: if index == 0 { dir.groups } else { 0 },
                next,
                start,
            },
            chunk,
        )?;
    }
    for id in extra {
        pager.free(id)?;
    }
    Ok(())
}

struct DirHeader {
    root: bool,
    depth: u8,
    groups: u64,
    next: u32,
    start: u32,
}

fn write_dir_page<S: Storage>(
    pager: &mut Pager<S>,
    id: u32,
    header: DirHeader,
    slots: &[u32],
) -> Result<()> {
    let size = page_size(pager)? as usize;
    let mut page = vec![0u8; size];
    page[0] = KIND_DIRECTORY;
    page[1] = if header.root { FLAG_ROOT } else { 0 };
    write_u16(&mut page, 2, u16_len(slots.len())?)?;
    page[4] = header.depth;
    write_u32(&mut page, 8, header.next)?;
    write_u32(&mut page, 12, header.start)?;
    if header.root {
        write_u64(&mut page, 24, header.groups)?;
    }
    for (index, slot) in slots.iter().enumerate() {
        if *slot == 0 {
            return Err(internal("distinct directory"));
        }
        write_u32(&mut page, HEADER + index * 4, *slot)?;
    }
    seal(id, &mut page)?;
    pager.write_page(id, page)
}

fn load_directory<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<Directory> {
    let mut slots = Vec::new();
    let mut pages = Vec::new();
    let mut next = root;
    let mut seen = HashSet::new();
    let mut depth = 0u8;
    let mut groups = 0u64;
    let mut first = true;
    let cap = dir_capacity(page_size(pager)?)?;
    while next != 0 {
        if !seen.insert(next) {
            return Err(corrupt(next, "distinct directory cycles"));
        }
        let page = page_bytes(pager, next)?;
        if page.first().copied() != Some(KIND_DIRECTORY) {
            return Err(corrupt(next, "page is not a distinct directory"));
        }
        let flags = page
            .get(1)
            .copied()
            .ok_or_else(|| corrupt(next, "directory header is truncated"))?;
        let is_root = flags == FLAG_ROOT;
        if flags & !FLAG_ROOT != 0 || is_root != first {
            return Err(corrupt(
                next,
                "directory root flag does not match the chain",
            ));
        }
        let found = page
            .get(4)
            .copied()
            .ok_or_else(|| corrupt(next, "directory header is truncated"))?;
        if found > MAX_GLOBAL_DEPTH {
            return Err(corrupt(next, "distinct directory is too deep"));
        }
        let count = usize::from(read_u16(&page, 2)?);
        if count > cap {
            return Err(corrupt(next, "directory page is overfull"));
        }
        let start = read_u32(&page, 12)?;
        if start as usize != slots.len() {
            return Err(corrupt(next, "directory page is out of order"));
        }
        let stored = read_u64(&page, 24)?;
        if first {
            depth = found;
            groups = stored;
        } else if found != depth || stored != 0 {
            return Err(corrupt(
                next,
                "directory continuation does not match the root",
            ));
        }
        let tail = HEADER + count * 4;
        if tail > page.len() - TRAILER {
            return Err(corrupt(next, "directory entries do not fit"));
        }
        if page[tail..page.len() - TRAILER]
            .iter()
            .any(|byte| *byte != 0)
        {
            return Err(corrupt(next, "directory page has trailing bytes"));
        }
        for index in 0..count {
            let id = read_u32(&page, HEADER + index * 4)?;
            if id == 0 {
                return Err(corrupt(next, "directory lists page 0"));
            }
            slots.push(id);
        }
        pages.push(next);
        let link = read_u32(&page, 8)?;
        if link == next {
            return Err(corrupt(next, "directory page points at itself"));
        }
        first = false;
        next = link;
    }
    if pages.first().copied() != Some(root) {
        return Err(corrupt(root, "page is not a distinct directory"));
    }
    if slots.len() != directory_width(depth)? {
        return Err(corrupt(root, "distinct directory has the wrong width"));
    }
    Ok(Directory {
        global_depth: depth,
        slots,
        groups,
        pages,
    })
}

fn freelist_ids<S: Storage>(pager: &mut Pager<S>) -> Result<HashSet<u32>> {
    let mut freelist = HashSet::new();
    let mut head = pager.header()?.freelist_head;
    let mut trunks = HashSet::new();
    while head != 0 {
        if !trunks.insert(head) {
            return Err(corrupt(head, "freelist trunk cycles"));
        }
        freelist.insert(head);
        let image = page_bytes(pager, head)?;
        let trunk = decode_trunk(head, &image)?;
        for id in trunk.ids {
            freelist.insert(id);
        }
        head = trunk.next;
    }
    Ok(freelist)
}

fn page_size<S: Storage>(pager: &mut Pager<S>) -> Result<u32> {
    Ok(pager.header()?.page_size)
}

fn usable(page_size: u32) -> Result<usize> {
    (page_size as usize)
        .checked_sub(HEADER + TRAILER)
        .ok_or_else(|| internal("distinct index"))
}

fn dir_capacity(page_size: u32) -> Result<usize> {
    Ok(usable(page_size)? / 4)
}

fn page_bytes<S: Storage>(pager: &mut Pager<S>, id: u32) -> Result<Vec<u8>> {
    let bytes = pager.get(id)?.bytes.clone();
    verify(id, &bytes)?;
    Ok(bytes)
}

fn check_key(key: &[u8]) -> Result<()> {
    if key.len() > MAX_ENCODED_KEY {
        Err(Error::new(
            ErrorKind::Limits(LimitKind::Memory),
            format!(
                "encoded key is {} bytes; the maximum is {MAX_ENCODED_KEY}",
                key.len()
            ),
        ))
    } else {
        Ok(())
    }
}

fn read_u16(page: &[u8], offset: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(read_array(page, offset)?))
}

fn read_u32(page: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(read_array(page, offset)?))
}

fn read_u64(page: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(read_array(page, offset)?))
}

fn read_array<const N: usize>(page: &[u8], offset: usize) -> Result<[u8; N]> {
    let Some(bytes) = page.get(offset..offset + N) else {
        return Err(corrupt(0, "page header is truncated"));
    };
    bytes.try_into().map_err(|_| internal("integer width"))
}

fn write_u16(page: &mut [u8], offset: usize, value: u16) -> Result<()> {
    write_at(page, offset, &value.to_le_bytes())
}

fn write_u32(page: &mut [u8], offset: usize, value: u32) -> Result<()> {
    write_at(page, offset, &value.to_le_bytes())
}

fn write_u64(page: &mut [u8], offset: usize, value: u64) -> Result<()> {
    write_at(page, offset, &value.to_le_bytes())
}

fn write_at(page: &mut [u8], offset: usize, bytes: &[u8]) -> Result<()> {
    let end = offset
        .checked_add(bytes.len())
        .ok_or_else(|| internal("distinct index"))?;
    let Some(slot) = page.get_mut(offset..end) else {
        return Err(internal("distinct index"));
    };
    slot.copy_from_slice(bytes);
    Ok(())
}

fn u16_len(len: usize) -> Result<u16> {
    u16::try_from(len).map_err(|_| internal("distinct index"))
}

fn corrupt(page_id: u32, message: impl Into<String>) -> Error {
    Error::new(
        ErrorKind::Corruption {
            page_id: Some(page_id),
        },
        message,
    )
}

fn internal(message: &'static str) -> Error {
    Error::new(ErrorKind::Internal("distinct index"), message)
}

#[cfg(test)]
pub(crate) fn insert_limited_for_test<S: Storage>(
    pager: &mut Pager<S>,
    root: u32,
    key: &[u8],
    limit: usize,
) -> Result<()> {
    insert_limited(pager, root, key, limit)
}

#[cfg(test)]
pub(crate) fn global_depth_for_test<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<u8> {
    Ok(load_directory(pager, root)?.global_depth)
}

#[cfg(test)]
pub(crate) fn bucket_chained_for_test<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<bool> {
    let dir = load_directory(pager, root)?;
    let mut seen = HashSet::new();
    for id in dir.slots {
        if seen.insert(id) && !load_bucket(pager, id)?.chain.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Add one to the first cell's count and leave the directory group count alone.
#[cfg(test)]
pub(crate) fn plant_wrong_count<S: Storage>(pager: &mut Pager<S>, root: u32) -> Result<()> {
    let dir = load_directory(pager, root)?;
    let id = *dir
        .slots
        .first()
        .ok_or_else(|| internal("distinct directory"))?;
    let mut bucket = load_bucket(pager, id)?;
    let cell = bucket
        .cells
        .first_mut()
        .ok_or_else(|| internal("distinct index"))?;
    cell.count = cell.count.checked_add(1).unwrap_or(cell.count - 1);
    write_bucket(
        pager,
        id,
        bucket.local_depth,
        &bucket.cells,
        &bucket.chain,
        usize::MAX,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::pager::PagerOptions;
    use crate::storage::vfs::SimDisk;

    fn fresh() -> Pager<SimDisk> {
        Pager::create(SimDisk::new(), PagerOptions::default()).expect("create")
    }

    fn key(n: u32) -> Vec<u8> {
        n.to_le_bytes().to_vec()
    }

    fn collisions(n: usize) -> Vec<Vec<u8>> {
        let mut buckets: std::collections::HashMap<u32, Vec<Vec<u8>>> =
            std::collections::HashMap::new();
        for i in 0..200_000u32 {
            let bytes = key(i);
            let low = crc32c(&bytes) & 0xFFFF;
            let entry = buckets.entry(low).or_default();
            entry.push(bytes);
            if entry.len() == n {
                return std::mem::take(entry);
            }
        }
        panic!("no crc collision");
    }

    #[test]
    fn counts_increment_and_a_zero_count_drops_the_cell() {
        let mut pager = fresh();
        let root = create(&mut pager).expect("root");
        insert(&mut pager, root, &key(1)).expect("first");
        insert(&mut pager, root, &key(1)).expect("second");
        insert(&mut pager, root, &key(2)).expect("other");
        let mut groups = groups(&mut pager, root).expect("groups");
        groups.sort();
        assert_eq!(groups, vec![(key(1), 2), (key(2), 1)]);
        assert_eq!(group_count(&mut pager, root).expect("count"), 2);
        remove(&mut pager, root, &key(1)).expect("down");
        remove(&mut pager, root, &key(1)).expect("gone");
        assert!(!contains(&mut pager, root, &key(1)).expect("absent"));
        assert!(contains(&mut pager, root, &key(2)).expect("kept"));
        assert_eq!(group_count(&mut pager, root).expect("one"), 1);
        audit(&mut pager, root).expect("audit");
        let err = remove(&mut pager, root, &key(1)).expect_err("missing");
        assert!(matches!(err.kind, ErrorKind::Internal("distinct index")));
    }

    #[test]
    fn the_directory_doubles_and_both_keys_stay_findable() {
        let mut pager = fresh();
        let root = create(&mut pager).expect("root");
        insert_limited_for_test(&mut pager, root, &key(1), 1).expect("one");
        insert_limited_for_test(&mut pager, root, &key(2), 1).expect("two");
        assert!(global_depth_for_test(&mut pager, root).expect("depth") >= 1);
        assert!(contains(&mut pager, root, &key(1)).expect("1"));
        assert!(contains(&mut pager, root, &key(2)).expect("2"));
        audit(&mut pager, root).expect("audit");
    }

    #[test]
    fn a_skewed_bucket_chains_past_depth_16() {
        let keys = collisions(3);
        let mut pager = fresh();
        let root = create(&mut pager).expect("root");
        for key in &keys {
            insert_limited_for_test(&mut pager, root, key, 1).expect("insert");
        }
        assert_eq!(global_depth_for_test(&mut pager, root).expect("depth"), 16);
        assert!(bucket_chained_for_test(&mut pager, root).expect("chain"));
        for key in &keys {
            assert!(contains(&mut pager, root, key).expect("found"));
        }
        audit(&mut pager, root).expect("audit");
    }

    #[test]
    fn a_committed_directory_survives_a_crash() {
        let mut pager = fresh();
        let root = create(&mut pager).expect("root");
        insert(&mut pager, root, &key(7)).expect("insert");
        pager.commit_frames().expect("commit");
        let mut disk = pager.into_storage();
        disk.crash();
        let mut pager = Pager::open(disk, PagerOptions::default()).expect("recover");
        assert!(contains(&mut pager, root, &key(7)).expect("kept"));
        destroy(&mut pager, root).expect("destroy");
    }
}
