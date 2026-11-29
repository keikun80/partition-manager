//! Partition table as returned by `IOCTL_DISK_GET_DRIVE_LAYOUT_EX`.
//!
//! The buffer is kept as raw bytes and patched in place:
//! ```text
//! DRIVE_LAYOUT_INFORMATION_EX (48-byte header)
//!   +0  u32 PartitionStyle (0 MBR, 1 GPT, 2 RAW)
//!   +4  u32 PartitionCount
//!   +8  MBR: u32 Signature, u32 CheckSum
//!       GPT: GUID DiskId, i64 StartingUsableOffset (+24), i64 UsableLength (+32), u32 MaxPartitionCount
//!   +48 PARTITION_INFORMATION_EX[PartitionCount] (144 bytes each)
//!         +0 u32 PartitionStyle, +8 i64 StartingOffset, +16 i64 PartitionLength,
//!         +24 u32 PartitionNumber, +28 u8 RewritePartition, +29 u8 IsServicePartition,
//!         +32 MBR: u8 PartitionType, u8 BootIndicator, u8 RecognizedPartition, u32 HiddenSectors (+36), GUID
//!             GPT: GUID PartitionType, GUID PartitionId, u64 Attributes (+64), u16 Name[36] (+72)
//! ```

pub const HEADER_SIZE: usize = 48;
pub const ENTRY_SIZE: usize = 144;

/// GPT "Microsoft basic data" partition type, in on-disk (mixed-endian) byte order.
pub const GPT_BASIC_DATA: [u8; 16] =
    [0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7];

const MBR_CONTAINER_TYPES: [u8; 3] = [0x05, 0x0F, 0x85];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Mbr,
    Gpt,
    Raw,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartKind {
    Mbr { ptype: u8 },
    Gpt { type_guid: [u8; 16], name: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    /// Index of the entry in the layout buffer.
    pub index: usize,
    /// Windows partition number (as in `\Device\HarddiskN\PartitionM`); 0 for containers.
    pub number: u32,
    /// Bytes.
    pub start: u64,
    /// Bytes.
    pub length: u64,
    pub kind: PartKind,
}

impl Partition {
    pub fn end(&self) -> u64 {
        self.start + self.length
    }

    pub fn is_mbr_container(&self) -> bool {
        matches!(self.kind, PartKind::Mbr { ptype } if MBR_CONTAINER_TYPES.contains(&ptype))
    }

    pub fn type_label(&self) -> String {
        match &self.kind {
            PartKind::Mbr { ptype } => format!("MBR 0x{ptype:02X}"),
            PartKind::Gpt { type_guid, .. } if *type_guid == GPT_BASIC_DATA => "GPT basic data".into(),
            PartKind::Gpt { type_guid, .. } => {
                let g = type_guid;
                format!(
                    "GPT {:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{}",
                    g[3], g[2], g[1], g[0], g[5], g[4], g[7], g[6], g[8], g[9],
                    g[10..].iter().map(|b| format!("{b:02X}")).collect::<String>()
                )
            }
        }
    }
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

#[derive(Clone, Debug)]
pub struct DriveLayout {
    pub raw: Vec<u8>,
}

impl DriveLayout {
    pub fn from_bytes(raw: Vec<u8>) -> Result<Self, String> {
        if raw.len() < HEADER_SIZE {
            return Err("drive layout buffer too short".into());
        }
        let count = u32_at(&raw, 4) as usize;
        if raw.len() < HEADER_SIZE + count * ENTRY_SIZE {
            return Err(format!("drive layout buffer too short for {count} partitions"));
        }
        let l = Self { raw };
        if l.style_code() > 2 {
            return Err(format!("unknown partition style {}", l.style_code()));
        }
        Ok(l)
    }

    fn style_code(&self) -> u32 {
        u32_at(&self.raw, 0)
    }

    pub fn style(&self) -> Style {
        match self.style_code() {
            0 => Style::Mbr,
            1 => Style::Gpt,
            _ => Style::Raw,
        }
    }

    pub fn count(&self) -> usize {
        u32_at(&self.raw, 4) as usize
    }

    /// Byte size of the structure to pass back to `IOCTL_DISK_SET_DRIVE_LAYOUT_EX`.
    pub fn byte_len(&self) -> usize {
        HEADER_SIZE + self.count() * ENTRY_SIZE
    }

    fn entry(&self, i: usize) -> &[u8] {
        &self.raw[HEADER_SIZE + i * ENTRY_SIZE..HEADER_SIZE + (i + 1) * ENTRY_SIZE]
    }

    fn entry_mut(&mut self, i: usize) -> &mut [u8] {
        &mut self.raw[HEADER_SIZE + i * ENTRY_SIZE..HEADER_SIZE + (i + 1) * ENTRY_SIZE]
    }

    /// `[start, end)` of the GPT usable area.
    pub fn gpt_usable(&self) -> Option<(u64, u64)> {
        (self.style() == Style::Gpt).then(|| {
            let start = u64_at(&self.raw, 24);
            (start, start + u64_at(&self.raw, 32))
        })
    }

    /// All non-empty entries, including MBR extended containers.
    pub fn entries(&self) -> Vec<Partition> {
        (0..self.count())
            .filter_map(|i| {
                let e = self.entry(i);
                let length = u64_at(e, 16);
                if length == 0 {
                    return None;
                }
                let kind = if u32_at(e, 0) == 1 {
                    let name: Vec<u16> = (0..36).map(|k| u16::from_le_bytes([e[72 + k * 2], e[73 + k * 2]])).collect();
                    let end = name.iter().position(|&c| c == 0).unwrap_or(36);
                    PartKind::Gpt {
                        type_guid: e[32..48].try_into().unwrap(),
                        name: String::from_utf16_lossy(&name[..end]),
                    }
                } else {
                    PartKind::Mbr { ptype: e[32] }
                };
                Some(Partition { index: i, number: u32_at(e, 24), start: u64_at(e, 8), length, kind })
            })
            .collect()
    }

    /// Real partitions (no MBR containers).
    pub fn partitions(&self) -> Vec<Partition> {
        self.entries().into_iter().filter(|p| !p.is_mbr_container()).collect()
    }

    pub fn find(&self, number: u32) -> Option<Partition> {
        self.partitions().into_iter().find(|p| p.number == number && number != 0)
    }

    /// True for MBR logical drives (inside an extended partition).
    pub fn is_logical(&self, p: &Partition) -> bool {
        self.style() == Style::Mbr
            && self.entries().iter().any(|c| c.is_mbr_container() && c.start <= p.start && p.start < c.end())
    }

    /// End (exclusive, bytes) of the unallocated space directly after `p`.
    /// Equals `p.end()` when there is none.
    pub fn free_end(&self, p: &Partition, disk_size: u64, sector_size: u64) -> u64 {
        let mut limit = match self.gpt_usable() {
            Some((_, end)) => end,
            None => disk_size,
        };
        for e in self.entries() {
            if e.index != p.index && e.start >= p.end() {
                limit = limit.min(e.start);
            }
        }
        if self.style() == Style::Mbr {
            // MBR stores the sector count in 32 bits.
            limit = limit.min(p.start + u32::MAX as u64 * sector_size);
        }
        (limit / sector_size * sector_size).max(p.end())
    }

    /// Changes an entry's length and marks it for rewriting.
    pub fn set_length(&mut self, index: usize, length: u64) {
        let e = self.entry_mut(index);
        e[16..24].copy_from_slice(&length.to_le_bytes());
        e[28] = 1;
    }
}

#[cfg(windows)]
pub(crate) fn read_layout(h: &crate::handle::Handle) -> std::io::Result<DriveLayout> {
    use windows_sys::Win32::System::Ioctl::IOCTL_DISK_GET_DRIVE_LAYOUT_EX;
    let raw = crate::handle::ioctl_grow(h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, HEADER_SIZE + ENTRY_SIZE * 16)?;
    DriveLayout::from_bytes(raw).map_err(std::io::Error::other)
}

#[cfg(windows)]
pub(crate) fn write_layout(h: &crate::handle::Handle, l: &DriveLayout) -> std::io::Result<()> {
    use windows_sys::Win32::System::Ioctl::IOCTL_DISK_SET_DRIVE_LAYOUT_EX;
    crate::handle::ioctl(h, IOCTL_DISK_SET_DRIVE_LAYOUT_EX, &l.raw[..l.byte_len()], &mut []).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn layout(style: u32, parts: &[(u64, u64, u32, u8)]) -> DriveLayout {
        let mut raw = vec![0u8; HEADER_SIZE + parts.len() * ENTRY_SIZE];
        raw[0..4].copy_from_slice(&style.to_le_bytes());
        raw[4..8].copy_from_slice(&(parts.len() as u32).to_le_bytes());
        if style == 1 {
            raw[24..32].copy_from_slice(&(17408u64).to_le_bytes());
            raw[32..40].copy_from_slice(&(1000 * MIB - 17408 - 16896).to_le_bytes());
        }
        for (i, &(start, len, num, ptype)) in parts.iter().enumerate() {
            let e = &mut raw[HEADER_SIZE + i * ENTRY_SIZE..][..ENTRY_SIZE];
            e[0..4].copy_from_slice(&style.to_le_bytes());
            e[8..16].copy_from_slice(&start.to_le_bytes());
            e[16..24].copy_from_slice(&len.to_le_bytes());
            e[24..28].copy_from_slice(&num.to_le_bytes());
            if style == 1 {
                e[32..48].copy_from_slice(&GPT_BASIC_DATA);
                for (k, c) in "Data".encode_utf16().enumerate() {
                    e[72 + k * 2..74 + k * 2].copy_from_slice(&c.to_le_bytes());
                }
            } else {
                e[32] = ptype;
            }
        }
        DriveLayout::from_bytes(raw).unwrap()
    }

    #[test]
    fn gpt_free_space_until_next_partition_or_usable_end() {
        let l = layout(1, &[(MIB, 100 * MIB, 1, 0), (300 * MIB, 100 * MIB, 2, 0)]);
        assert_eq!(l.style(), Style::Gpt);
        let p1 = l.find(1).unwrap();
        assert_eq!(p1.kind, PartKind::Gpt { type_guid: GPT_BASIC_DATA, name: "Data".into() });
        assert_eq!(l.free_end(&p1, 1000 * MIB, 512), 300 * MIB);
        let p2 = l.find(2).unwrap();
        let (_, usable_end) = l.gpt_usable().unwrap();
        assert_eq!(l.free_end(&p2, 1000 * MIB, 512), usable_end / 512 * 512);
        assert!(l.free_end(&p2, 1000 * MIB, 512) < 1000 * MIB);
    }

    #[test]
    fn no_free_space_returns_partition_end() {
        let l = layout(1, &[(MIB, 100 * MIB, 1, 0), (101 * MIB, 100 * MIB, 2, 0)]);
        let p1 = l.find(1).unwrap();
        assert_eq!(l.free_end(&p1, 1000 * MIB, 512), p1.end());
    }

    #[test]
    fn mbr_with_empty_slots_and_logical_drives() {
        // Primary 1, empty slot, extended container holding logical 2.
        let l = layout(0, &[(MIB, 50 * MIB, 1, 0x07), (0, 0, 0, 0), (200 * MIB, 300 * MIB, 0, 0x0F), (201 * MIB, 100 * MIB, 2, 0x07)]);
        assert_eq!(l.partitions().len(), 2);
        let p1 = l.find(1).unwrap();
        let p2 = l.find(2).unwrap();
        assert!(!l.is_logical(&p1));
        assert!(l.is_logical(&p2));
        // Free space after p1 ends at the extended container.
        assert_eq!(l.free_end(&p1, 1000 * MIB, 512), 200 * MIB);
    }

    #[test]
    fn mbr_32bit_sector_count_limit() {
        let l = layout(0, &[(MIB, 100 * MIB, 1, 0x07)]);
        let p = l.find(1).unwrap();
        let huge = 4u64 << 40;
        assert_eq!(l.free_end(&p, huge, 512), MIB + u32::MAX as u64 * 512);
    }

    #[test]
    fn set_length_patches_entry() {
        let mut l = layout(1, &[(MIB, 100 * MIB, 1, 0)]);
        l.set_length(0, 500 * MIB);
        let p = l.find(1).unwrap();
        assert_eq!(p.length, 500 * MIB);
        assert_eq!(l.raw[HEADER_SIZE + 28], 1);
        assert_eq!(l.byte_len(), HEADER_SIZE + ENTRY_SIZE);
    }
}
