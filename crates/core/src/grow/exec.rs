use super::plan::{GrowKind, GrowPlan};
use super::tx::{Stage, Transaction, WriteData};
use crate::device::BlockDevice;
use crate::exfat::Volume;
use crate::exfat::bitmap::Bitmap;
use crate::exfat::boot::{BootSector, FLAG_VOLUME_DIRTY, IN_PROGRESS_NAME};
use crate::exfat::dir::ENTRY_SIZE;
use crate::exfat::fat::FAT_END_OF_CHAIN;
use crate::{Error, Result};

/// Byte offset of directory entry `index` within a directory made of `clusters`.
pub(super) fn entry_offset(boot: &BootSector,clusters: &[u32], index: usize) -> u64 {
    let pos = (index * ENTRY_SIZE) as u64;
    let cs = boot.cluster_size();
    boot.cluster_byte_offset(clusters[(pos / cs) as usize]) + pos % cs
}

/// Turns a plan into the ordered writes that perform it.
pub fn build_transaction<D: BlockDevice>(vol: &mut Volume<D>, plan: &GrowPlan) -> Result<Transaction> {
    if vol.boot() != &plan.old {
        return Err(Error::Precondition("the volume changed since the plan was made".into()));
    }
    if vol.dev.len() < plan.new_volume_length << plan.old.bytes_per_sector_shift {
        return Err(Error::Precondition("the device is smaller than the planned volume".into()));
    }
    match plan.kind {
        GrowKind::Simple => simple(vol, plan),
        GrowKind::RelocateFat { shift_clusters, .. } => super::relocate::relocate(vol, plan, shift_clusters),
    }
}

/// Final boot region writes: backup first, main last (the main region is what
/// makes the new geometry live). Also clears VolumeDirty.
pub(super) fn push_boot_regions<D: BlockDevice>(
    tx: &mut Transaction,
    vol: &Volume<D>,
    edit: impl FnOnce(&mut BootSector),
) -> Result<()> {
    let mut region = vol.boot_region.clone();
    edit(&mut region.boot);
    region.boot.volume_flags &= !FLAG_VOLUME_DIRTY;
    region.sync();
    region.boot.validate()?;
    // Within each region sector 0 goes last: it carries the file system name,
    // so the region only looks like exFAT again once it is complete (single
    // sector writes are atomic; multi-sector writes may tear).
    let bps = region.boot.bytes_per_sector();
    let b = bps as usize;
    for (base, what) in [(12 * bps, "backup"), (0, "main")] {
        tx.bytes(Stage::Commit, base + bps, region.raw[b..].to_vec(), format!("{what} boot region sectors 1-11"));
        tx.bytes(Stage::Commit, base, region.raw[..b].to_vec(), format!("{what} boot sector"));
    }
    Ok(())
}

/// First commit writes: hide the volume from the OS (see [`IN_PROGRESS_NAME`])
/// and set VolumeDirty. The final boot region writes undo both.
pub(super) fn push_begin_commit(tx: &mut Transaction, old: &BootSector) {
    let bps = old.bytes_per_sector();
    tx.bytes(Stage::Commit, 3, IN_PROGRESS_NAME.to_vec(), "mark main boot sector in progress");
    tx.bytes(Stage::Commit, 12 * bps + 3, IN_PROGRESS_NAME.to_vec(), "mark backup boot sector in progress");
    let flags = old.volume_flags | FLAG_VOLUME_DIRTY;
    tx.bytes(Stage::Commit, 106, flags.to_le_bytes().to_vec(), "mark volume dirty");
}

fn simple<D: BlockDevice>(vol: &mut Volume<D>, plan: &GrowPlan) -> Result<Transaction> {
    let old = &plan.old;
    let cs = old.cluster_size();
    let old_cc = old.cluster_count;
    let new_cc = plan.new_cluster_count;
    let mut tx = Transaction::default();

    // Bitmap: copy the old bits, clear any stray bits past the old end, then
    // append new clusters (taken from the start of the added space) to its chain.
    let mut bm_chain = vol.allocation_clusters(&vol.bitmap_alloc)?;
    bm_chain.truncate(plan.bitmap_clusters_old as usize);
    let extra: Vec<u32> = (0..plan.bitmap_clusters_new - plan.bitmap_clusters_old)
        .map(|i| old_cc + 2 + i as u32)
        .collect();
    let mut bm = Bitmap::new_empty(new_cc);
    let full_bytes = (old_cc / 8) as usize;
    bm.bytes[..full_bytes].copy_from_slice(&vol.bitmap.bytes[..full_bytes]);
    for c in (2 + full_bytes as u32 * 8)..old_cc + 2 {
        bm.set(c, vol.bitmap.is_set(c));
    }
    for &c in &extra {
        bm.set(c, true);
    }
    let mut bm_bytes = bm.bytes.clone();
    bm_bytes.resize((plan.bitmap_clusters_new * cs) as usize, 0);

    // --- Prepare: past the old cluster heap, unused by the old volume. ---
    if !extra.is_empty() {
        let start = (plan.bitmap_clusters_old * cs) as usize;
        tx.bytes(
            Stage::Prepare,
            old.cluster_byte_offset(extra[0]),
            bm_bytes[start..].to_vec(),
            "new allocation bitmap clusters",
        );
    }

    // --- Commit: everything inside the old volume's metadata, journaled. ---
    push_begin_commit(&mut tx, old);
    let fat_base = old.fat_byte_offset(0);
    let new_entries = (new_cc - old_cc) as u64;
    tx.push(
        Stage::Commit,
        fat_base + (old_cc as u64 + 2) * 4,
        WriteData::Zeros(new_entries * 4),
        "clear new FAT entries",
    );
    if !extra.is_empty() {
        let chain: Vec<u8> = extra
            .iter()
            .enumerate()
            .flat_map(|(i, _)| extra.get(i + 1).copied().unwrap_or(FAT_END_OF_CHAIN).to_le_bytes())
            .collect();
        tx.bytes(Stage::Commit, fat_base + extra[0] as u64 * 4, chain, "FAT chain of new bitmap clusters");
    }

    let last_old = *bm_chain.last().unwrap();
    let last_idx = bm_chain.len() - 1;
    tx.bytes(
        Stage::Commit,
        old.cluster_byte_offset(last_old),
        bm_bytes[last_idx * cs as usize..(last_idx + 1) * cs as usize].to_vec(),
        "last old allocation bitmap cluster",
    );
    if !extra.is_empty() {
        tx.bytes(Stage::Commit, fat_base + last_old as u64 * 4, extra[0].to_le_bytes().to_vec(), "link bitmap chain");
    }
    let bm_entry = entry_offset(old, &vol.root_clusters, vol.bitmap_alloc.entry_index);
    tx.bytes(
        Stage::Commit,
        bm_entry + 24,
        Bitmap::bytes_needed(new_cc).to_le_bytes().to_vec(),
        "allocation bitmap DataLength",
    );

    let pct = (bm.count_set() * 100 / new_cc as u64) as u8;
    push_boot_regions(&mut tx, vol, |b| {
        b.volume_length = plan.new_volume_length;
        b.cluster_count = new_cc;
        b.fat_length = plan.new_fat_length;
        b.percent_in_use = pct;
    })?;
    Ok(tx)
}
