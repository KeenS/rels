//! Freelist trunks. Kind 4 pages hold a next pointer and packed page ids.
//!
//! Capacity is `(page_size - 36 - 8) / 4`. `cell_start` is unused and must be 0.

use crate::error::{Error, ErrorKind, Result};
use crate::limits::ALLOWED_PAGE_SIZES;
use crate::storage::page::{seal, verify};

/// Page kind for a freelist trunk.
pub(crate) const KIND_FREELIST: u8 = 4;

const NEXT_AT: usize = 32;
const IDS_AT: usize = 36;
const TRAILER_LEN: usize = 8;

/// One trunk: the next trunk, or 0, then the free page ids packed after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Trunk {
    /// Next trunk page, or 0 at the end of the chain.
    pub next: u32,
    /// Free page ids. The trunk page itself is not in this list.
    pub ids: Vec<u32>,
}

/// How many page ids fit in a trunk of this size.
pub(crate) fn trunk_capacity(page_size: u32) -> usize {
    page_size.saturating_sub(IDS_AT as u32 + TRAILER_LEN as u32) as usize / 4
}

/// Seal a trunk image for `page_id`.
pub(crate) fn encode_trunk(page_id: u32, page_size: u32, trunk: &Trunk) -> Result<Vec<u8>> {
    if !ALLOWED_PAGE_SIZES.contains(&page_size) {
        return Err(Error::new(
            ErrorKind::Type,
            "page size must be 4096, 8192, 16384, or 32768",
        ));
    }
    let capacity = trunk_capacity(page_size);
    if trunk.ids.len() > capacity {
        return Err(corrupt(page_id, "freelist trunk is overfull"));
    }
    if trunk.next == page_id || trunk.ids.iter().any(|id| *id == 0 || *id == page_id) {
        return Err(corrupt(page_id, "freelist trunk lists itself or page 0"));
    }
    let slots =
        u16::try_from(trunk.ids.len()).map_err(|_| internal("freelist trunk is overfull"))?;
    let mut page = vec![0u8; page_size as usize];
    page[0] = KIND_FREELIST;
    write_u16(&mut page, 2, slots)?;
    write_u32(&mut page, NEXT_AT, trunk.next)?;
    for (index, id) in trunk.ids.iter().enumerate() {
        write_u32(&mut page, IDS_AT + index * 4, *id)?;
    }
    seal(page_id, &mut page)?;
    Ok(page)
}

/// Check the trailer and read the trunk. `cell_start` must be 0.
pub(crate) fn decode_trunk(page_id: u32, page: &[u8]) -> Result<Trunk> {
    verify(page_id, page)?;
    if page.first().copied() != Some(KIND_FREELIST) {
        return Err(corrupt(page_id, "page is not a freelist trunk"));
    }
    if read_u8(page, 1)? != 0 || read_u16(page, 4)? != 0 {
        return Err(corrupt(page_id, "freelist trunk header is not empty"));
    }
    if read_u32(page, 8)? != 0 || read_u32(page, 12)? != 0 {
        return Err(corrupt(page_id, "freelist trunk header is not empty"));
    }
    if read_u32(page, 16)? != 0 || read_u32(page, 20)? != 0 || read_u64(page, 24)? != 0 {
        return Err(corrupt(page_id, "freelist trunk header is not empty"));
    }
    let slots = usize::from(read_u16(page, 2)?);
    let page_size =
        u32::try_from(page.len()).map_err(|_| corrupt(page_id, "page image is too large"))?;
    if slots > trunk_capacity(page_size) {
        return Err(corrupt(page_id, "freelist trunk is overfull"));
    }
    let next = read_u32(page, NEXT_AT)?;
    if next == page_id {
        return Err(corrupt(page_id, "freelist trunk points at itself"));
    }
    let mut ids = Vec::with_capacity(slots);
    for index in 0..slots {
        let id = read_u32(page, IDS_AT + index * 4)?;
        if id == 0 || id == page_id {
            return Err(corrupt(page_id, "freelist trunk lists itself or page 0"));
        }
        ids.push(id);
    }
    Ok(Trunk { next, ids })
}

fn read_u8(page: &[u8], offset: usize) -> Result<u8> {
    page.get(offset)
        .copied()
        .ok_or_else(|| corrupt(0, "page header is truncated"))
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
    write_bytes(page, offset, &value.to_le_bytes())
}

fn write_u32(page: &mut [u8], offset: usize, value: u32) -> Result<()> {
    write_bytes(page, offset, &value.to_le_bytes())
}

fn write_bytes(page: &mut [u8], offset: usize, bytes: &[u8]) -> Result<()> {
    let Some(slot) = page.get_mut(offset..offset + bytes.len()) else {
        return Err(corrupt(0, "freelist trunk does not fit in the page"));
    };
    slot.copy_from_slice(bytes);
    Ok(())
}

fn corrupt(page_id: u32, message: impl Into<String>) -> Error {
    Error::new(
        ErrorKind::Corruption {
            page_id: Some(page_id),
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

    #[test]
    fn a_trunk_roundtrips_and_capacity_matches_the_gap() {
        assert_eq!(trunk_capacity(4096), (4096 - 36 - 8) / 4);
        let trunk = Trunk {
            next: 9,
            ids: vec![3, 4, 5],
        };
        let page = encode_trunk(2, 4096, &trunk).expect("encode");
        assert_eq!(decode_trunk(2, &page).expect("decode"), trunk);
        assert_eq!(page[0], KIND_FREELIST);
        assert_eq!(u16::from_le_bytes(page[4..6].try_into().expect("cell")), 0);
    }

    #[test]
    fn a_bit_flip_or_a_used_cell_start_is_corruption() {
        let mut page = encode_trunk(
            2,
            4096,
            &Trunk {
                next: 0,
                ids: vec![3],
            },
        )
        .expect("encode");
        page[36] ^= 0x01;
        assert!(matches!(
            decode_trunk(2, &page).expect_err("flip").kind,
            ErrorKind::Corruption { .. }
        ));
        let mut page = encode_trunk(
            2,
            4096,
            &Trunk {
                next: 0,
                ids: vec![3],
            },
        )
        .expect("encode");
        page[4] = 1;
        seal(2, &mut page).expect("seal");
        assert!(matches!(
            decode_trunk(2, &page).expect_err("cell").kind,
            ErrorKind::Corruption { .. }
        ));
    }

    #[test]
    fn the_trunk_cannot_list_itself_or_overflow() {
        let err = encode_trunk(
            2,
            4096,
            &Trunk {
                next: 2,
                ids: Vec::new(),
            },
        )
        .expect_err("self");
        assert!(matches!(err.kind, ErrorKind::Corruption { .. }));
        let ids = vec![3; trunk_capacity(4096) + 1];
        let err = encode_trunk(2, 4096, &Trunk { next: 0, ids }).expect_err("full");
        assert!(matches!(err.kind, ErrorKind::Corruption { .. }));
    }
}
