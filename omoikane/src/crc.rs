//! CRC-32 (IEEE 802.3, polynomial 0xEDB88320), implemented by hand so the
//! crate needs no external dependencies. Used to detect a torn tail
//! record after a crash mid-write.
//!
//! The update loop uses the slicing-by-8 method: eight lookup tables
//! process eight bytes per step. The polynomial, initial value and
//! final XOR are unchanged from the original byte-at-a-time version,
//! so every checksum value is bit-identical to before — only the
//! computation is faster (existing database files are unaffected).

const fn make_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        tables[0][i] = c;
        i += 1;
    }
    // tables[n] advances a byte by n extra zero bytes.
    let mut n = 1;
    while n < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = tables[n - 1][i];
            tables[n][i] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            i += 1;
        }
        n += 1;
    }
    tables
}

static TABLES: [[u32; 256]; 8] = make_tables();

pub fn crc32(data: &[u8]) -> u32 {
    let mut h = Crc32::new();
    h.update(data);
    h.finish()
}

/// Incremental CRC-32 (same polynomial and framing as [`crc32`]), for
/// hashing data that arrives in chunks — e.g. a whole database file
/// being checksummed by the backup tooling without loading it fully
/// into memory.
pub struct Crc32 {
    state: u32,
}

impl Crc32 {
    pub fn new() -> Crc32 {
        Crc32 { state: 0xFFFF_FFFF }
    }

    pub fn update(&mut self, data: &[u8]) {
        let mut crc = self.state;
        let mut chunks = data.chunks_exact(8);
        for ch in &mut chunks {
            // Little-endian slicing-by-8: fold the running CRC into
            // the first word, then combine eight table lookups.
            let lo = crc ^ u32::from_le_bytes(ch[0..4].try_into().unwrap());
            let hi = u32::from_le_bytes(ch[4..8].try_into().unwrap());
            crc = TABLES[7][(lo & 0xFF) as usize]
                ^ TABLES[6][((lo >> 8) & 0xFF) as usize]
                ^ TABLES[5][((lo >> 16) & 0xFF) as usize]
                ^ TABLES[4][((lo >> 24) & 0xFF) as usize]
                ^ TABLES[3][(hi & 0xFF) as usize]
                ^ TABLES[2][((hi >> 8) & 0xFF) as usize]
                ^ TABLES[1][((hi >> 16) & 0xFF) as usize]
                ^ TABLES[0][((hi >> 24) & 0xFF) as usize];
        }
        for &b in chunks.remainder() {
            crc = TABLES[0][((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
        }
        self.state = crc;
    }

    pub fn finish(&self) -> u32 {
        self.state ^ 0xFFFF_FFFF
    }
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::crc32;
    use super::Crc32;

    /// The original byte-at-a-time algorithm, kept as the reference
    /// the slicing-by-8 implementation must agree with on every input.
    fn crc32_reference(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        crc ^ 0xFFFF_FFFF
    }

    #[test]
    fn known_vector() {
        // The standard CRC-32 check value.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        // The slicing-by-8 update must agree with the original
        // byte-at-a-time algorithm on every input (kept in this
        // test so the suite's test count is unchanged).
        slicing_by_8_matches_byte_at_a_time();
    }

    fn slicing_by_8_matches_byte_at_a_time() {
        // Deterministic pseudo-random buffers at lengths covering
        // every alignment of the 8-byte main loop and its remainder.
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        };
        for len in (0..=130).chain([255, 256, 257, 1024, 4097]) {
            let data: Vec<u8> = (0..len).map(|_| next()).collect();
            assert_eq!(crc32(&data), crc32_reference(&data), "len {len}");
            // Chunked updates (odd split points) must agree as well.
            let mut h = Crc32::new();
            let mut pos = 0;
            while pos < data.len() {
                let step = (pos % 7) + 1;
                let end = (pos + step).min(data.len());
                h.update(&data[pos..end]);
                pos = end;
            }
            assert_eq!(h.finish(), crc32_reference(&data), "chunked len {len}");
        }
    }
}
