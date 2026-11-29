//! Volumes: enumeration, mapping to disk extents, locking and dismounting.

use std::io;
use std::time::Duration;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{
    FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    GetVolumePathNamesForVolumeNameW,
};
use windows_sys::Win32::System::Ioctl::{FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, FSCTL_UNLOCK_VOLUME};

/// CTL_CODE(IOCTL_VOLUME_BASE 'V', 0, METHOD_BUFFERED, FILE_ANY_ACCESS)
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;

use crate::handle::{Access, Handle, ioctl, ioctl_grow, open_device, wide};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extent {
    pub disk: u32,
    pub start: u64,
    pub length: u64,
}

#[derive(Clone, Debug)]
pub struct VolumeInfo {
    /// `\\?\Volume{GUID}\`
    pub name: String,
    /// Drive letters / mount folders, e.g. `E:\`.
    pub mount_points: Vec<String>,
    pub extents: Vec<Extent>,
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// The volume name without its trailing backslash, which opens the volume device.
fn device_path(name: &str) -> &str {
    name.trim_end_matches('\\')
}

fn extents(name: &str) -> io::Result<Vec<Extent>> {
    let h = open_device(device_path(name), Access::Query, false)?;
    // VOLUME_DISK_EXTENTS: u32 count, pad, then {u32 disk, pad, i64 start, i64 length}.
    let b = ioctl_grow(&h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, 8 + 24 * 4)?;
    let n = u32::from_le_bytes(b[0..4].try_into().unwrap()) as usize;
    Ok((0..n)
        .filter_map(|i| {
            let e = b.get(8 + i * 24..8 + (i + 1) * 24)?;
            Some(Extent {
                disk: u32::from_le_bytes(e[0..4].try_into().unwrap()),
                start: u64::from_le_bytes(e[8..16].try_into().unwrap()),
                length: u64::from_le_bytes(e[16..24].try_into().unwrap()),
            })
        })
        .collect())
}

fn mount_points(name: &str) -> Vec<String> {
    let w = wide(name);
    let mut buf = vec![0u16; 1024];
    let mut needed = 0u32;
    let ok = unsafe { GetVolumePathNamesForVolumeNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, &mut needed) };
    if ok == 0 {
        return Vec::new();
    }
    buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

pub fn list_volumes() -> io::Result<Vec<VolumeInfo>> {
    let mut buf = [0u16; 260];
    let h = unsafe { FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32) };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut out = Vec::new();
    loop {
        let name = from_wide(&buf);
        out.push(VolumeInfo {
            extents: extents(&name).unwrap_or_default(),
            mount_points: mount_points(&name),
            name,
        });
        if unsafe { FindNextVolumeW(h, buf.as_mut_ptr(), buf.len() as u32) } == 0 {
            break;
        }
    }
    unsafe { FindVolumeClose(h) };
    Ok(out)
}

/// The volume whose extent starts at `start` on `disk`.
pub fn volume_for_partition(disk: u32, start: u64) -> io::Result<Option<VolumeInfo>> {
    Ok(list_volumes()?.into_iter().find(|v| v.extents.iter().any(|e| e.disk == disk && e.start == start)))
}

/// Physical disks holding the volume that contains `path` (which may not exist yet).
pub fn disks_of_path(path: &std::path::Path) -> io::Result<Vec<u32>> {
    let abs = std::path::absolute(path)?;
    let w = wide(&abs.to_string_lossy());
    let mut mp = [0u16; 1024];
    if unsafe { GetVolumePathNameW(w.as_ptr(), mp.as_mut_ptr(), mp.len() as u32) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut vol = [0u16; 128];
    if unsafe { GetVolumeNameForVolumeMountPointW(mp.as_ptr(), vol.as_mut_ptr(), vol.len() as u32) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(extents(&from_wide(&vol))?.into_iter().map(|e| e.disk).collect())
}

/// An exclusive lock on a dismounted volume, released (and the volume
/// remounted by Windows on next access) on drop.
pub struct VolumeLock {
    handle: Handle,
    pub name: String,
}

impl VolumeLock {
    /// Locks and dismounts the volume. When other programs hold files open the
    /// lock fails; with `force` the volume is dismounted anyway (their handles
    /// become invalid) and then locked.
    pub fn acquire(name: &str, force: bool) -> io::Result<Self> {
        let handle = open_device(device_path(name), Access::ReadWrite, false)?;
        let try_lock = || ioctl(&handle, FSCTL_LOCK_VOLUME, &[], &mut []).is_ok();
        let mut locked = false;
        for _ in 0..5 {
            if try_lock() {
                locked = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        if !locked {
            if !force {
                return Err(io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    format!("{name} is in use; close programs using it, or pass --force-dismount"),
                ));
            }
            ioctl(&handle, FSCTL_DISMOUNT_VOLUME, &[], &mut [])?;
            if !try_lock() {
                return Err(io::Error::new(io::ErrorKind::ResourceBusy, format!("cannot lock {name} even after dismounting")));
            }
        }
        ioctl(&handle, FSCTL_DISMOUNT_VOLUME, &[], &mut [])?;
        Ok(Self { handle, name: name.to_string() })
    }
}

impl Drop for VolumeLock {
    fn drop(&mut self) {
        let _ = ioctl(&self.handle, FSCTL_UNLOCK_VOLUME, &[], &mut []);
    }
}
