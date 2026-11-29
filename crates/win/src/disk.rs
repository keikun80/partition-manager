//! `\\.\PhysicalDriveN` as a block device.

use std::io;

use exfat_core::device::BlockDevice;
use windows_sys::Win32::Storage::FileSystem::{FILE_BEGIN, FlushFileBuffers, ReadFile, SetFilePointerEx, WriteFile};
use windows_sys::Win32::System::Ioctl::{IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_DISK_UPDATE_PROPERTIES};

use crate::handle::{Access, Handle, ioctl, open_device};
use crate::layout::DriveLayout;

const ALIGN: usize = 4096;
const MAX_IO: usize = 8 << 20;

/// A heap buffer aligned for unbuffered I/O.
struct AlignedBuf {
    store: Vec<u8>,
    off: usize,
    len: usize,
}

impl AlignedBuf {
    fn new(len: usize) -> Self {
        let store = vec![0u8; len + ALIGN];
        let off = store.as_ptr().align_offset(ALIGN);
        Self { store, off, len }
    }
    fn as_mut(&mut self) -> &mut [u8] {
        &mut self.store[self.off..self.off + self.len]
    }
}

pub struct PhysicalDisk {
    handle: Handle,
    pub number: u32,
    pub sector_size: u32,
    pub size: u64,
    writable: bool,
}

pub fn disk_path(number: u32) -> String {
    format!(r"\\.\PhysicalDrive{number}")
}

impl PhysicalDisk {
    pub fn open(number: u32, writable: bool) -> io::Result<Self> {
        let access = if writable { Access::ReadWrite } else { Access::Read };
        let handle = open_device(&disk_path(number), access, true).map_err(|e| {
            if e.kind() == io::ErrorKind::PermissionDenied {
                io::Error::new(e.kind(), format!("{e} (run as administrator)"))
            } else {
                e
            }
        })?;
        // DISK_GEOMETRY_EX: DISK_GEOMETRY (24 bytes, BytesPerSector at 20), DiskSize at 24.
        let mut g = [0u8; 256];
        ioctl(&handle, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut g)?;
        let sector_size = u32::from_le_bytes(g[20..24].try_into().unwrap());
        let size = u64::from_le_bytes(g[24..32].try_into().unwrap());
        if !sector_size.is_power_of_two() || !(512..=4096).contains(&sector_size) {
            return Err(io::Error::other(format!("unexpected sector size {sector_size}")));
        }
        Ok(Self { handle, number, sector_size, size, writable })
    }

    pub fn handle(&self) -> &Handle {
        &self.handle
    }

    pub fn layout(&self) -> io::Result<DriveLayout> {
        crate::layout::read_layout(&self.handle)
    }

    pub fn set_layout(&self, layout: &DriveLayout) -> io::Result<()> {
        crate::layout::write_layout(&self.handle, layout)?;
        self.update_properties()
    }

    /// Asks the partition manager to re-read the partition table.
    pub fn update_properties(&self) -> io::Result<()> {
        ioctl(&self.handle, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut []).map(|_| ())
    }

    fn seek(&self, pos: u64) -> io::Result<()> {
        if unsafe { SetFilePointerEx(self.handle.0, pos as i64, std::ptr::null_mut(), FILE_BEGIN) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Aligned read of whole sectors.
    fn read_aligned(&self, pos: u64, buf: &mut [u8]) -> io::Result<()> {
        self.seek(pos)?;
        let mut done = 0u32;
        if unsafe { ReadFile(self.handle.0, buf.as_mut_ptr(), buf.len() as u32, &mut done, std::ptr::null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if done as usize != buf.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("short read at {pos}")));
        }
        Ok(())
    }

    fn write_aligned(&self, pos: u64, buf: &[u8]) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "disk opened read-only"));
        }
        self.seek(pos)?;
        let mut done = 0u32;
        if unsafe { WriteFile(self.handle.0, buf.as_ptr(), buf.len() as u32, &mut done, std::ptr::null_mut()) } == 0 {
            let e = io::Error::last_os_error();
            return Err(io::Error::new(e.kind(), format!("write at {pos}: {e}")));
        }
        if done as usize != buf.len() {
            return Err(io::Error::other(format!("short write at {pos}")));
        }
        Ok(())
    }

    fn bounds(&self, offset: u64, n: usize) -> io::Result<()> {
        if offset.checked_add(n as u64).is_none_or(|e| e > self.size) {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "access beyond end of disk"));
        }
        Ok(())
    }
}

impl BlockDevice for PhysicalDisk {
    fn len(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.bounds(offset, buf.len())?;
        let ss = self.sector_size as u64;
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let start = pos / ss * ss;
            let want = (buf.len() - done).min(MAX_IO);
            let end = (pos + want as u64).div_ceil(ss) * ss;
            let mut a = AlignedBuf::new((end - start) as usize);
            self.read_aligned(start, a.as_mut())?;
            let skip = (pos - start) as usize;
            buf[done..done + want].copy_from_slice(&a.as_mut()[skip..skip + want]);
            done += want;
        }
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.bounds(offset, buf.len())?;
        let ss = self.sector_size as u64;
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let start = pos / ss * ss;
            let want = (buf.len() - done).min(MAX_IO);
            let end = (pos + want as u64).div_ceil(ss) * ss;
            let mut a = AlignedBuf::new((end - start) as usize);
            let skip = (pos - start) as usize;
            if skip != 0 || (pos + want as u64) != end {
                // Partial sectors: read-modify-write.
                self.read_aligned(start, a.as_mut())?;
            }
            a.as_mut()[skip..skip + want].copy_from_slice(&buf[done..done + want]);
            self.write_aligned(start, a.as_mut())?;
            done += want;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.writable && unsafe { FlushFileBuffers(self.handle.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
