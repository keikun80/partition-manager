//! Disk and partition inventory (Windows).

use anyhow::Result;
use exfat_core::device::BlockDevice;
use exfat_win::disk::PhysicalDisk;
use exfat_win::layout::Style;

#[derive(Clone, Debug)]
pub struct PartEntry {
    pub number: u32,
    pub start: u64,
    pub length: u64,
    /// "exFAT", "NTFS", "FAT32", ... or "-" when unknown.
    pub fs: &'static str,
    pub type_label: String,
    /// Bytes of unallocated space directly after the partition.
    pub free_after: u64,
    pub mount_points: Vec<String>,
    pub logical: bool,
}

impl PartEntry {
    pub fn end(&self) -> u64 {
        self.start + self.length
    }

    /// Whether `extend` can be attempted (exFAT, not a logical drive, space after it).
    pub fn growable(&self) -> bool {
        self.fs == "exFAT" && !self.logical && self.free_after > 0
    }
}

#[derive(Clone, Debug)]
pub struct DiskEntry {
    pub number: u32,
    pub size: u64,
    pub sector_size: u32,
    pub style: &'static str,
    pub partitions: Vec<PartEntry>,
}

/// File system name from a volume's first sector.
pub fn fs_name(s: &[u8]) -> &'static str {
    match () {
        _ if &s[3..11] == b"EXFAT   " => "exFAT",
        _ if &s[3..11] == b"EXFATGRW" => "exFAT (interrupted)",
        _ if &s[3..11] == b"NTFS    " => "NTFS",
        _ if &s[3..7] == b"ReFS" => "ReFS",
        _ if &s[82..87] == b"FAT32" => "FAT32",
        _ if &s[54..59] == b"FAT16" || &s[54..59] == b"FAT12" => "FAT",
        _ => "-",
    }
}

/// All physical disks with their partitions. Needs administrator rights.
pub fn list_disks() -> Result<Vec<DiskEntry>> {
    let volumes = exfat_win::volume::list_volumes().unwrap_or_default();
    let mut out = Vec::new();
    for n in 0..64 {
        let mut disk = match PhysicalDisk::open(n, false) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let layout = disk.layout()?;
        let style = match layout.style() {
            Style::Mbr => "MBR",
            Style::Gpt => "GPT",
            Style::Raw => "RAW",
        };
        let mut partitions = Vec::new();
        for p in layout.partitions() {
            let mut s = [0u8; 512];
            let fs = if disk.read_at(p.start, &mut s).is_ok() { fs_name(&s) } else { "?" };
            let free_after = layout.free_end(&p, disk.size, disk.sector_size as u64) - p.end();
            let mount_points = volumes
                .iter()
                .find(|v| v.extents.iter().any(|e| e.disk == n && e.start == p.start))
                .map(|v| v.mount_points.clone())
                .unwrap_or_default();
            partitions.push(PartEntry {
                number: p.number,
                start: p.start,
                length: p.length,
                fs,
                type_label: p.type_label(),
                free_after,
                mount_points,
                logical: layout.is_logical(&p),
            });
        }
        partitions.sort_by_key(|p| p.start);
        out.push(DiskEntry { number: n, size: disk.size, sector_size: disk.sector_size, style, partitions });
    }
    Ok(out)
}
