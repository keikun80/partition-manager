//! Workflows shared by the partition-manager CLI and GUI: resolving a target,
//! previewing, extending (with journal, progress events and the partition
//! update) and recovering. Nothing here prints; progress is reported through
//! [`ops::Event`]s and failures through errors.

#[cfg(windows)]
pub mod disks;
pub mod format;
pub mod ops;
pub mod target;
