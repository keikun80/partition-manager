//! Main and backup boot regions (sectors 0..12 and 12..24).

use super::util::*;
use crate::device::BlockDevice;
use crate::error::corrupt;
use crate::{Error, Result};

pub const BOOT_REGION_SECTORS: usize = 12;
pub const FLAG_ACTIVE_FAT: u16 = 0x1;
pub const FLAG_VOLUME_DIRTY: u16 = 0x2;
pub const FLAG_MEDIA_FAILURE: u16 = 0x4;
/// Largest ClusterCount the specification allows.
pub const MAX_CLUSTER_COUNT: u32 = 0xFFFF_FFF5;

const JUMP: [u8; 3] = [0xEB, 0x76, 0x90];
const FS_NAME: &[u8; 8] = b"EXFAT   ";
/// FileSystemName while an partition-manager commit is in progress. It makes the OS
/// treat the volume as unformatted (RAW), so nothing mounts and writes to a
/// half-updated volume before `recover` runs.
pub const IN_PROGRESS_NAME: &[u8; 8] = b"EXFATGRW";
/// Bytes of sector 0 excluded from the boot checksum (VolumeFlags, PercentInUse).
const CHECKSUM_SKIP: [usize; 3] = [106, 107, 112];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootSector {
    pub partition_offset: u64,
    /// In sectors.
    pub volume_length: u64,
    /// In sectors, from the start of the volume.
    pub fat_offset: u32,
    /// In sectors.
    pub fat_length: u32,
    /// In sectors, from the start of the volume.
    pub cluster_heap_offset: u32,
    pub cluster_count: u32,
    pub first_cluster_of_root: u32,
    pub volume_serial: u32,
    pub fs_revision: u16,
    pub volume_flags: u16,
    pub bytes_per_sector_shift: u8,
    pub sectors_per_cluster_shift: u8,
    pub number_of_fats: u8,
    pub drive_select: u8,
    pub percent_in_use: u8,
}

impl BootSector {
    pub fn parse(s: &[u8]) -> Result<Self> {
        let not = |m: &str| Err(Error::NotExfat(m.into()));
        if s.len() < 512 {
            return not("boot sector too short");
        }
        if s[0..3] != JUMP {
            return not("bad jump instruction");
        }
        if &s[3..11] == IN_PROGRESS_NAME {
            return Err(Error::Precondition(
                "an partition-manager operation on this volume was interrupted; \
                 run `partition-manager recover` with its journal (do not format the volume)"
                    .into(),
            ));
        }
        if &s[3..11] != FS_NAME {
            return not("file system name is not \"EXFAT   \"");
        }
        if s[11..64].iter().any(|&b| b != 0) {
            return not("MustBeZero field is not zero");
        }
        if s[510] != 0x55 || s[511] != 0xAA {
            return not("missing boot signature 0xAA55");
        }
        Ok(Self {
            partition_offset: le64(s, 64),
            volume_length: le64(s, 72),
            fat_offset: le32(s, 80),
            fat_length: le32(s, 84),
            cluster_heap_offset: le32(s, 88),
            cluster_count: le32(s, 92),
            first_cluster_of_root: le32(s, 96),
            volume_serial: le32(s, 100),
            fs_revision: le16(s, 104),
            volume_flags: le16(s, 106),
            bytes_per_sector_shift: s[108],
            sectors_per_cluster_shift: s[109],
            number_of_fats: s[110],
            drive_select: s[111],
            percent_in_use: s[112],
        })
    }

    /// Writes all fields (plus jump, name and signature) into a 512+ byte sector,
    /// leaving the boot code untouched.
    pub fn encode_into(&self, s: &mut [u8]) {
        s[0..3].copy_from_slice(&JUMP);
        s[3..11].copy_from_slice(FS_NAME);
        s[11..64].fill(0);
        put64(s, 64, self.partition_offset);
        put64(s, 72, self.volume_length);
        put32(s, 80, self.fat_offset);
        put32(s, 84, self.fat_length);
        put32(s, 88, self.cluster_heap_offset);
        put32(s, 92, self.cluster_count);
        put32(s, 96, self.first_cluster_of_root);
        put32(s, 100, self.volume_serial);
        put16(s, 104, self.fs_revision);
        put16(s, 106, self.volume_flags);
        s[108] = self.bytes_per_sector_shift;
        s[109] = self.sectors_per_cluster_shift;
        s[110] = self.number_of_fats;
        s[111] = self.drive_select;
        s[112] = self.percent_in_use;
        s[510] = 0x55;
        s[511] = 0xAA;
    }

    /// Checks the relationships between fields required by the specification.
    pub fn validate(&self) -> Result<()> {
        if !(9..=12).contains(&self.bytes_per_sector_shift) {
            return corrupt(format!("BytesPerSectorShift {} out of range", self.bytes_per_sector_shift));
        }
        if self.sectors_per_cluster_shift as u32 > 25 - self.bytes_per_sector_shift as u32 {
            return corrupt(format!("SectorsPerClusterShift {} out of range", self.sectors_per_cluster_shift));
        }
        if self.number_of_fats != 1 && self.number_of_fats != 2 {
            return corrupt(format!("NumberOfFats {} invalid", self.number_of_fats));
        }
        if self.fs_revision >> 8 != 1 {
            return Err(Error::Unsupported(format!(
                "file system revision {}.{:02}",
                self.fs_revision >> 8,
                self.fs_revision & 0xFF
            )));
        }
        if self.fat_offset < 24 {
            return corrupt(format!("FatOffset {} overlaps the boot regions", self.fat_offset));
        }
        let fat_end = self.fat_offset as u64 + self.fat_length as u64 * self.number_of_fats as u64;
        if fat_end > self.cluster_heap_offset as u64 {
            return corrupt("FAT region overlaps the cluster heap");
        }
        if self.cluster_heap_offset as u64 > self.volume_length {
            return corrupt("ClusterHeapOffset beyond VolumeLength");
        }
        let max_cc = (self.volume_length - self.cluster_heap_offset as u64) >> self.sectors_per_cluster_shift;
        if self.cluster_count > MAX_CLUSTER_COUNT || self.cluster_count as u64 > max_cc {
            return corrupt(format!("ClusterCount {} does not fit the volume", self.cluster_count));
        }
        if (self.fat_length as u64) < self.fat_sectors_needed(self.cluster_count) {
            return corrupt("FatLength too small for ClusterCount");
        }
        if !self.is_valid_cluster(self.first_cluster_of_root) {
            return corrupt(format!("FirstClusterOfRootDirectory {} invalid", self.first_cluster_of_root));
        }
        Ok(())
    }

    pub fn bytes_per_sector(&self) -> u64 {
        1 << self.bytes_per_sector_shift
    }

    pub fn sectors_per_cluster(&self) -> u64 {
        1 << self.sectors_per_cluster_shift
    }

    pub fn cluster_size(&self) -> u64 {
        1 << (self.bytes_per_sector_shift + self.sectors_per_cluster_shift)
    }

    pub fn volume_bytes(&self) -> u64 {
        self.volume_length << self.bytes_per_sector_shift
    }

    /// FAT sectors needed to describe `cluster_count` clusters (plus the 2 reserved entries).
    pub fn fat_sectors_needed(&self, cluster_count: u32) -> u64 {
        ((cluster_count as u64 + 2) * 4).div_ceil(self.bytes_per_sector())
    }

    pub fn is_valid_cluster(&self, c: u32) -> bool {
        c >= 2 && c as u64 <= self.cluster_count as u64 + 1
    }

    /// Byte offset (from the volume start) of the first byte of cluster `c`.
    pub fn cluster_byte_offset(&self, c: u32) -> u64 {
        ((self.cluster_heap_offset as u64) << self.bytes_per_sector_shift)
            + ((c as u64 - 2) << (self.bytes_per_sector_shift + self.sectors_per_cluster_shift))
    }

    /// Byte offset of FAT number `index` (0 or 1).
    pub fn fat_byte_offset(&self, index: u8) -> u64 {
        (self.fat_offset as u64 + index as u64 * self.fat_length as u64) << self.bytes_per_sector_shift
    }

    /// Index of the FAT in use (only meaningful for TexFAT with 2 FATs).
    pub fn active_fat(&self) -> u8 {
        if self.number_of_fats == 2 && self.volume_flags & FLAG_ACTIVE_FAT != 0 { 1 } else { 0 }
    }
}

/// Boot checksum over the first 11 sectors of a boot region.
pub fn boot_checksum(region: &[u8], bytes_per_sector: usize) -> u32 {
    let mut sum: u32 = 0;
    for (i, &b) in region[..bytes_per_sector * 11].iter().enumerate() {
        if CHECKSUM_SKIP.contains(&i) {
            continue;
        }
        sum = sum.rotate_right(1).wrapping_add(b as u32);
    }
    sum
}

/// One boot region: 12 sectors of raw bytes plus the parsed boot sector.
#[derive(Clone, Debug)]
pub struct BootRegion {
    pub raw: Vec<u8>,
    pub boot: BootSector,
}

impl BootRegion {
    pub fn bytes_per_sector(&self) -> usize {
        1 << self.boot.bytes_per_sector_shift
    }

    pub fn read_main<D: BlockDevice + ?Sized>(dev: &mut D) -> Result<Self> {
        Self::read_at(dev, 0, None)
    }

    /// Reads the backup region. Its position depends on the sector size, so if
    /// `shift` is unknown every legal sector size is tried.
    pub fn read_backup<D: BlockDevice + ?Sized>(dev: &mut D, shift: Option<u8>) -> Result<Self> {
        let shifts: Vec<u8> = match shift {
            Some(s) => vec![s],
            None => (9..=12).collect(),
        };
        let mut last = Error::NotExfat("no backup boot region found".into());
        for s in shifts {
            match Self::read_at(dev, (BOOT_REGION_SECTORS as u64) << s, Some(s)) {
                Ok(r) => return Ok(r),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn read_at<D: BlockDevice + ?Sized>(dev: &mut D, base: u64, shift: Option<u8>) -> Result<Self> {
        let mut s0 = [0u8; 512];
        dev.read_at(base, &mut s0)?;
        let boot = BootSector::parse(&s0)?;
        if let Some(s) = shift
            && s != boot.bytes_per_sector_shift
        {
            return Err(Error::NotExfat("sector size does not match region position".into()));
        }
        if !(9..=12).contains(&boot.bytes_per_sector_shift) {
            return corrupt("BytesPerSectorShift out of range");
        }
        let mut raw = vec![0u8; BOOT_REGION_SECTORS << boot.bytes_per_sector_shift];
        dev.read_at(base, &mut raw)?;
        Ok(Self { raw, boot })
    }

    pub fn computed_checksum(&self) -> u32 {
        boot_checksum(&self.raw, self.bytes_per_sector())
    }

    /// True when every u32 of the checksum sector (sector 11) matches.
    pub fn checksum_ok(&self) -> bool {
        let bps = self.bytes_per_sector();
        let sum = self.computed_checksum();
        self.raw[11 * bps..12 * bps].as_chunks::<4>().0.iter().all(|c| u32::from_le_bytes(*c) == sum)
    }

    /// Re-encodes `boot` into the raw bytes and rewrites the checksum sector.
    pub fn sync(&mut self) {
        let bps = self.bytes_per_sector();
        self.boot.encode_into(&mut self.raw[..bps]);
        let sum = self.computed_checksum();
        for c in self.raw[11 * bps..12 * bps].as_chunks_mut::<4>().0 {
            c.copy_from_slice(&sum.to_le_bytes());
        }
    }

    /// Compares two regions, ignoring the bytes the checksum also ignores.
    pub fn same_content(&self, other: &BootRegion) -> bool {
        self.raw.len() == other.raw.len()
            && self
                .raw
                .iter()
                .zip(&other.raw)
                .enumerate()
                .all(|(i, (a, b))| a == b || CHECKSUM_SKIP.contains(&i))
    }
}
