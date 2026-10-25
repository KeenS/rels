//! Redo log. A frame chain hangs off a 64-byte header. A bad checksum ends the chain.
//!
//! The first frame's previous CRC is the header CRC. `COMMIT` and `CHECKPOINT` carry no page.

use crate::error::{Error, ErrorKind, Result};
use crate::limits::ALLOWED_PAGE_SIZES;
use crate::storage::checksum::{Crc32c, crc32c};

/// Bytes in the WAL header.
pub(crate) const HEADER_LEN: u64 = 64;
/// Bytes in a frame header. A page image, when present, follows immediately.
pub(crate) const FRAME_HEADER_LEN: u64 = 32;

/// The frame stores a page image.
pub(crate) const FLAG_PAGE: u32 = 1;
/// The frame commits every page frame before it.
pub(crate) const FLAG_COMMIT: u32 = 2;
/// The frame records that the main file already holds those pages.
pub(crate) const FLAG_CHECKPOINT: u32 = 4;

const WAL_MAGIC: [u8; 8] = *b"RELSWAL\x01";
const FRAME_MAGIC: [u8; 4] = *b"RLFR";
const FORMAT_VERSION: u32 = 1;
const KNOWN_FLAGS: u32 = FLAG_PAGE | FLAG_COMMIT | FLAG_CHECKPOINT;

/// How far `commit` pushes a finished transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum SyncMode {
    /// `fdatasync` the WAL before `commit` returns.
    #[default]
    Full,
    /// Leave the WAL in the page cache. The next call syncs after 100 commits or 10 ms.
    Normal,
    /// Sync on `close`, `sync`, and `checkpoint` only.
    Off,
}

/// Fields of a valid 64-byte header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WalHeader {
    /// Page size copied from the main file.
    pub page_size: u32,
    /// Incarnation salt. Never zero once a log exists.
    pub salt: u64,
    /// CRC of the header with this field treated as zero.
    pub header_crc: u32,
}

/// One frame after the chain CRC has been checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrameRecord {
    /// Offset of the frame header.
    pub offset: u64,
    /// Page id, or 0 when the frame has no image.
    pub page_id: u32,
    /// Transaction id. Meaningful on `COMMIT`.
    pub txn_id: u64,
    /// `FLAG_PAGE`, `FLAG_COMMIT`, or `FLAG_CHECKPOINT`.
    pub flags: u32,
    /// Committed page count. Meaningful on `COMMIT`.
    pub page_count: u32,
    /// Page image, or empty.
    pub image: Vec<u8>,
}

/// A header plus the frames whose CRCs continue the chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Scan {
    /// Decoded header.
    pub header: WalHeader,
    /// Frames in file order. The torn tail is not included.
    pub frames: Vec<FrameRecord>,
}

/// Fields written into a frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameSpec {
    /// Page id. Zero when the frame has no image.
    pub page_id: u32,
    /// Transaction id.
    pub txn_id: u64,
    /// Exactly one of the frame flags.
    pub flags: u32,
    /// Page count stored for a commit frame.
    pub page_count: u32,
}

/// Encode a header. The reserved tail is zero.
pub(crate) fn encode_header(page_size: u32, salt: u64) -> [u8; 64] {
    let mut buf = [0u8; 64];
    buf[..8].copy_from_slice(&WAL_MAGIC);
    buf[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    buf[12..16].copy_from_slice(&page_size.to_le_bytes());
    buf[16..24].copy_from_slice(&salt.to_le_bytes());
    let crc = crc32c(&buf);
    buf[24..28].copy_from_slice(&crc.to_le_bytes());
    buf
}

/// CRC stored in an encoded header.
pub(crate) fn stored_header_crc(header: &[u8; 64]) -> u32 {
    u32::from_le_bytes([header[24], header[25], header[26], header[27]])
}

/// Encode a frame. `image` is empty unless `FLAG_PAGE` is set.
pub(crate) fn encode_frame(prev_crc: u32, spec: FrameSpec, image: &[u8]) -> Result<(Vec<u8>, u32)> {
    let mut header = [0u8; 32];
    header[..4].copy_from_slice(&FRAME_MAGIC);
    header[8..12].copy_from_slice(&spec.page_id.to_le_bytes());
    header[12..20].copy_from_slice(&spec.txn_id.to_le_bytes());
    header[20..24].copy_from_slice(&spec.flags.to_le_bytes());
    header[24..28].copy_from_slice(&spec.page_count.to_le_bytes());
    let chain = frame_crc(prev_crc, &header, image);
    header[4..8].copy_from_slice(&chain.to_le_bytes());
    let mut out = Vec::with_capacity(header.len() + image.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(image);
    Ok((out, chain))
}

/// Read a header and every frame whose CRC continues the chain.
///
/// A short tail, a bad CRC, a non-zero reserved word, or an unknown flag ends the log.
/// Those bytes are not an error. A bad header is.
pub(crate) fn scan(bytes: &[u8]) -> Result<Scan> {
    if bytes.len() < HEADER_LEN as usize {
        return Err(corrupt("WAL header is truncated"));
    }
    let header = decode_header(bytes)?;
    let mut offset = HEADER_LEN as usize;
    let mut prev = header.header_crc;
    let mut frames = Vec::new();
    while offset + FRAME_HEADER_LEN as usize <= bytes.len() {
        let raw = &bytes[offset..offset + FRAME_HEADER_LEN as usize];
        let reserved = u32::from_le_bytes(read4(raw, 28)?);
        let flags = u32::from_le_bytes(read4(raw, 20)?);
        let image_len = image_len(flags, header.page_size);
        let Some(image_end) = offset
            .checked_add(FRAME_HEADER_LEN as usize)
            .and_then(|start| start.checked_add(image_len))
        else {
            break;
        };
        if image_end > bytes.len() {
            break;
        }
        let image = &bytes[offset + FRAME_HEADER_LEN as usize..image_end];
        let mut zeroed = [0u8; 32];
        zeroed.copy_from_slice(raw);
        zeroed[4..8].fill(0);
        let chain = frame_crc(prev, &zeroed, image);
        let stored = u32::from_le_bytes(read4(raw, 4)?);
        if chain != stored || reserved != 0 || !one_known_flag(flags) {
            break;
        }
        let page_id = u32::from_le_bytes(read4(raw, 8)?);
        let txn_id = u64::from_le_bytes(read8(raw, 12)?);
        let page_count = u32::from_le_bytes(read4(raw, 24)?);
        frames.push(FrameRecord {
            offset: offset as u64,
            page_id,
            txn_id,
            flags,
            page_count,
            image: image.to_vec(),
        });
        prev = stored;
        offset = image_end;
    }
    Ok(Scan { header, frames })
}

fn decode_header(bytes: &[u8]) -> Result<WalHeader> {
    let magic = bytes
        .get(..8)
        .ok_or_else(|| corrupt("WAL header is truncated"))?;
    if magic != WAL_MAGIC {
        return Err(corrupt("WAL magic is not RELSWAL"));
    }
    let version = u32::from_le_bytes(read4(bytes, 8)?);
    if version != FORMAT_VERSION {
        return Err(Error::new(
            ErrorKind::UnsupportedVersion { found: version },
            format!("WAL format version {version} is not supported"),
        ));
    }
    let page_size = u32::from_le_bytes(read4(bytes, 12)?);
    if !ALLOWED_PAGE_SIZES.contains(&page_size) {
        return Err(corrupt("WAL page size is not supported"));
    }
    let salt = u64::from_le_bytes(read8(bytes, 16)?);
    let stored = u32::from_le_bytes(read4(bytes, 24)?);
    let mut zeroed = [0u8; 64];
    zeroed.copy_from_slice(&bytes[..64]);
    zeroed[24..28].fill(0);
    if stored != crc32c(&zeroed) {
        return Err(corrupt("WAL header checksum does not match"));
    }
    if bytes[28..64].iter().any(|byte| *byte != 0) {
        return Err(corrupt("WAL header reserved bytes are not zero"));
    }
    Ok(WalHeader {
        page_size,
        salt,
        header_crc: stored,
    })
}

fn frame_crc(prev_crc: u32, header_zero_crc: &[u8; 32], image: &[u8]) -> u32 {
    let mut crc = Crc32c::new();
    crc.update(&prev_crc.to_le_bytes());
    crc.update(header_zero_crc);
    crc.update(image);
    crc.finish()
}

fn image_len(flags: u32, page_size: u32) -> usize {
    if flags & FLAG_PAGE != 0 {
        page_size as usize
    } else {
        0
    }
}

fn one_known_flag(flags: u32) -> bool {
    flags != 0 && flags & !KNOWN_FLAGS == 0 && flags.count_ones() == 1
}

fn read4(bytes: &[u8], at: usize) -> Result<[u8; 4]> {
    bytes
        .get(at..at + 4)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| corrupt("WAL field is truncated"))
}

fn read8(bytes: &[u8], at: usize) -> Result<[u8; 8]> {
    bytes
        .get(at..at + 8)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| corrupt("WAL field is truncated"))
}

fn corrupt(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Corruption { page_id: None }, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_frames_roundtrip_until_a_bad_crc() {
        let header = encode_header(4096, 7);
        assert_eq!(&header[..8], b"RELSWAL\x01");
        let prev = stored_header_crc(&header);
        let page = vec![0x11; 4096];
        let (frame, chain) = encode_frame(
            prev,
            FrameSpec {
                page_id: 3,
                txn_id: 9,
                flags: FLAG_PAGE,
                page_count: 4,
            },
            &page,
        )
        .expect("page");
        assert_eq!(&frame[..4], b"RLFR");
        let (commit, _) = encode_frame(
            chain,
            FrameSpec {
                page_id: 0,
                txn_id: 9,
                flags: FLAG_COMMIT,
                page_count: 4,
            },
            &[],
        )
        .expect("commit");
        let mut bytes = header.to_vec();
        bytes.extend_from_slice(&frame);
        bytes.extend_from_slice(&commit);
        bytes.extend_from_slice(&[0xFF; 40]);
        let found = scan(&bytes).expect("scan");
        assert_eq!(found.header.salt, 7);
        assert_eq!(found.frames.len(), 2);
        assert_eq!(found.frames[0].image, page);
        assert_eq!(found.frames[1].flags, FLAG_COMMIT);
        assert_eq!(found.frames[1].page_count, 4);

        let at = (HEADER_LEN + FRAME_HEADER_LEN) as usize + page.len();
        bytes[at] ^= 0x01;
        let found = scan(&bytes).expect("torn");
        assert_eq!(found.frames.len(), 1);
        assert_eq!(found.frames[0].page_id, 3);
    }

    #[test]
    fn a_reserved_word_with_a_matching_crc_ends_the_chain() {
        let header = encode_header(4096, 1);
        let prev = stored_header_crc(&header);
        let (mut frame, _) = encode_frame(
            prev,
            FrameSpec {
                page_id: 0,
                txn_id: 1,
                flags: FLAG_COMMIT,
                page_count: 1,
            },
            &[],
        )
        .expect("commit");
        frame[28..32].copy_from_slice(&1u32.to_le_bytes());
        let mut zeroed = [0u8; 32];
        zeroed.copy_from_slice(&frame);
        zeroed[4..8].fill(0);
        let chain = frame_crc(prev, &zeroed, &[]);
        frame[4..8].copy_from_slice(&chain.to_le_bytes());
        let mut bytes = header.to_vec();
        bytes.extend_from_slice(&frame);
        let found = scan(&bytes).expect("scan");
        assert!(found.frames.is_empty());
    }
}
