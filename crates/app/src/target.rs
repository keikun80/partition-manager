//! Resolving a target (image file or disk partition) into a device window
//! over the volume, plus the partition-table and lock handling around it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use exfat_core::device::{BlockDevice, FileDevice, SubDevice};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetSpec {
    /// An image file; `offset` is the volume's byte offset inside it.
    Image { path: PathBuf, offset: u64 },
    /// Partition `part` (Windows partition number) of physical disk `disk`.
    Disk { disk: u32, part: u32 },
}

impl TargetSpec {
    /// The CLI arguments selecting this target.
    pub fn cli_args(&self) -> String {
        match self {
            TargetSpec::Image { path, offset } => format!("--image {} --offset {offset}", path.display()),
            TargetSpec::Disk { disk, part } => format!("--disk {disk} --part {part}"),
        }
    }

    /// Inverse of [`cli_args`](Self::cli_args).
    pub fn parse_cli_args(s: &str) -> Option<Self> {
        let s = s.trim();
        if let Some(rest) = s.strip_prefix("--image ") {
            let (path, offset) = rest.rsplit_once(" --offset ")?;
            return Some(TargetSpec::Image { path: PathBuf::from(path), offset: offset.trim().parse().ok()? });
        }
        let mut it = s.split_whitespace();
        match (it.next(), it.next(), it.next(), it.next(), it.next()) {
            (Some("--disk"), Some(d), Some("--part"), Some(p), None) => {
                Some(TargetSpec::Disk { disk: d.parse().ok()?, part: p.parse().ok()? })
            }
            _ => None,
        }
    }
}

pub type Dev = SubDevice<Box<dyn BlockDevice>>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Window {
    /// The partition itself.
    Partition,
    /// From the partition start to the end of the free space after it.
    ToFreeEnd,
}

pub struct OpenOptions {
    pub writable: bool,
    pub lock: bool,
    pub force_dismount: bool,
    pub window: Window,
}

impl OpenOptions {
    pub const READ_ONLY: OpenOptions =
        OpenOptions { writable: false, lock: false, force_dismount: false, window: Window::Partition };
}

pub struct Opened {
    pub dev: Dev,
    /// Byte offset of the volume on the underlying image/disk.
    pub offset: u64,
    pub label: String,
    #[cfg(windows)]
    pub disk: Option<DiskTarget>,
}

#[cfg(windows)]
pub struct DiskTarget {
    pub number: u32,
    pub part: exfat_win::layout::Partition,
    pub free_end: u64,
    pub volume: Option<exfat_win::volume::VolumeInfo>,
    /// Held while the volume must stay dismounted.
    pub lock: Option<exfat_win::volume::VolumeLock>,
}

pub fn open(t: &TargetSpec, o: &OpenOptions) -> Result<Opened> {
    match t {
        TargetSpec::Image { path, offset } => {
            let f = FileDevice::open(path, o.writable).with_context(|| format!("opening {}", path.display()))?;
            let len = f.len().checked_sub(*offset).context("offset beyond end of image")?;
            let boxed: Box<dyn BlockDevice> = Box::new(f);
            Ok(Opened {
                dev: SubDevice::new(boxed, *offset, len)?,
                offset: *offset,
                label: format!("image {}", path.display()),
                #[cfg(windows)]
                disk: None,
            })
        }
        TargetSpec::Disk { disk, part } => open_disk(*disk, *part, o),
    }
}

#[cfg(not(windows))]
fn open_disk(_: u32, _: u32, _: &OpenOptions) -> Result<Opened> {
    bail!("disk targets are only supported on Windows")
}

#[cfg(windows)]
fn open_disk(number: u32, part_no: u32, o: &OpenOptions) -> Result<Opened> {
    use exfat_win::disk::PhysicalDisk;
    use exfat_win::volume::{VolumeLock, volume_for_partition};

    let probe = PhysicalDisk::open(number, false)?;
    let layout = probe.layout()?;
    let part = layout
        .find(part_no)
        .with_context(|| format!("disk {number} has no partition {part_no}"))?;
    if layout.is_logical(&part) {
        bail!("partition {part_no} is an MBR logical drive; growing logical drives is not supported");
    }
    let free_end = layout.free_end(&part, probe.size, probe.sector_size as u64);
    drop(probe);

    let volume = volume_for_partition(number, part.start)?;
    let mut label = format!("disk {number} partition {part_no}");
    if let Some(v) = &volume
        && !v.mount_points.is_empty()
    {
        label += &format!(" ({})", v.mount_points.join(", "));
    }
    let lock = match (&volume, o.lock) {
        (Some(v), true) => Some(VolumeLock::acquire(&v.name, o.force_dismount)?),
        _ => None,
    };
    // Open the data handle after dismounting, so nothing is cached.
    let disk = PhysicalDisk::open(number, o.writable)?;
    let len = match o.window {
        Window::Partition => part.length,
        Window::ToFreeEnd => free_end - part.start,
    };
    let boxed: Box<dyn BlockDevice> = Box::new(disk);
    Ok(Opened {
        dev: SubDevice::new(boxed, part.start, len)?,
        offset: part.start,
        label,
        disk: Some(DiskTarget { number, part, free_end, volume, lock }),
    })
}

impl Opened {
    /// True when reading a mounted (unlocked) volume through the raw disk,
    /// where reads may miss changes Windows has not flushed yet.
    pub fn is_mounted_unlocked(&self) -> bool {
        #[cfg(windows)]
        if let Some(d) = &self.disk {
            return d.lock.is_none() && d.volume.is_some();
        }
        false
    }

    /// Current partition length for disk targets.
    pub fn partition_len(&self) -> Option<u64> {
        #[cfg(windows)]
        if let Some(d) = &self.disk {
            return Some(d.part.length);
        }
        None
    }

    /// Makes the partition at least `bytes` long. Returns whether it changed.
    #[cfg(windows)]
    pub fn ensure_partition_len(&mut self, bytes: u64) -> Result<bool> {
        use exfat_win::disk::PhysicalDisk;
        let Some(d) = &mut self.disk else { return Ok(false) };
        if bytes <= d.part.length {
            return Ok(false);
        }
        if d.part.start + bytes > d.free_end {
            bail!("the new size does not fit the free space after the partition");
        }
        let ctl = PhysicalDisk::open(d.number, true)?;
        let mut layout = ctl.layout()?;
        let cur = layout.find(d.part.number).context("partition disappeared")?;
        if cur.start != d.part.start || cur.length != d.part.length {
            bail!("the partition table changed while running");
        }
        let new_len = bytes.div_ceil(ctl.sector_size as u64) * ctl.sector_size as u64;
        layout.set_length(cur.index, new_len);
        ctl.set_layout(&layout).context("updating the partition table")?;
        let after = ctl.layout()?.find(d.part.number).context("partition disappeared after update")?;
        if after.length != new_len {
            bail!("the partition table update did not take effect (length {})", after.length);
        }
        d.part.length = new_len;
        Ok(true)
    }

    #[cfg(not(windows))]
    pub fn ensure_partition_len(&mut self, _bytes: u64) -> Result<bool> {
        Ok(false)
    }

    /// Refuses a journal on the same disk as the target.
    #[cfg(windows)]
    pub fn check_journal_location(&self, journal: &Path) -> Result<()> {
        let Some(d) = &self.disk else { return Ok(()) };
        let dir = parent_dir(journal);
        let disks = exfat_win::volume::disks_of_path(dir)
            .with_context(|| format!("finding the disk of {}", dir.display()))?;
        if disks.contains(&d.number) {
            bail!("the journal must be on a different disk than disk {}", d.number);
        }
        Ok(())
    }

    #[cfg(not(windows))]
    pub fn check_journal_location(&self, _journal: &Path) -> Result<()> {
        Ok(())
    }

    /// Re-reads the partition table and releases the lock; Windows remounts
    /// the volume on next access.
    pub fn finish(self) -> Result<()> {
        #[cfg(windows)]
        if let Some(d) = self.disk {
            drop(self.dev);
            exfat_win::disk::PhysicalDisk::open(d.number, true)?.update_properties()?;
            drop(d.lock);
        }
        Ok(())
    }
}

pub(crate) fn parent_dir(p: &Path) -> &Path {
    p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_args_round_trip() {
        for t in [
            TargetSpec::Disk { disk: 3, part: 2 },
            TargetSpec::Image { path: PathBuf::from(r"C:\some dir\a b.img"), offset: 1048576 },
        ] {
            assert_eq!(TargetSpec::parse_cli_args(&t.cli_args()), Some(t));
        }
        assert_eq!(TargetSpec::parse_cli_args("--disk x --part 1"), None);
    }
}
