use std::io;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_NO_BUFFERING, FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

pub const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
pub const ERROR_MORE_DATA: i32 = 234;

pub fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// An owned Win32 handle.
pub struct Handle(pub HANDLE);

unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// No data access; enough for most query IOCTLs.
    Query,
    Read,
    ReadWrite,
}

/// Opens a device path such as `\\.\PhysicalDrive1` or `\\?\Volume{...}`.
pub fn open_device(path: &str, access: Access, unbuffered: bool) -> io::Result<Handle> {
    let w = wide(path);
    let rights = match access {
        Access::Query => 0,
        Access::Read => GENERIC_READ,
        Access::ReadWrite => GENERIC_READ | GENERIC_WRITE,
    };
    let flags = if unbuffered { FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH } else { 0 };
    let h = unsafe {
        CreateFileW(w.as_ptr(), rights, FILE_SHARE_READ | FILE_SHARE_WRITE, null(), OPEN_EXISTING, flags, null_mut())
    };
    if h == INVALID_HANDLE_VALUE {
        let e = io::Error::last_os_error();
        return Err(io::Error::new(e.kind(), format!("{path}: {e}")));
    }
    Ok(Handle(h))
}

/// DeviceIoControl with byte buffers; returns the number of bytes returned.
pub fn ioctl(h: &Handle, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            code,
            if input.is_empty() { null() } else { input.as_ptr().cast() },
            input.len() as u32,
            if output.is_empty() { null_mut() } else { output.as_mut_ptr().cast() },
            output.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(returned as usize)
}

/// Runs a query IOCTL, growing the output buffer until it fits.
pub fn ioctl_grow(h: &Handle, code: u32, initial: usize) -> io::Result<Vec<u8>> {
    let mut size = initial;
    loop {
        // u64 storage keeps the buffer 8-byte aligned for the kernel.
        let mut store = vec![0u64; size.div_ceil(8)];
        let buf = unsafe { std::slice::from_raw_parts_mut(store.as_mut_ptr().cast::<u8>(), size) };
        match ioctl(h, code, &[], buf) {
            Ok(n) => return Ok(buf[..n].to_vec()),
            Err(e) if matches!(e.raw_os_error(), Some(ERROR_INSUFFICIENT_BUFFER | ERROR_MORE_DATA)) && size < 1 << 24 => {
                size *= 4;
            }
            Err(e) => return Err(e),
        }
    }
}
