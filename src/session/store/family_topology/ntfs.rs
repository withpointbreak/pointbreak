//! Handles used by the repository-bound Windows writer.
use std::ffi::{OsString, c_void};
use std::fs::{File, OpenOptions};
use std::os::windows::ffi::OsStringExt as _;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, Prefix};

use crate::error::{Result, ShoreError};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFinalPathNameByHandleW(file: *mut c_void, path: *mut u16, length: u32, flags: u32)
    -> u32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn GetVolumeInformationByHandleW(
        file: *mut c_void,
        name: *mut u16,
        name_len: u32,
        serial: *mut u32,
        max_component: *mut u32,
        flags: *mut u32,
        fs: *mut u16,
        fs_len: u32,
    ) -> i32;
}

fn io(error: std::io::Error) -> ShoreError {
    ShoreError::Message(format!("NTFS repository handle: {error}"))
}

pub(in crate::session) fn require_fixed_ntfs(file: &File) -> Result<()> {
    let handle = file.as_raw_handle();
    let mut filesystem = [0u16; 32];
    let mut path = vec![0u16; 32768];
    // SAFETY: both queries borrow the live handle and write only into sized buffers.
    let fs_ok = unsafe {
        GetVolumeInformationByHandleW(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    };
    if fs_ok == 0 {
        return Err(io(std::io::Error::last_os_error()));
    }
    let len = unsafe { GetFinalPathNameByHandleW(handle, path.as_mut_ptr(), path.len() as u32, 0) }
        as usize;
    if len == 0 {
        return Err(io(std::io::Error::last_os_error()));
    }
    let refuse =
        || ShoreError::Message("repository capture requires a local fixed NTFS volume".into());
    if len >= path.len()
        || !filesystem.starts_with(&[b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0])
    {
        return Err(refuse());
    }
    let path = OsString::from_wide(&path[..len]);
    let Some(Component::Prefix(prefix)) = Path::new(&path).components().next() else {
        return Err(refuse());
    };
    let Prefix::VerbatimDisk(letter) = prefix.kind() else {
        return Err(refuse());
    };
    let drive = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: the query takes a NUL-terminated drive root.
    if unsafe { GetDriveTypeW(drive.as_ptr()) } != DRIVE_FIXED {
        return Err(refuse());
    }
    Ok(())
}

/// Hold the name against deletion/rename for the lifetime of this admission.
/// Query-only opens need no write access to system-owned ancestor directories.
pub(in crate::session) fn open(
    path: &Path,
    directory: bool,
    writable: bool,
    create: bool,
) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .create(create)
        .truncate(false)
        .share_mode(1 | 2) // FILE_SHARE_READ | FILE_SHARE_WRITE
        .custom_flags(0x0020_0000 | if directory { 0x0200_0000 } else { 0 })
        .open(path)
        .map_err(io)?;
    let meta = file.metadata().map_err(io)?;
    if meta.file_attributes() & 0x400 != 0
        || (directory && !meta.is_dir())
        || (!directory && !meta.is_file())
    {
        return Err(super::physical_mismatch());
    }
    Ok(file)
}
