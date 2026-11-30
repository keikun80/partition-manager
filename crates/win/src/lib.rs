//! Windows-specific disk access for partition-manager.
//!
//! - [`disk::PhysicalDisk`]: `\\.\PhysicalDriveN` as a [`exfat_core::device::BlockDevice`]
//!   (sector-aligned unbuffered I/O, read-modify-write for unaligned access)
//! - [`layout`]: reading and changing the partition table through
//!   `IOCTL_DISK_GET/SET_DRIVE_LAYOUT_EX` (the OS keeps GPT backups and CRCs right)
//! - [`volume`]: mapping volumes to partitions, locking and dismounting
//!
//! The partition-table parsing in [`layout`] is plain byte manipulation and
//! is compiled (and unit tested) on every platform.

pub mod layout;

#[cfg(windows)]
pub mod disk;
#[cfg(windows)]
pub mod elevation;
#[cfg(windows)]
mod handle;
#[cfg(windows)]
pub mod volume;
