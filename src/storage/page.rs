//! Page images. Every page ends with a CRC32C that covers its page id.

use crate::error::{Error, ErrorKind, Result};
use crate::limits::ALLOWED_PAGE_SIZES;
use crate::storage::checksum::Crc32c;

/// On-disk magic. The last byte is the format generation inside the magic.
pub const MAGIC: [u8; 8] = *b"RELS\0DB\x01";

/// Little-endian marker. The byte-swapped word is [`ErrorKind::WrongEndian`].
pub const ENDIAN_MARKER: u32 = 0x0102_0304;

const SWAPPED_ENDIAN: u32 = 0x0403_0201;
const FORMAT_VERSION: u32 = 1;
const CRC_LEN: usize = 4;
const TRAILER_LEN: usize = 8;
const FLAG_CLEANLY_CLOSED: u32 = 1;
const FLAG_CHECKPOINT_COVERS_WAL: u32 = 2;
/// Words after the operator root that stay zero. Offset 124 through 164.
const RESERVED_ROOTS: usize = 11;

/// Catalog root page ids stored in page 0. Zero means the tree does not exist yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CatalogRoots {
    /// `sys.Relations`.
    pub relations: u32,
    /// `sys.Attributes`.
    pub attributes: u32,
    /// `sys.ScalarTypes`.
    pub scalar_types: u32,
    /// `sys.TypeConstraints`.
    pub type_constraints: u32,
    /// `sys.Keys`.
    pub keys: u32,
    /// `sys.KeyAttrs`.
    pub key_attrs: u32,
    /// `sys.Indexes`.
    pub indexes: u32,
    /// `sys.IndexAttrs`.
    pub index_attrs: u32,
    /// `sys.Constraints`.
    pub constraints: u32,
    /// `sys.Views`.
    pub views: u32,
    /// `sys.Variants`.
    pub variants: u32,
    /// `sys.VariantFields`.
    pub variant_fields: u32,
    /// `sys.TypeParams`.
    pub type_params: u32,
    /// `sys.TypeArgs`.
    pub type_args: u32,
    /// `sys.Operators`. Zero means the file has no operator catalog.
    ///
    /// This word lives at offset 120, the first formerly reserved slot.
    /// A zero word still opens. The following eleven words stay zero.
    pub operators: u32,
}

/// Page 0. The bytes after `next_txn_id` are zero until the trailer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page0 {
    /// 4096, 8192, 16384, or 32768.
    pub page_size: u32,
    /// Logical pages, including page 0.
    pub page_count: u32,
    /// Head trunk, or 0 when the freelist is empty.
    pub freelist_head: u32,
    /// Not a recovery input. Close does not set it.
    pub cleanly_closed: bool,
    /// Set by checkpoint after the main file holds the committed images.
    pub checkpoint_covers_wal: bool,
    /// Bumped when committed DDL changes the catalog.
    pub schema_version: u64,
    /// Application migration counter.
    pub user_version: u64,
    /// Next relation id. Never reused.
    pub next_rel_id: u32,
    /// Next user type id. Never reused.
    pub next_type_id: u32,
    /// Next index id. Never reused.
    pub next_index_id: u32,
    /// Next constraint id. Never reused.
    pub next_constraint_id: u32,
    /// B+tree roots.
    pub roots: CatalogRoots,
    /// Zero on a fresh file. Stays non-zero across checkpoint and close.
    pub wal_salt: u64,
    /// High-water plus one. Not reset on close.
    pub next_txn_id: u64,
}

impl Page0 {
    /// A one-page database. Counters start at 1 so zero can mean "none".
    pub fn fresh(page_size: u32) -> Result<Self> {
        if !ALLOWED_PAGE_SIZES.contains(&page_size) {
            return Err(Error::new(
                ErrorKind::Type,
                "page size must be 4096, 8192, 16384, or 32768",
            ));
        }
        Ok(Self {
            page_size,
            page_count: 1,
            freelist_head: 0,
            cleanly_closed: false,
            checkpoint_covers_wal: false,
            schema_version: 0,
            user_version: 0,
            next_rel_id: 1,
            next_type_id: 1,
            next_index_id: 1,
            next_constraint_id: 1,
            roots: CatalogRoots::default(),
            wal_salt: 0,
            next_txn_id: 1,
        })
    }

    /// Encode and seal as page 0.
    pub fn encode(&self) -> Result<Vec<u8>> {
        if !ALLOWED_PAGE_SIZES.contains(&self.page_size) {
            return Err(Error::new(
                ErrorKind::Type,
                "page size must be 4096, 8192, 16384, or 32768",
            ));
        }
        if self.page_count == 0 {
            return Err(corrupt(0, "page_count is zero"));
        }
        let mut page = vec![0u8; self.page_size as usize];
        page[..8].copy_from_slice(&MAGIC);
        write_u32(&mut page, 8, FORMAT_VERSION)?;
        write_u32(&mut page, 12, self.page_size)?;
        write_u32(&mut page, 16, self.page_count)?;
        write_u32(&mut page, 20, self.freelist_head)?;
        write_u32(&mut page, 24, ENDIAN_MARKER)?;
        write_u32(&mut page, 28, flags(self))?;
        write_u64(&mut page, 32, self.schema_version)?;
        write_u64(&mut page, 40, self.user_version)?;
        write_u32(&mut page, 48, self.next_rel_id)?;
        write_u32(&mut page, 52, self.next_type_id)?;
        write_u32(&mut page, 56, self.next_index_id)?;
        write_u32(&mut page, 60, self.next_constraint_id)?;
        for (index, root) in root_words(&self.roots).into_iter().enumerate() {
            write_u32(&mut page, 64 + index * 4, root)?;
        }
        write_u32(&mut page, 120, self.roots.operators)?;
        write_u64(&mut page, 168, self.wal_salt)?;
        write_u64(&mut page, 176, self.next_txn_id)?;
        seal(0, &mut page)?;
        Ok(page)
    }

    /// Check the trailer, then read the header. `page` must be exactly one page.
    pub fn decode(page: &[u8]) -> Result<Self> {
        verify(0, page)?;
        decode_checked(page)
    }
}

/// Write the trailer. The checksum covers `page_id` and the page with the CRC field zero.
pub fn seal(page_id: u32, page: &mut [u8]) -> Result<()> {
    let crc_at = crc_offset(page)?;
    page[crc_at..crc_at + CRC_LEN].fill(0);
    write_u32(page, crc_at + CRC_LEN, page_id)?;
    let crc = page_crc(page_id, page);
    write_u32(page, crc_at, crc)?;
    Ok(())
}

/// Reject a torn image, a bit flip, or a page stored at the wrong offset.
pub fn verify(page_id: u32, page: &[u8]) -> Result<()> {
    let crc_at = crc_offset(page)?;
    let stored_id = read_u32(page, crc_at + CRC_LEN)?;
    if stored_id != page_id {
        return Err(corrupt(page_id, "page id does not match its offset"));
    }
    let stored_crc = read_u32(page, crc_at)?;
    if stored_crc != page_crc(page_id, page) {
        return Err(corrupt(page_id, "page checksum does not match"));
    }
    Ok(())
}

fn decode_checked(page: &[u8]) -> Result<Page0> {
    let marker = read_u32(page, 24)?;
    if marker == SWAPPED_ENDIAN {
        return Err(Error::new(
            ErrorKind::WrongEndian,
            "database is not little-endian",
        ));
    }
    if marker != ENDIAN_MARKER {
        return Err(corrupt(0, "endian marker is not recognized"));
    }
    let magic = page
        .get(..8)
        .ok_or_else(|| corrupt(0, "page is shorter than the magic"))?;
    if magic != MAGIC {
        return Err(corrupt(0, "magic is not RELS"));
    }
    let version = read_u32(page, 8)?;
    if version != FORMAT_VERSION {
        return Err(Error::new(
            ErrorKind::UnsupportedVersion { found: version },
            format!("format version {version} is not supported"),
        ));
    }
    let page_size = read_u32(page, 12)?;
    if page_size as usize != page.len() || !ALLOWED_PAGE_SIZES.contains(&page_size) {
        return Err(corrupt(0, "page size does not match the image"));
    }
    let page_count = read_u32(page, 16)?;
    if page_count == 0 {
        return Err(corrupt(0, "page_count is zero"));
    }
    let flag_bits = read_u32(page, 28)?;
    if flag_bits & !(FLAG_CLEANLY_CLOSED | FLAG_CHECKPOINT_COVERS_WAL) != 0 {
        return Err(corrupt(0, "unknown page 0 flag"));
    }
    let mut roots = [0u32; 14];
    for (index, root) in roots.iter_mut().enumerate() {
        *root = read_u32(page, 64 + index * 4)?;
    }
    let operators = read_u32(page, 120)?;
    for index in 0..RESERVED_ROOTS {
        if read_u32(page, 124 + index * 4)? != 0 {
            return Err(corrupt(0, "reserved header field is not zero"));
        }
    }
    Ok(Page0 {
        page_size,
        page_count,
        freelist_head: read_u32(page, 20)?,
        cleanly_closed: flag_bits & FLAG_CLEANLY_CLOSED != 0,
        checkpoint_covers_wal: flag_bits & FLAG_CHECKPOINT_COVERS_WAL != 0,
        schema_version: read_u64(page, 32)?,
        user_version: read_u64(page, 40)?,
        next_rel_id: read_u32(page, 48)?,
        next_type_id: read_u32(page, 52)?,
        next_index_id: read_u32(page, 56)?,
        next_constraint_id: read_u32(page, 60)?,
        roots: CatalogRoots {
            relations: roots[0],
            attributes: roots[1],
            scalar_types: roots[2],
            type_constraints: roots[3],
            keys: roots[4],
            key_attrs: roots[5],
            indexes: roots[6],
            index_attrs: roots[7],
            constraints: roots[8],
            views: roots[9],
            variants: roots[10],
            variant_fields: roots[11],
            type_params: roots[12],
            type_args: roots[13],
            operators,
        },
        wal_salt: read_u64(page, 168)?,
        next_txn_id: read_u64(page, 176)?,
    })
}

fn flags(header: &Page0) -> u32 {
    let mut bits = 0;
    if header.cleanly_closed {
        bits |= FLAG_CLEANLY_CLOSED;
    }
    if header.checkpoint_covers_wal {
        bits |= FLAG_CHECKPOINT_COVERS_WAL;
    }
    bits
}

fn root_words(roots: &CatalogRoots) -> [u32; 14] {
    [
        roots.relations,
        roots.attributes,
        roots.scalar_types,
        roots.type_constraints,
        roots.keys,
        roots.key_attrs,
        roots.indexes,
        roots.index_attrs,
        roots.constraints,
        roots.views,
        roots.variants,
        roots.variant_fields,
        roots.type_params,
        roots.type_args,
    ]
}

fn page_crc(page_id: u32, page: &[u8]) -> u32 {
    let crc_at = page.len() - TRAILER_LEN;
    let mut crc = Crc32c::new();
    crc.update(&page_id.to_le_bytes());
    crc.update(&page[..crc_at]);
    crc.update(&[0, 0, 0, 0]);
    crc.update(&page[crc_at + CRC_LEN..]);
    crc.finish()
}

fn crc_offset(page: &[u8]) -> Result<usize> {
    let Ok(len) = u32::try_from(page.len()) else {
        return Err(corrupt(None::<u32>, "page image has an illegal size"));
    };
    if !ALLOWED_PAGE_SIZES.contains(&len) {
        return Err(corrupt(None::<u32>, "page image has an illegal size"));
    }
    Ok(page.len() - TRAILER_LEN)
}

fn read_u32(page: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(read_array(page, offset)?))
}

fn read_u64(page: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(read_array(page, offset)?))
}

fn read_array<const N: usize>(page: &[u8], offset: usize) -> Result<[u8; N]> {
    let Some(bytes) = page.get(offset..offset + N) else {
        return Err(corrupt(0, "header is truncated"));
    };
    bytes.try_into().map_err(|_| internal("integer width"))
}

fn write_u32(page: &mut [u8], offset: usize, value: u32) -> Result<()> {
    write_bytes(page, offset, &value.to_le_bytes())
}

fn write_u64(page: &mut [u8], offset: usize, value: u64) -> Result<()> {
    write_bytes(page, offset, &value.to_le_bytes())
}

fn write_bytes(page: &mut [u8], offset: usize, bytes: &[u8]) -> Result<()> {
    let Some(slot) = page.get_mut(offset..offset + bytes.len()) else {
        return Err(corrupt(0, "header does not fit in the page"));
    };
    slot.copy_from_slice(bytes);
    Ok(())
}

fn corrupt(page_id: impl Into<Option<u32>>, message: impl Into<String>) -> Error {
    Error::new(
        ErrorKind::Corruption {
            page_id: page_id.into(),
        },
        message,
    )
}

fn internal(what: &'static str) -> Error {
    Error::new(ErrorKind::Internal(what), what)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Page0 {
        let mut header = Page0::fresh(4096).expect("fresh");
        header.page_count = 3;
        header.freelist_head = 2;
        header.checkpoint_covers_wal = true;
        header.schema_version = 4;
        header.user_version = 9;
        header.next_rel_id = 8;
        header.roots.relations = 1;
        header.wal_salt = 0x1111_2222_3333_4444;
        header.next_txn_id = 12;
        header
    }

    #[test]
    fn page_zero_roundtrips_salt_txn_and_checkpoint_flag() {
        let header = sample();
        let page = header.encode().expect("encode");
        assert_eq!(Page0::decode(&page).expect("decode"), header);
    }

    #[test]
    fn an_operator_root_roundtrips_and_the_next_word_stays_reserved() {
        let mut header = sample();
        header.roots.operators = 9;
        let page = header.encode().expect("encode");
        assert_eq!(Page0::decode(&page).expect("decode").roots.operators, 9);
        let mut bad = page.clone();
        bad[124..128].copy_from_slice(&1u32.to_le_bytes());
        seal(0, &mut bad).expect("seal");
        assert!(Page0::decode(&bad).is_err());
    }

    #[test]
    fn a_bit_flip_fails_the_checksum() {
        let mut page = sample().encode().expect("encode");
        page[100] ^= 0x01;
        let err = Page0::decode(&page).expect_err("flip");
        assert!(matches!(
            err.kind,
            ErrorKind::Corruption { page_id: Some(0) }
        ));
    }

    #[test]
    fn the_page_id_is_inside_the_checksum() {
        let page = sample().encode().expect("encode");
        let err = verify(1, &page).expect_err("offset");
        assert!(matches!(
            err.kind,
            ErrorKind::Corruption { page_id: Some(1) }
        ));
        let mut swapped = page.clone();
        let at = swapped.len() - 4;
        swapped[at..].copy_from_slice(&1u32.to_le_bytes());
        let err = verify(1, &swapped).expect_err("patched id");
        assert!(matches!(err.kind, ErrorKind::Corruption { .. }));
    }

    #[test]
    fn a_torn_tail_fails_the_checksum() {
        let mut page = sample().encode().expect("encode");
        page[512..].fill(0);
        let err = verify(0, &page).expect_err("torn");
        assert!(matches!(err.kind, ErrorKind::Corruption { .. }));
    }

    #[test]
    fn a_swapped_endian_marker_is_not_generic_corruption() {
        let mut header = sample();
        let mut page = header.encode().expect("encode");
        page[24..28].copy_from_slice(&SWAPPED_ENDIAN.to_le_bytes());
        seal(0, &mut page).expect("seal");
        let err = Page0::decode(&page).expect_err("endian");
        assert!(matches!(err.kind, ErrorKind::WrongEndian));
        header.page_size = 100;
        assert!(matches!(
            header.encode().expect_err("size").kind,
            ErrorKind::Type
        ));
    }

    #[test]
    fn random_pages_fail_closed_or_decode_without_panicking() {
        let mut state = 0xA5A5_1234u32;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as u8
        };
        assert!(Page0::decode(&[]).is_err());
        assert!(verify(0, &[]).is_err());
        assert!(Page0::decode(&[0, 1, 2, 3]).is_err());
        for _ in 0..64 {
            let mut page = vec![0u8; 4096];
            for byte in &mut page {
                *byte = next();
            }
            let _ = Page0::decode(&page);
            let _ = verify(0, &page);
            seal(0, &mut page).expect("seal");
            let _ = Page0::decode(&page);
        }
    }
}
