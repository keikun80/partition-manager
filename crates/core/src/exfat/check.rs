//! Read-only consistency check.
//!
//! Errors are problems that make growing unsafe; warnings are tolerable
//! (e.g. lost clusters marked allocated but owned by nothing).

use super::boot::{BootRegion, FLAG_MEDIA_FAILURE, FLAG_VOLUME_DIRTY};
use super::dir::{Allocation, DirItem, parse_directory};
use super::fat::{FAT_END_OF_CHAIN, FAT_MEDIA_DESCRIPTOR};
use super::upcase::{name_hash, table_checksum};
use super::volume::Volume;
use crate::Result;
use crate::device::BlockDevice;

const MAX_MESSAGES: usize = 100;

#[derive(Clone, Debug, Default)]
pub struct CheckReport {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    /// Messages dropped after the first [`MAX_MESSAGES`] errors.
    pub suppressed_errors: u64,
    pub files: u64,
    pub dirs: u64,
    pub used_clusters: u64,
    pub lost_clusters: u64,
}

impl CheckReport {
    pub fn is_clean(&self) -> bool {
        self.errors.is_empty() && self.suppressed_errors == 0
    }
}

struct Ctx {
    report: CheckReport,
    seen: Vec<u64>,
    cluster_size: u64,
}

impl Ctx {
    fn err(&mut self, m: String) {
        if self.report.errors.len() < MAX_MESSAGES {
            self.report.errors.push(m);
        } else {
            self.report.suppressed_errors += 1;
        }
    }

    fn warn(&mut self, m: String) {
        self.report.warnings.push(m);
    }

    fn is_seen(&self, c: u32) -> bool {
        let i = (c - 2) as usize;
        self.seen[i / 64] >> (i % 64) & 1 == 1
    }

    /// Marks clusters as owned by `owner`; returns false if any was already owned.
    fn mark_all(&mut self, clusters: &[u32], owner: &str) -> bool {
        let mut fresh = true;
        for &c in clusters {
            if self.is_seen(c) {
                self.err(format!("{owner}: cluster {c} is cross-linked (already in use)"));
                fresh = false;
            } else {
                let i = (c - 2) as usize;
                self.seen[i / 64] |= 1 << (i % 64);
            }
        }
        fresh
    }

    /// Checks that the cluster count matches DataLength.
    fn check_len(&mut self, owner: &str, clusters: &[u32], a: &Allocation) -> bool {
        let n = a.data_length.div_ceil(self.cluster_size);
        if clusters.len() as u64 != n {
            self.err(format!(
                "{owner}: {} clusters allocated, DataLength {} needs {n}",
                clusters.len(),
                a.data_length
            ));
            return false;
        }
        true
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") }
}

pub fn check<D: BlockDevice>(vol: &mut Volume<D>) -> Result<CheckReport> {
    let boot = vol.boot().clone();
    let cc = boot.cluster_count;
    let mut cx = Ctx {
        report: CheckReport::default(),
        seen: vec![0; (cc as usize).div_ceil(64)],
        cluster_size: boot.cluster_size(),
    };

    // Boot regions.
    match BootRegion::read_backup(&mut vol.dev, Some(boot.bytes_per_sector_shift)) {
        Ok(b) if !b.checksum_ok() => cx.err("backup boot region checksum mismatch".into()),
        Ok(b) if !b.same_content(&vol.boot_region) => cx.err("backup boot region differs from the main one".into()),
        Ok(_) => {}
        Err(e) => cx.err(format!("backup boot region unreadable: {e}")),
    }
    if boot.volume_flags & FLAG_VOLUME_DIRTY != 0 {
        cx.warn("volume is marked dirty (not cleanly unmounted)".into());
    }
    if boot.volume_flags & FLAG_MEDIA_FAILURE != 0 {
        cx.warn("volume is marked as having media failures".into());
    }
    if boot.number_of_fats != 1 {
        cx.warn("volume has 2 FATs (TexFAT)".into());
    }
    if vol.fat.get(0) != FAT_MEDIA_DESCRIPTOR {
        cx.warn(format!("FAT[0] is {:#010x}, expected {FAT_MEDIA_DESCRIPTOR:#010x}", vol.fat.get(0)));
    }
    if vol.fat.get(1) != FAT_END_OF_CHAIN {
        cx.warn(format!("FAT[1] is {:#010x}, expected {FAT_END_OF_CHAIN:#010x}", vol.fat.get(1)));
    }

    // System allocations in the root directory.
    for (owner, alloc) in [("allocation bitmap", vol.bitmap_alloc.clone()), ("up-case table", vol.upcase_alloc.clone())] {
        match vol.allocation_clusters(&alloc) {
            Ok(cl) => {
                cx.check_len(owner, &cl, &alloc);
                cx.mark_all(&cl, owner);
            }
            Err(e) => cx.err(format!("{owner}: {e}")),
        }
    }
    let upa = vol.upcase_alloc.clone();
    let up_bytes = vol.read_allocation(&upa)?;
    if table_checksum(&up_bytes) != vol.upcase_checksum {
        cx.err("up-case table checksum mismatch".into());
    }
    let root = vol.root_clusters.clone();
    cx.mark_all(&root, "root directory");

    // Directory tree.
    let mut stack = vec![("/".to_string(), root, true)];
    while let Some((path, clusters, is_root)) = stack.pop() {
        cx.report.dirs += 1;
        let data = vol.read_clusters(&clusters)?;
        let items = match parse_directory(&data) {
            Ok(items) => items,
            Err(e) => {
                cx.err(format!("{path}: {e}"));
                continue;
            }
        };
        for item in items {
            let set = match item {
                DirItem::Bitmap { .. } | DirItem::Upcase { .. } | DirItem::Label => {
                    if !is_root {
                        cx.err(format!("{path}: system entry outside the root directory"));
                    }
                    continue;
                }
                DirItem::Set(set) => set,
            };
            let full = join(&path, &set.name);
            if set.stored_checksum != set.computed_checksum {
                cx.err(format!(
                    "{full}: entry set checksum {:#06x}, computed {:#06x}",
                    set.stored_checksum, set.computed_checksum
                ));
            }
            for a in &set.other_allocs {
                let owner = format!("{full} (entry {:#x})", a.entry_index);
                match vol.allocation_clusters(a) {
                    Ok(cl) => {
                        cx.check_len(&owner, &cl, a);
                        cx.mark_all(&cl, &owner);
                    }
                    Err(e) => cx.err(format!("{owner}: {e}")),
                }
            }
            if !set.is_file_entry() {
                continue;
            }
            let Some(stream) = set.stream.clone() else { continue };
            if name_hash(&set.name_utf16, &vol.upcase) != set.name_hash {
                cx.err(format!("{full}: name hash mismatch"));
            }
            if set.valid_data_length > stream.data_length {
                cx.err(format!("{full}: ValidDataLength exceeds DataLength"));
            }
            let clusters = match vol.allocation_clusters(&stream) {
                Ok(c) => c,
                Err(e) => {
                    cx.err(format!("{full}: {e}"));
                    continue;
                }
            };
            let len_ok = cx.check_len(&full, &clusters, &stream);
            let fresh = cx.mark_all(&clusters, &full);
            if set.is_dir() {
                if stream.data_length == 0 {
                    cx.err(format!("{full}: directory has no clusters"));
                } else if len_ok && fresh {
                    stack.push((full, clusters, false));
                }
            } else {
                cx.report.files += 1;
            }
        }
    }

    // Bitmap vs. actual ownership.
    let mut unallocated = 0u64;
    for c in 2..cc + 2 {
        let used = cx.is_seen(c);
        let marked = vol.bitmap.is_set(c);
        if used {
            cx.report.used_clusters += 1;
        }
        if used && !marked {
            unallocated += 1;
            if unallocated <= 10 {
                cx.err(format!("cluster {c} is in use but free in the allocation bitmap"));
            }
        } else if !used && marked {
            cx.report.lost_clusters += 1;
        }
    }
    if unallocated > 10 {
        cx.err(format!("{unallocated} clusters in total are in use but free in the bitmap"));
    }
    if cx.report.lost_clusters > 0 {
        cx.warn(format!("{} lost clusters (allocated in the bitmap, owned by nothing)", cx.report.lost_clusters));
    }
    if boot.percent_in_use != 0xFF && cc > 0 {
        let pct = (vol.bitmap.count_set() * 100 / cc as u64) as i64;
        if (pct - boot.percent_in_use as i64).abs() > 1 {
            cx.warn(format!("PercentInUse is {}, actual {pct}", boot.percent_in_use));
        }
    }
    Ok(cx.report)
}
