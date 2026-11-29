//! Allocation bitmap: one bit per cluster, bit 0 of byte 0 is cluster 2.

use crate::Result;
use crate::error::corrupt;

#[derive(Clone, Debug)]
pub struct Bitmap {
    pub bytes: Vec<u8>,
    pub cluster_count: u32,
}

impl Bitmap {
    pub fn bytes_needed(cluster_count: u32) -> u64 {
        (cluster_count as u64).div_ceil(8)
    }

    pub fn new_empty(cluster_count: u32) -> Self {
        Self { bytes: vec![0; Self::bytes_needed(cluster_count) as usize], cluster_count }
    }

    pub fn from_bytes(mut bytes: Vec<u8>, cluster_count: u32) -> Result<Self> {
        let need = Self::bytes_needed(cluster_count) as usize;
        if bytes.len() < need {
            return corrupt(format!(
                "allocation bitmap is {} bytes, {need} needed for {cluster_count} clusters",
                bytes.len()
            ));
        }
        bytes.truncate(need);
        Ok(Self { bytes, cluster_count })
    }

    pub fn is_set(&self, c: u32) -> bool {
        let i = (c - 2) as usize;
        self.bytes[i / 8] >> (i % 8) & 1 == 1
    }

    pub fn set(&mut self, c: u32, used: bool) {
        let i = (c - 2) as usize;
        if used {
            self.bytes[i / 8] |= 1 << (i % 8);
        } else {
            self.bytes[i / 8] &= !(1 << (i % 8));
        }
    }

    pub fn count_set(&self) -> u64 {
        (2..self.cluster_count as u64 + 2).filter(|&c| self.is_set(c as u32)).count() as u64
    }
}
