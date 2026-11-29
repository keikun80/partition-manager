//! Resolving `--image` / `--disk --part` into a device window over the volume.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Args;
use exfat_core::device::{BlockDevice, FileDevice, SubDevice};

#[derive(Args, Clone)]
pub struct Target {
    /// Image file containing an exFAT volume
    #[arg(long, conflicts_with_all = ["disk", "part"])]
    pub image: Option<PathBuf>,
    /// Byte offset of the volume inside the image (e.g. a partition start)
    #[arg(long, default_value_t = 0)]
    pub offset: u64,
    /// Physical disk number (see `list`)
    #[arg(long, requires = "part")]
    pub disk: Option<u32>,
    /// Partition number on that disk (see `list`)
    #[arg(long, requires = "disk")]
    pub part: Option<u32>,
}

impl Target {
    pub fn describe(&self) -> String {
        match (&self.image, self.disk, self.part) {
            (Some(i), _, _) => format!("--image {} --offset {}", i.display(), self.offset),
            (None, Some(d), Some(p)) => format!("--disk {d} --part {p}"),
            _ => "?".into(),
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

pub struct OpenOptions {
    pub writable: bool,
    pub lock: bool,
    pub force_dismount: bool,
    pub window: Window,
}

pub fn open(t: &Target, o: &OpenOptions) -> Result<Opened> {
    if let Some(image) = &t.image {
        let f = FileDevice::open(image, o.writable).with_context(|| format!("opening {}", image.display()))?;
        let len = f.len().checked_sub(t.offset).context("offset beyond end of image")?;
        let boxed: Box<dyn BlockDevice> = Box::new(f);
        return Ok(Opened {
            dev: SubDevice::new(boxed, t.offset, len)?,
            offset: t.offset,
            label: format!("image {}", image.display()),
            #[cfg(windows)]
            disk: None,
        });
    }
    let (Some(d), Some(p)) = (t.disk, t.part) else {
        bail!("specify --image <file> or --disk <n> --part <m>");
    };
    open_disk(d, p, o)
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
    /// Current partition length for disk targets.
    pub fn partition_len(&self) -> Option<u64> {
        #[cfg(windows)]
        if let Some(d) = &self.disk {
            return Some(d.part.length);
        }
        None
    }

    /// Warns when reading a mounted volume through the raw disk.
    pub fn note_if_mounted(&self) {
        #[cfg(windows)]
        if let Some(d) = &self.disk
            && d.lock.is_none()
            && d.volume.is_some()
        {
            println!("note: the volume is mounted; raw reads may miss changes Windows has not flushed yet\n");
        }
    }

    /// Before growing the file system: makes the partition at least `bytes` long.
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

    /// The disks the journal must not be on.
    #[cfg(windows)]
    pub fn check_journal_location(&self, journal: &std::path::Path) -> Result<()> {
        let Some(d) = &self.disk else { return Ok(()) };
        let dir = journal.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
        let disks = exfat_win::volume::disks_of_path(dir)
            .with_context(|| format!("finding the disk of {}", dir.display()))?;
        if disks.contains(&d.number) {
            bail!("the journal must be on a different disk than disk {}", d.number);
        }
        Ok(())
    }

    #[cfg(not(windows))]
    pub fn check_journal_location(&self, _journal: &std::path::Path) -> Result<()> {
        Ok(())
    }

    /// Re-reads the partition table so Windows picks up the new volume size.
    pub fn finish(self) -> Result<()> {
        #[cfg(windows)]
        if let Some(d) = self.disk {
            drop(self.dev);
            exfat_win::disk::PhysicalDisk::open(d.number, true)?.update_properties()?;
            drop(d.lock); // unlock; Windows remounts on next access
        }
        Ok(())
    }
}
