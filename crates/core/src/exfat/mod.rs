//! exFAT on-disk structures (Microsoft exFAT specification).

pub mod bitmap;
pub mod boot;
pub mod check;
pub mod dir;
pub mod fat;
pub mod upcase;
pub(crate) mod util;
pub mod volume;

pub use check::{CheckReport, check};
pub use volume::Volume;
