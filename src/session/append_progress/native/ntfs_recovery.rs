//! Quiescent recovery operations relative to retained NTFS directory handles.
use std::fs::File;
use std::io::Write as _;
use std::os::windows::io::{AsHandle as _, AsRawHandle as _, FromRawHandle as _};
use std::{mem, ptr};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
    FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT,
    FileRenameInformation, NtCreateFile, NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, OBJ_CASE_INSENSITIVE, UNICODE_STRING};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle, ReOpenFile,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::private_acl::Kind;
use super::{Result, ShoreError, windows_acl};
use crate::session::store::authority_lock::file_identity;

const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
fn fail(error: impl std::fmt::Display) -> ShoreError {
    ShoreError::Message(format!("NTFS recovery: {error}"))
}
fn leaf(name: &str) -> Result<Vec<u16>> {
    if name.is_empty()
        || name.len() > 255
        || matches!(name, "." | "..")
        || name.ends_with('.')
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
    {
        return Err(fail("invalid generated recovery leaf"));
    }
    Ok(name.encode_utf16().collect())
}

fn relative(
    parent: &File,
    name: &str,
    directory: bool,
    disposition: u32,
    access: u32,
) -> Result<File> {
    super::super::owner::require_quiescent()?;
    super::super::audit::visit()?;
    let mut chars = leaf(name)?;
    let len = (chars.len() * 2) as u16;
    let counted = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: chars.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &counted,
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    let mut raw = ptr::null_mut();
    let mut iosb = IO_STATUS_BLOCK::default();
    let kind = if directory {
        FILE_DIRECTORY_FILE
    } else {
        FILE_NON_DIRECTORY_FILE
    };
    // SAFETY: parent, counted UTF-16 name and all outputs stay live for synchronous I/O.
    let status = unsafe {
        NtCreateFile(
            &mut raw,
            access,
            &attributes,
            &mut iosb,
            ptr::null(),
            0,
            SHARE,
            disposition,
            FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT | kind,
            ptr::null(),
            0,
        )
    };
    if status != 0 {
        if status > 0 || !raw.is_null() {
            super::super::owner::terminal();
        }
        return Err(fail(format_args!("relative open {name}: {status:#x}")));
    }
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        super::super::owner::terminal();
    }
    // SAFETY: successful synchronous open transferred this handle exactly once.
    let file = unsafe { File::from_raw_handle(raw) };
    windows_acl::borrowed_private_descriptor(
        file.as_handle(),
        name.as_ref(),
        if directory {
            Kind::Directory
        } else {
            Kind::File
        },
    )?;
    if !directory {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the owned file remains live and the output has the declared ABI.
        if unsafe { GetFileInformationByHandle(raw, &mut info) } == 0 {
            return Err(fail(std::io::Error::last_os_error()));
        }
        if info.nNumberOfLinks != 1 {
            return Err(fail("recovery file has multiple names"));
        }
    }
    Ok(file)
}

pub(in crate::session::append_progress) fn create_at(
    parent: &File,
    name: &str,
    directory: bool,
) -> Result<File> {
    relative(
        parent,
        name,
        directory,
        FILE_CREATE,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE,
    )
}
pub(in crate::session::append_progress) fn open_at(
    parent: &File,
    name: &str,
    directory: bool,
    create: bool,
) -> Result<File> {
    relative(
        parent,
        name,
        directory,
        if create { FILE_OPEN_IF } else { FILE_OPEN },
        FILE_GENERIC_READ | FILE_GENERIC_WRITE,
    )
}
pub(in crate::session::append_progress) fn sync_directory(directory: &File) -> Result<()> {
    super::super::owner::require_quiescent()?;
    // Reopen the retained object for a write barrier only during explicit recovery.
    let raw = unsafe {
        ReOpenFile(
            directory.as_raw_handle(),
            FILE_GENERIC_WRITE,
            SHARE,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(fail(std::io::Error::last_os_error()));
    }
    // SAFETY: ReOpenFile returned a new owned handle.
    let writable = unsafe { File::from_raw_handle(raw) };
    if file_identity(&writable)? != file_identity(directory)? {
        return Err(fail("directory identity changed"));
    }
    writable.sync_all().map_err(fail)
}
pub(in crate::session::append_progress) fn write_at(
    parent: &File,
    name: &str,
    bytes: &[u8],
) -> Result<()> {
    let mut file = create_at(parent, name, false)?;
    file.write_all(bytes).map_err(fail)?;
    file.sync_all().map_err(fail)?;
    if file_identity(&file)? != file_identity(&open_at(parent, name, false, false)?)? {
        return Err(fail("metadata file changed"));
    }
    Ok(())
}
pub(in crate::session::append_progress) fn rename_at(
    from: &File,
    old: &str,
    to: &File,
    new: &str,
    directory: bool,
) -> Result<()> {
    let source = relative(from, old, directory, FILE_OPEN, FILE_GENERIC_READ | DELETE)?;
    let chars = leaf(new)?;
    let offset = mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
    let size = (offset + chars.len() * 2).max(mem::size_of::<FILE_RENAME_INFORMATION>());
    // A usize buffer supplies pointer alignment for the variable-length native structure.
    let mut storage = vec![0usize; size.div_ceil(mem::size_of::<usize>())];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: buffer has sufficient alignment and tail capacity, both handles remain
    // live, and the zeroed ReplaceIfExists flag makes publication no-clobber.
    let status = unsafe {
        (*info).RootDirectory = to.as_raw_handle();
        (*info).FileNameLength = (chars.len() * 2) as u32;
        ptr::copy_nonoverlapping(
            chars.as_ptr(),
            ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
            chars.len(),
        );
        NtSetInformationFile(
            source.as_raw_handle(),
            &mut iosb,
            info.cast(),
            size as u32,
            FileRenameInformation,
        )
    };
    if status > 0 {
        super::super::owner::terminal();
    }
    if status != 0 {
        return Err(fail(format_args!("rename {old}: {status:#x}")));
    }
    if file_identity(&source)? != file_identity(&open_at(to, new, directory, false)?)? {
        return Err(fail("promoted namespace changed"));
    }
    sync_directory(from)?;
    sync_directory(to)
}
