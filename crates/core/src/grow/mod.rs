//! Growing an exFAT volume into space after its current end.
//!
//! 1. [`plan`] validates the volume and computes the new geometry.
//! 2. [`build_transaction`] turns the plan into an ordered list of writes.
//! 3. [`tx::apply`] performs them, calling a hook before each write
//!    (used for undo journaling and crash-injection tests).

mod exec;
mod plan;
mod relocate;
pub mod tx;

pub use exec::build_transaction;
pub use plan::{GrowKind, GrowPlan, plan};
pub use tx::{PendingWrite, Stage, Transaction, WriteData};

use crate::Result;
use crate::device::BlockDevice;
use crate::exfat::Volume;
use crate::journal::Journal;

/// Applies a transaction, saving the original data of every commit-stage
/// write to `journal` first, and marks the journal complete at the end.
pub fn apply_journaled<D: BlockDevice + ?Sized>(dev: &mut D, t: &Transaction, journal: &mut Journal) -> Result<()> {
    tx::apply(dev, t, |d, _, w| {
        if w.stage == Stage::Commit { journal.record(d, w.offset, w.data.len()) } else { Ok(()) }
    })?;
    journal.finish()
}

/// Plans, builds and applies a grow without journaling, then reopens the volume.
/// `target_sectors` defaults to the whole device.
pub fn grow<D: BlockDevice>(mut vol: Volume<D>, target_sectors: Option<u64>) -> Result<Volume<D>> {
    let p = plan(&mut vol, target_sectors)?;
    let t = build_transaction(&mut vol, &p)?;
    let mut dev = vol.into_device();
    tx::apply(&mut dev, &t, |_, _, _| Ok(()))?;
    Volume::open(dev)
}
