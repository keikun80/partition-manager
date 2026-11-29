//! OS-independent exFAT logic: parsing, consistency checking and (later) growing.
//!
//! All I/O goes through [`device::BlockDevice`], so everything here can be
//! tested against in-memory or file-backed images.

pub mod device;
pub mod error;
pub mod exfat;
pub mod grow;
pub mod journal;
pub mod mkfs;

pub use error::{Error, Result};
