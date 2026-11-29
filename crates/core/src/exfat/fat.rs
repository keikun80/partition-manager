//! File Allocation Table.

use super::boot::BootSector;
use crate::Result;
use crate::device::BlockDevice;
use crate::error::corrupt;

pub const FAT_END_OF_CHAIN: u32 = 0xFFFF_FFFF;
pub const FAT_BAD_CLUSTER: u32 = 0xFFFF_FFF7;
pub const FAT_MEDIA_DESCRIPTOR: u32 = 0xFFFF_FFF8;

/// The whole (active) FAT held in memory: `cluster_count + 2` entries.
#[derive(Clone, Debug)]
pub struct Fat {
    pub entries: Vec<u32>,
}

impl Fat {
    pub fn read<D: BlockDevice + ?Sized>(dev: &mut D, boot: &BootSector) -> Result<Self> {
        let n = boot.cluster_count as usize + 2;
        let mut buf = vec![0u8; n * 4];
        dev.read_at(boot.fat_byte_offset(boot.active_fat()), &mut buf)?;
        let entries = buf
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        Ok(Self { entries })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.entries.iter().flat_map(|e| e.to_le_bytes()).collect()
    }

    pub fn cluster_count(&self) -> u32 {
        (self.entries.len() - 2) as u32
    }

    pub fn is_valid_cluster(&self, c: u32) -> bool {
        c >= 2 && (c as usize) < self.entries.len()
    }

    pub fn get(&self, c: u32) -> u32 {
        self.entries[c as usize]
    }

    pub fn set(&mut self, c: u32, v: u32) {
        self.entries[c as usize] = v;
    }

    /// Follows a cluster chain to its end-of-chain marker. Fails on invalid
    /// links and on loops (a chain longer than the cluster count).
    pub fn chain(&self, first: u32) -> Result<Vec<u32>> {
        let max = self.entries.len() - 2;
        let mut out = Vec::new();
        let mut c = first;
        loop {
            if !self.is_valid_cluster(c) {
                return corrupt(format!(
                    "FAT chain starting at cluster {first} references invalid cluster {c:#x}"
                ));
            }
            out.push(c);
            if out.len() > max {
                return corrupt(format!("FAT chain starting at cluster {first} loops"));
            }
            match self.get(c) {
                FAT_END_OF_CHAIN => return Ok(out),
                next => c = next,
            }
        }
    }
}
