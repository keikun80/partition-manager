//! Directory entries and entry sets.

use super::util::*;
use crate::error::corrupt;
use crate::{Error, Result};

pub const ENTRY_SIZE: usize = 32;

pub const ET_END: u8 = 0x00;
pub const ET_BITMAP: u8 = 0x81;
pub const ET_UPCASE: u8 = 0x82;
pub const ET_LABEL: u8 = 0x83;
pub const ET_FILE: u8 = 0x85;
pub const ET_STREAM: u8 = 0xC0;
pub const ET_NAME: u8 = 0xC1;

const IN_USE: u8 = 0x80;
const SECONDARY: u8 = 0x40;
const BENIGN: u8 = 0x20;

pub const ATTR_DIRECTORY: u16 = 0x10;
pub const ATTR_ARCHIVE: u16 = 0x20;

pub const FLAG_ALLOCATION_POSSIBLE: u8 = 0x1;
pub const FLAG_NO_FAT_CHAIN: u8 = 0x2;

/// Where the general flags byte of an allocation lives inside its entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagsAt {
    /// Bitmap / up-case entries: no flags, always a FAT chain.
    None,
    /// Generic primary template (byte 4).
    Primary,
    /// Generic secondary template (byte 1).
    Secondary,
}

/// A cluster allocation described by FirstCluster (byte 20) and DataLength (byte 24)
/// of one directory entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Allocation {
    /// Index of the 32-byte entry within the directory's byte stream.
    pub entry_index: usize,
    pub flags_at: FlagsAt,
    pub no_fat_chain: bool,
    pub first_cluster: u32,
    pub data_length: u64,
}

impl Allocation {
    fn from_entry(e: &[u8], entry_index: usize, flags_at: FlagsAt) -> Self {
        let flags = match flags_at {
            FlagsAt::None => 0,
            FlagsAt::Primary => e[4],
            FlagsAt::Secondary => e[1],
        };
        Self {
            entry_index,
            flags_at,
            no_fat_chain: flags & FLAG_NO_FAT_CHAIN != 0,
            first_cluster: le32(e, 20),
            data_length: le64(e, 24),
        }
    }
}

/// A primary entry with its secondary entries (a file/directory, or a benign
/// primary such as the volume GUID).
#[derive(Clone, Debug)]
pub struct EntrySet {
    pub index: usize,
    pub entry_type: u8,
    pub secondary_count: u8,
    pub stored_checksum: u16,
    pub computed_checksum: u16,
    pub attributes: u16,
    pub name: String,
    pub name_utf16: Vec<u16>,
    pub name_hash: u16,
    pub valid_data_length: u64,
    /// The stream extension's allocation (files and directories).
    pub stream: Option<Allocation>,
    /// Any other allocations in the set (vendor allocation entries, generic primaries).
    pub other_allocs: Vec<Allocation>,
}

impl EntrySet {
    pub fn is_file_entry(&self) -> bool {
        self.entry_type == ET_FILE
    }
    pub fn is_dir(&self) -> bool {
        self.is_file_entry() && self.attributes & ATTR_DIRECTORY != 0
    }
}

#[derive(Clone, Debug)]
pub enum DirItem {
    Bitmap { alloc: Allocation, flags: u8 },
    Upcase { alloc: Allocation, table_checksum: u32 },
    Label,
    Set(EntrySet),
}

pub fn entry_set_checksum(bytes: &[u8]) -> u16 {
    let mut sum: u16 = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        sum = sum.rotate_right(1).wrapping_add(b as u16);
    }
    sum
}

/// Parses a directory's byte stream up to the end-of-directory marker.
pub fn parse_directory(data: &[u8]) -> Result<Vec<DirItem>> {
    let count = data.len() / ENTRY_SIZE;
    let entry = |i: usize| &data[i * ENTRY_SIZE..(i + 1) * ENTRY_SIZE];
    let mut items = Vec::new();
    let mut i = 0;
    while i < count {
        let e = entry(i);
        let t = e[0];
        if t == ET_END {
            break;
        }
        if t & IN_USE == 0 {
            i += 1; // deleted / unused entry
            continue;
        }
        if t & SECONDARY != 0 {
            return corrupt(format!("secondary entry {t:#04x} at index {i} without a primary entry"));
        }
        match t {
            ET_BITMAP => {
                items.push(DirItem::Bitmap { alloc: Allocation::from_entry(e, i, FlagsAt::None), flags: e[1] });
                i += 1;
            }
            ET_UPCASE => {
                items.push(DirItem::Upcase {
                    alloc: Allocation::from_entry(e, i, FlagsAt::None),
                    table_checksum: le32(e, 4),
                });
                i += 1;
            }
            ET_LABEL => {
                items.push(DirItem::Label);
                i += 1;
            }
            _ if t == ET_FILE || t & BENIGN != 0 => {
                let set = parse_set(data, i, count)?;
                i += 1 + set.secondary_count as usize;
                items.push(DirItem::Set(set));
            }
            _ => {
                return Err(Error::Unsupported(format!("unknown critical primary entry {t:#04x} at index {i}")));
            }
        }
    }
    Ok(items)
}

fn parse_set(data: &[u8], i: usize, count: usize) -> Result<EntrySet> {
    let p = &data[i * ENTRY_SIZE..(i + 1) * ENTRY_SIZE];
    let t = p[0];
    let sc = p[1] as usize;
    if i + sc >= count {
        return corrupt(format!("entry set at index {i} runs past the end of the directory"));
    }
    let bytes = &data[i * ENTRY_SIZE..(i + 1 + sc) * ENTRY_SIZE];
    let mut set = EntrySet {
        index: i,
        entry_type: t,
        secondary_count: sc as u8,
        stored_checksum: le16(p, 2),
        computed_checksum: entry_set_checksum(bytes),
        attributes: if t == ET_FILE { le16(p, 4) } else { 0 },
        name: String::new(),
        name_utf16: Vec::new(),
        name_hash: 0,
        valid_data_length: 0,
        stream: None,
        other_allocs: Vec::new(),
    };
    if t != ET_FILE && p[4] & FLAG_ALLOCATION_POSSIBLE != 0 {
        set.other_allocs.push(Allocation::from_entry(p, i, FlagsAt::Primary));
    }
    let mut name_len = 0usize;
    for j in 1..=sc {
        let e = &bytes[j * ENTRY_SIZE..(j + 1) * ENTRY_SIZE];
        let st = e[0];
        if st & IN_USE == 0 || st & SECONDARY == 0 {
            return corrupt(format!("entry set at index {i}: entry {j} ({st:#04x}) is not an in-use secondary"));
        }
        if t == ET_FILE && j == 1 {
            if st != ET_STREAM {
                return corrupt(format!("file entry at index {i} is not followed by a stream extension"));
            }
            name_len = e[3] as usize;
            set.name_hash = le16(e, 4);
            set.valid_data_length = le64(e, 8);
            if e[1] & FLAG_ALLOCATION_POSSIBLE != 0 {
                set.stream = Some(Allocation::from_entry(e, i + j, FlagsAt::Secondary));
            } else {
                set.stream = Some(Allocation {
                    entry_index: i + j,
                    flags_at: FlagsAt::Secondary,
                    no_fat_chain: false,
                    first_cluster: 0,
                    data_length: 0,
                });
            }
            continue;
        }
        match st {
            ET_NAME if t == ET_FILE => {
                set.name_utf16.extend((0..15).map(|k| le16(e, 2 + k * 2)));
            }
            _ if st & BENIGN != 0 || st == ET_STREAM || st == ET_NAME => {
                if e[1] & FLAG_ALLOCATION_POSSIBLE != 0 {
                    set.other_allocs.push(Allocation::from_entry(e, i + j, FlagsAt::Secondary));
                }
            }
            _ => {
                return Err(Error::Unsupported(format!(
                    "unknown critical secondary entry {st:#04x} in set at index {i}"
                )));
            }
        }
    }
    if t == ET_FILE {
        if set.name_utf16.len() < name_len {
            return corrupt(format!("file entry at index {i}: name shorter than NameLength"));
        }
        set.name_utf16.truncate(name_len);
        set.name = String::from_utf16_lossy(&set.name_utf16);
    }
    Ok(set)
}
