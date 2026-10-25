//! CRC32C (Castagnoli). Software table, not a hardware instruction.

const TABLE: [u32; 256] = crc_table();

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 == 1 {
                crc = (crc >> 1) ^ 0x82F6_3B78;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// Incremental CRC32C. The value is initialized and finalized.
pub(crate) struct Crc32c {
    crc: u32,
}

impl Crc32c {
    pub(crate) fn new() -> Self {
        Self { crc: 0xFFFF_FFFF }
    }

    pub(crate) fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            let index = ((self.crc ^ u32::from(byte)) & 0xFF) as usize;
            self.crc = TABLE[index] ^ (self.crc >> 8);
        }
    }

    pub(crate) fn finish(self) -> u32 {
        !self.crc
    }
}

/// CRC32C of a whole buffer.
pub(crate) fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = Crc32c::new();
    crc.update(bytes);
    crc.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn castagnoli_matches_the_check_value() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }
}
