use crate::device::BlockDevice;
use crate::exfat::Volume;
use crate::exfat::bitmap::Bitmap;
use crate::exfat::boot::{BootSector, FLAG_MEDIA_FAILURE, FLAG_VOLUME_DIRTY, MAX_CLUSTER_COUNT};
use crate::exfat::check;
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrowKind {
    /// The FAT region already has room for the new cluster count.
    Simple,
    /// The cluster heap moves back by `shift_clusters` to make room for a
    /// larger FAT; every cluster is renumbered and the in-use clusters among
    /// the first `shift_clusters` are moved into the new space.
    RelocateFat { shift_clusters: u32, moved_clusters: u64 },
}

#[derive(Clone, Debug)]
pub struct GrowPlan {
    pub old: BootSector,
    pub kind: GrowKind,
    /// In sectors.
    pub new_volume_length: u64,
    /// In sectors.
    pub new_cluster_heap_offset: u32,
    pub new_cluster_count: u32,
    /// In sectors.
    pub new_fat_length: u32,
    pub bitmap_clusters_old: u64,
    pub bitmap_clusters_new: u64,
    /// Largest VolumeLength (sectors) reachable without relocating the FAT.
    pub simple_limit_sectors: u64,
    /// Lost clusters found by the check (freed by a relocation).
    pub lost_clusters: u64,
}

impl GrowPlan {
    /// Change in usable space, in bytes.
    pub fn added_bytes(&self) -> u64 {
        (self.new_cluster_count as u64 - self.old.cluster_count as u64) * self.old.cluster_size()
    }
}

fn precondition<T>(m: impl Into<String>) -> Result<T> {
    Err(Error::Precondition(m.into()))
}

/// Validates the volume and computes the grown geometry. `target_sectors`
/// is the new VolumeLength; by default the whole device.
pub fn plan<D: BlockDevice>(vol: &mut Volume<D>, target_sectors: Option<u64>) -> Result<GrowPlan> {
    let old = vol.boot().clone();
    if old.number_of_fats != 1 {
        return Err(Error::Unsupported("volumes with 2 FATs (TexFAT)".into()));
    }
    if old.volume_flags & FLAG_VOLUME_DIRTY != 0 {
        return precondition("the volume is marked dirty; repair it with chkdsk (or run recover) first");
    }
    if old.volume_flags & FLAG_MEDIA_FAILURE != 0 {
        return precondition("the volume is marked as having media failures");
    }

    let device_sectors = vol.dev.len() >> old.bytes_per_sector_shift;
    let new_len = target_sectors.unwrap_or(device_sectors);
    if new_len > device_sectors {
        return precondition(format!("target of {new_len} sectors exceeds the device ({device_sectors} sectors)"));
    }
    if new_len < old.volume_length {
        return precondition("shrinking is not supported");
    }

    let spc_shift = old.sectors_per_cluster_shift;
    let spc = old.sectors_per_cluster();
    let heap = old.cluster_heap_offset as u64;
    let fat_offset = old.fat_offset as u64;
    let cc_at = |h: u64| ((new_len - h) >> spc_shift).min(MAX_CLUSTER_COUNT as u64);
    if cc_at(heap) <= old.cluster_count as u64 {
        return precondition(format!("less than one cluster ({} bytes) of space to add", old.cluster_size()));
    }

    let report = check(vol)?;
    if !report.is_clean() {
        let first: Vec<_> = report.errors.iter().take(5).cloned().collect();
        return precondition(format!(
            "the consistency check found {} error(s); run chkdsk first: {}",
            report.errors.len() as u64 + report.suppressed_errors,
            first.join("; ")
        ));
    }

    let bps = old.bytes_per_sector();
    let fat_capacity = ((heap - fat_offset) * bps / 4).saturating_sub(2).min(MAX_CLUSTER_COUNT as u64);
    let simple_limit_sectors = heap + (fat_capacity << spc_shift);

    // Find the smallest heap shift (in clusters, keeping the heap's alignment
    // up to 1 MiB-ish) whose freed sectors fit the FAT for the resulting size.
    let align = (1u64 << heap.trailing_zeros().min(11)).max(spc);
    let step = align / spc;
    let mut k = 0u64;
    let (new_cc, need_fat) = loop {
        let h1 = heap + k * spc;
        if h1 >= new_len || h1 > u32::MAX as u64 || k > old.cluster_count as u64 {
            return Err(Error::Unsupported("cannot make room for a large enough FAT".into()));
        }
        let cc = cc_at(h1);
        let need = old.fat_sectors_needed(cc as u32);
        if need <= h1 - fat_offset {
            break (cc as u32, need);
        }
        k += (need - (h1 - fat_offset)).div_ceil(spc).next_multiple_of(step);
    };
    let cs = old.cluster_size();
    let bitmap_clusters_new = Bitmap::bytes_needed(new_cc).div_ceil(cs);

    let kind = if k == 0 {
        GrowKind::Simple
    } else {
        let moved = (2..k as u32 + 2).filter(|&c| vol.bitmap.is_set(c)).count() as u64;
        let free_new = new_cc as u64 - (old.cluster_count as u64 - k);
        if moved + bitmap_clusters_new > free_new {
            return precondition(format!(
                "not enough new space: {} clusters must be moved but only {free_new} are added",
                moved + bitmap_clusters_new
            ));
        }
        GrowKind::RelocateFat { shift_clusters: k as u32, moved_clusters: moved }
    };
    if new_cc <= old.cluster_count {
        return precondition("the space gained does not cover the larger FAT");
    }

    Ok(GrowPlan {
        kind,
        new_volume_length: new_len,
        new_cluster_heap_offset: (heap + k * spc) as u32,
        new_cluster_count: new_cc,
        new_fat_length: (old.fat_length as u64).max(need_fat) as u32,
        bitmap_clusters_old: Bitmap::bytes_needed(old.cluster_count).div_ceil(cs),
        bitmap_clusters_new,
        simple_limit_sectors,
        lost_clusters: report.lost_clusters,
        old,
    })
}
