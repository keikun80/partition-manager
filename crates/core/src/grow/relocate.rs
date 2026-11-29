//! Growing with FAT relocation.
//!
//! The cluster heap start moves back by `k` clusters, which frees sectors for
//! a larger FAT. A cluster's number is derived from its position, so every
//! cluster that stays put is renumbered `c -> c - k`; the in-use clusters
//! among the first `k` (now part of the FAT region) are moved into the newly
//! added space. All references are rewritten: FAT chains, every directory
//! entry's FirstCluster, the bitmap/up-case entries and the root cluster.
//!
//! Contiguous ("NoFatChain") allocations that touch the moved area lose their
//! contiguity, so they are converted into FAT chains.

use super::exec::{push_begin_commit, push_boot_regions};
use super::plan::GrowPlan;
use super::tx::{Stage, Transaction, WriteData};
use crate::device::BlockDevice;
use crate::exfat::Volume;
use crate::exfat::bitmap::Bitmap;
use crate::exfat::boot::BootSector;
use crate::exfat::dir::{Allocation, DirItem, ENTRY_SIZE, FLAG_NO_FAT_CHAIN, FlagsAt, entry_set_checksum, parse_directory};
use crate::exfat::fat::{FAT_BAD_CLUSTER, FAT_END_OF_CHAIN, FAT_MEDIA_DESCRIPTOR};
use crate::exfat::util::{put16, put32, put64};
use crate::{Error, Result};

struct Dir {
    /// Old cluster numbers, in order.
    clusters: Vec<u32>,
    data: Vec<u8>,
}

/// Reads every directory (root first) with its full cluster contents.
fn collect_dirs<D: BlockDevice>(vol: &mut Volume<D>) -> Result<Vec<Dir>> {
    let cs = vol.cluster_size();
    let mut out = Vec::new();
    let mut stack = vec![vol.root_clusters.clone()];
    while let Some(clusters) = stack.pop() {
        let data = vol.read_clusters(&clusters)?;
        for item in parse_directory(&data)? {
            if let DirItem::Set(s) = item
                && s.is_dir()
            {
                let a = s.stream.unwrap();
                let mut cl = vol.allocation_clusters(&a)?;
                cl.truncate(a.data_length.div_ceil(cs) as usize);
                stack.push(cl);
            }
        }
        out.push(Dir { clusters, data });
    }
    Ok(out)
}

struct Owned {
    clusters: Vec<u32>,
    /// Written as a FAT chain in the new FAT.
    chained: bool,
    /// Directory contents are rewritten rather than copied.
    is_dir: bool,
}

/// Groups `(target, value)` pairs with consecutive targets into runs.
fn runs(pairs: &[(u64, u64)], unit: u64) -> Vec<(u64, u64, u64)> {
    let mut out: Vec<(u64, u64, u64)> = Vec::new(); // (target, source, len)
    for &(t, s) in pairs {
        match out.last_mut() {
            Some((lt, ls, len)) if *lt + *len == t && *ls + *len == s => *len += unit,
            _ => out.push((t, s, unit)),
        }
    }
    out
}

pub(super) fn relocate<D: BlockDevice>(vol: &mut Volume<D>, plan: &GrowPlan, k: u32) -> Result<Transaction> {
    let old = plan.old.clone();
    let cs = old.cluster_size();
    let c0 = old.cluster_count;
    let c1 = plan.new_cluster_count;
    let mut nb: BootSector = old.clone();
    nb.volume_length = plan.new_volume_length;
    nb.cluster_heap_offset = plan.new_cluster_heap_offset;
    nb.cluster_count = c1;
    nb.fat_length = plan.new_fat_length;
    let is_low = |c: u32| c < k + 2;

    // --- Ownership ---
    let dirs = collect_dirs(vol)?;
    let parsed: Vec<Vec<DirItem>> = dirs.iter().map(|d| parse_directory(&d.data)).collect::<Result<_>>()?;
    let clusters_of = |vol: &Volume<D>, a: &Allocation| -> Result<Vec<u32>> {
        let mut cl = vol.allocation_clusters(a)?;
        cl.truncate(a.data_length.div_ceil(cs) as usize);
        Ok(cl)
    };
    let converts = |a: &Allocation| a.no_fat_chain && a.data_length > 0 && is_low(a.first_cluster);

    let mut owned = vec![Owned { clusters: vol.root_clusters.clone(), chained: true, is_dir: true }];
    owned.push(Owned { clusters: clusters_of(vol, &vol.upcase_alloc)?, chained: true, is_dir: false });
    for items in &parsed {
        for item in items {
            let DirItem::Set(s) = item else { continue };
            for a in s.stream.iter().chain(&s.other_allocs) {
                if a.data_length == 0 {
                    continue;
                }
                owned.push(Owned {
                    clusters: clusters_of(vol, a)?,
                    chained: !a.no_fat_chain || converts(a),
                    is_dir: s.is_dir() && Some(a) == s.stream.as_ref(),
                });
            }
        }
    }

    // --- New cluster assignment ---
    // The new space (in new numbering) starts right after the shifted old clusters.
    let mut next_free = c0 - k + 2;
    let mut take = |n: u64| -> Result<Vec<u32>> {
        let v: Vec<u32> = (next_free..next_free + n as u32).collect();
        next_free += n as u32;
        if next_free as u64 > c1 as u64 + 2 {
            return Err(Error::Precondition("not enough new space for the moved clusters".into()));
        }
        Ok(v)
    };
    let bm_new = take(plan.bitmap_clusters_new)?;
    let mut low: Vec<u32> = owned.iter().flat_map(|o| o.clusters.iter().copied().filter(|&c| is_low(c))).collect();
    low.sort_unstable();
    low.dedup();
    let targets = take(low.len() as u64)?;
    let mut moved = vec![0u32; k as usize];
    for (&c, &t) in low.iter().zip(&targets) {
        moved[(c - 2) as usize] = t;
    }
    let map = |c: u32| -> u32 { if is_low(c) { moved[(c - 2) as usize] } else { c - k } };

    // --- New FAT and bitmap ---
    let mut fat = vec![0u32; c1 as usize + 2];
    fat[0] = FAT_MEDIA_DESCRIPTOR;
    fat[1] = FAT_END_OF_CHAIN;
    let mut bm = Bitmap::new_empty(c1);
    fn link(fat: &mut [u32], chain: &[u32]) {
        for w in chain.windows(2) {
            fat[w[0] as usize] = w[1];
        }
        if let Some(&last) = chain.last() {
            fat[last as usize] = FAT_END_OF_CHAIN;
        }
    }
    for o in &owned {
        let new: Vec<u32> = o.clusters.iter().map(|&c| map(c)).collect();
        for &c in &new {
            bm.set(c, true);
        }
        if o.chained {
            link(&mut fat, &new);
        }
    }
    for &c in &bm_new {
        bm.set(c, true);
    }
    link(&mut fat, &bm_new);
    // Keep bad-cluster marks of clusters that stay in the heap.
    for c in k + 2..c0 + 2 {
        if vol.fat.get(c) == FAT_BAD_CLUSTER && !bm.is_set(c - k) {
            fat[(c - k) as usize] = FAT_BAD_CLUSTER;
            bm.set(c - k, vol.bitmap.is_set(c));
        }
    }

    // --- Rewritten directories ---
    let mut new_dirs = Vec::with_capacity(dirs.len());
    for (d, items) in dirs.iter().zip(&parsed) {
        let mut data = d.data.clone();
        for item in items {
            match item {
                DirItem::Bitmap { alloc, .. } => {
                    let e = &mut data[alloc.entry_index * ENTRY_SIZE..][..ENTRY_SIZE];
                    put32(e, 20, bm_new[0]);
                    put64(e, 24, Bitmap::bytes_needed(c1));
                }
                DirItem::Upcase { alloc, .. } => {
                    let e = &mut data[alloc.entry_index * ENTRY_SIZE..][..ENTRY_SIZE];
                    put32(e, 20, map(alloc.first_cluster));
                }
                DirItem::Label => {}
                DirItem::Set(s) => {
                    for a in s.stream.iter().chain(&s.other_allocs) {
                        if a.data_length == 0 {
                            continue;
                        }
                        let e = &mut data[a.entry_index * ENTRY_SIZE..][..ENTRY_SIZE];
                        put32(e, 20, map(a.first_cluster));
                        if converts(a) {
                            match a.flags_at {
                                FlagsAt::Primary => e[4] &= !FLAG_NO_FAT_CHAIN,
                                FlagsAt::Secondary => e[1] &= !FLAG_NO_FAT_CHAIN,
                                FlagsAt::None => {}
                            }
                        }
                    }
                    let start = s.index * ENTRY_SIZE;
                    let end = start + (1 + s.secondary_count as usize) * ENTRY_SIZE;
                    let sum = entry_set_checksum(&data[start..end]);
                    put16(&mut data, start + 2, sum);
                }
            }
        }
        new_dirs.push(data);
    }

    // --- Transaction ---
    let mut tx = Transaction::default();
    let ucs = cs as usize;

    // Prepare: copy moved file data, write moved directory clusters and the
    // new bitmap. All targets lie past the old volume's last cluster.
    let dir_clusters: std::collections::HashSet<u32> =
        owned.iter().filter(|o| o.is_dir).flat_map(|o| o.clusters.iter().copied()).collect();
    let copies: Vec<(u64, u64)> = low
        .iter()
        .filter(|c| !dir_clusters.contains(c))
        .map(|&c| (nb.cluster_byte_offset(map(c)), old.cluster_byte_offset(c)))
        .collect();
    for (t, s, len) in runs(&copies, cs) {
        tx.push(Stage::Prepare, t, WriteData::Copy { src: s, len }, "move file data");
    }
    let mut dir_writes: Vec<(Stage, u64, Vec<u8>)> = Vec::new();
    for (d, data) in dirs.iter().zip(&new_dirs) {
        for (i, &c) in d.clusters.iter().enumerate() {
            let stage = if is_low(c) { Stage::Prepare } else { Stage::Commit };
            let off = nb.cluster_byte_offset(map(c));
            let chunk = &data[i * ucs..(i + 1) * ucs];
            match dir_writes.last_mut() {
                Some((st, o, buf)) if *st == stage && *o + buf.len() as u64 == off => buf.extend_from_slice(chunk),
                _ => dir_writes.push((stage, off, chunk.to_vec())),
            }
        }
    }
    for (_, off, buf) in dir_writes.iter().filter(|w| w.0 == Stage::Prepare) {
        tx.bytes(Stage::Prepare, *off, buf.clone(), "moved directory");
    }
    let mut bm_bytes = bm.bytes.clone();
    bm_bytes.resize(bm_new.len() * ucs, 0);
    tx.bytes(Stage::Prepare, nb.cluster_byte_offset(bm_new[0]), bm_bytes, "new allocation bitmap");

    // Commit: live metadata.
    push_begin_commit(&mut tx, &old);
    for (_, off, buf) in dir_writes.into_iter().filter(|w| w.0 == Stage::Commit) {
        tx.bytes(Stage::Commit, off, buf, "rewrite directory");
    }
    let mut fat_bytes: Vec<u8> = fat.iter().flat_map(|e| e.to_le_bytes()).collect();
    fat_bytes.resize((nb.fat_length as u64 * nb.bytes_per_sector()) as usize, 0);
    tx.bytes(Stage::Commit, old.fat_byte_offset(0), fat_bytes, "new FAT (over the old FAT and moved clusters)");

    let pct = (bm.count_set() * 100 / c1 as u64) as u8;
    let root = map(old.first_cluster_of_root);
    push_boot_regions(&mut tx, vol, |b| {
        b.volume_length = nb.volume_length;
        b.cluster_heap_offset = nb.cluster_heap_offset;
        b.cluster_count = c1;
        b.fat_length = nb.fat_length;
        b.first_cluster_of_root = root;
        b.percent_in_use = pct;
    })?;
    Ok(tx)
}
