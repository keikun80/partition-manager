//! Ordered write lists.

use crate::Result;
use crate::device::BlockDevice;

const ZERO_CHUNK: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Writes to areas the current file system does not use. A crash during
    /// this stage leaves the old volume intact.
    Prepare,
    /// Writes to live metadata. Must be journaled to survive a crash.
    Commit,
}

#[derive(Clone, Debug)]
pub enum WriteData {
    Bytes(Vec<u8>),
    Zeros(u64),
    /// Copy `len` bytes from another place on the same device.
    Copy { src: u64, len: u64 },
}

impl WriteData {
    pub fn len(&self) -> u64 {
        match self {
            WriteData::Bytes(b) => b.len() as u64,
            WriteData::Zeros(n) => *n,
            WriteData::Copy { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug)]
pub struct PendingWrite {
    /// Byte offset from the start of the volume.
    pub offset: u64,
    pub data: WriteData,
    pub stage: Stage,
    /// Human-readable purpose, for logs and dry runs.
    pub what: String,
}

#[derive(Clone, Debug, Default)]
pub struct Transaction {
    pub writes: Vec<PendingWrite>,
}

impl Transaction {
    pub fn push(&mut self, stage: Stage, offset: u64, data: WriteData, what: impl Into<String>) {
        if !data.is_empty() {
            self.writes.push(PendingWrite { offset, data, stage, what: what.into() });
        }
    }

    pub fn bytes(&mut self, stage: Stage, offset: u64, data: Vec<u8>, what: impl Into<String>) {
        self.push(stage, offset, WriteData::Bytes(data), what);
    }

    pub fn total_bytes(&self, stage: Stage) -> u64 {
        self.writes.iter().filter(|w| w.stage == stage).map(|w| w.data.len()).sum()
    }
}

/// Applies the writes in order. `before` runs before each write (with the
/// device, so it can save the original data); returning an error stops there.
/// The device is flushed after the prepare stage and at the end.
pub fn apply<D, F>(dev: &mut D, tx: &Transaction, mut before: F) -> Result<()>
where
    D: BlockDevice + ?Sized,
    F: FnMut(&mut D, usize, &PendingWrite) -> Result<()>,
{
    let mut prev = Stage::Prepare;
    for (i, w) in tx.writes.iter().enumerate() {
        if prev == Stage::Prepare && w.stage == Stage::Commit {
            dev.flush()?;
        }
        prev = w.stage;
        before(dev, i, w)?;
        match &w.data {
            WriteData::Bytes(b) => dev.write_at(w.offset, b)?,
            WriteData::Zeros(n) => {
                let zeros = vec![0u8; ZERO_CHUNK.min(*n as usize)];
                let mut done = 0u64;
                while done < *n {
                    let k = (*n - done).min(ZERO_CHUNK as u64) as usize;
                    dev.write_at(w.offset + done, &zeros[..k])?;
                    done += k as u64;
                }
            }
            WriteData::Copy { src, len } => {
                let mut buf = vec![0u8; ZERO_CHUNK.min(*len as usize)];
                let mut done = 0u64;
                while done < *len {
                    let k = (*len - done).min(ZERO_CHUNK as u64) as usize;
                    dev.read_at(src + done, &mut buf[..k])?;
                    dev.write_at(w.offset + done, &buf[..k])?;
                    done += k as u64;
                }
            }
        }
    }
    dev.flush()?;
    Ok(())
}
