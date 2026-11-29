//! Up-case table, its checksum and file-name hashing.

use crate::Result;
use crate::error::corrupt;

#[derive(Clone, Debug)]
pub struct Upcase {
    map: Vec<u16>,
}

impl Upcase {
    /// Decodes a (possibly compressed) up-case table. In the compressed form
    /// `0xFFFF, n` stands for `n` identity mappings.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if !bytes.len().is_multiple_of(2) {
            return corrupt("up-case table has odd length");
        }
        let words: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        let mut map = Vec::with_capacity(words.len());
        let mut i = 0;
        while i < words.len() {
            if words[i] == 0xFFFF && i + 1 < words.len() {
                let run = words[i + 1] as usize;
                let start = map.len();
                map.extend((start..start + run).map(|c| c as u16));
                i += 2;
            } else {
                map.push(words[i]);
                i += 1;
            }
            if map.len() > 0x10000 {
                return corrupt("up-case table maps more than 65536 characters");
            }
        }
        Ok(Self { map })
    }

    /// Characters beyond the end of the table map to themselves.
    pub fn to_upper(&self, c: u16) -> u16 {
        self.map.get(c as usize).copied().unwrap_or(c)
    }

    /// Minimal uncompressed table covering ASCII (used by the test formatter).
    pub fn ascii_table_bytes() -> Vec<u8> {
        (0u16..128)
            .map(|c| if (b'a' as u16..=b'z' as u16).contains(&c) { c - 32 } else { c })
            .flat_map(|c| c.to_le_bytes())
            .collect()
    }
}

/// TableChecksum of the up-case table entry.
pub fn table_checksum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |s, &b| s.rotate_right(1).wrapping_add(b as u32))
}

/// NameHash of the stream extension entry.
pub fn name_hash(name: &[u16], up: &Upcase) -> u16 {
    let mut h: u16 = 0;
    for &ch in name {
        for b in up.to_upper(ch).to_le_bytes() {
            h = h.rotate_right(1).wrapping_add(b as u16);
        }
    }
    h
}
