//! Finish the exact directory entry we inspected, even if a browser replaces its path.
use std::{
    fs, io,
    mem::{offset_of, size_of},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_TAG_INFO, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_INFO,
    FILE_DISPOSITION_INFO_EX, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_RENAME_INFO, FILE_SHARE_READ, FileAttributeTagInfo, FileDispositionInfo,
    FileDispositionInfoEx, FileRenameInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx, SetFileInformationByHandle,
};

/// A link or a junction, which leads out of the folder. The other marks of this kind are on
/// ordinary files: OneDrive's, deduplicated and compressed ones. Windows sets this bit in the
/// tags of the first sort (IsReparseTagNameSurrogate).
fn leads_away(attributes: u32, tag: u32) -> bool {
    attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && tag & 0x2000_0000 != 0
}

fn is_link(handle: &fs::File) -> io::Result<bool> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: the live file handle and the output buffer of the given size outlive the call.
    if unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(leads_away(info.FileAttributes, info.ReparseTag))
}

pub(super) struct File {
    pub handle: fs::File,
    pub id: (u32, u32, u32),
}

impl File {
    pub fn open(path: &Path, finish: bool) -> io::Result<Self> {
        let mut options = fs::File::options();
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        if finish {
            // Refuse concurrent writers and renames for the final check and action only.
            options
                .access_mode(FILE_READ_ATTRIBUTES | DELETE)
                .share_mode(FILE_SHARE_READ);
        } else {
            options.access_mode(FILE_READ_ATTRIBUTES);
        }
        let handle = options.open(path)?;
        let meta = handle.metadata()?;
        let marked = meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        if meta.is_dir() || (marked && is_link(&handle)?) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the live file handle and output buffer outlive the call.
        if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle,
            id: (
                info.dwVolumeSerialNumber,
                info.nFileIndexHigh,
                info.nFileIndexLow,
            ),
        })
    }

    pub fn delete(&self) -> io::Result<()> {
        if self.handle.metadata()?.file_attributes() & FILE_ATTRIBUTE_READONLY != 0 {
            // the plain way refuses a read-only file
            let info = FILE_DISPOSITION_INFO_EX {
                Flags: FILE_DISPOSITION_FLAG_DELETE
                    | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
            };
            // SAFETY: info is the fixed-size Windows disposition record for the checked handle.
            if unsafe {
                SetFileInformationByHandle(
                    self.handle.as_raw_handle(),
                    FileDispositionInfoEx,
                    (&raw const info).cast(),
                    size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
                )
            } != 0
            {
                return Ok(());
            }
        }
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: info is the fixed-size Windows disposition record for the checked handle.
        if unsafe {
            SetFileInformationByHandle(
                self.handle.as_raw_handle(),
                FileDispositionInfo,
                (&raw const info).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn rename_noreplace(&self, to: &Path) -> io::Result<()> {
        let name: Vec<u16> = std::path::absolute(to)?.as_os_str().encode_wide().collect();
        let bytes = name.len() * 2;
        let total = size_of::<FILE_RENAME_INFO>() + bytes;
        let mut aligned = vec![0usize; total.div_ceil(size_of::<usize>())];
        let base = aligned.as_mut_ptr().cast::<u8>();
        // SAFETY: the allocation is pointer aligned, zeroed (no replacement, no root
        // handle), large enough for the header, UTF-16 tail and a trailing zero.
        unsafe {
            (*base.cast::<FILE_RENAME_INFO>()).FileNameLength = bytes as u32;
            base.add(offset_of!(FILE_RENAME_INFO, FileName))
                .cast::<u16>()
                .copy_from_nonoverlapping(name.as_ptr(), name.len());
            if SetFileInformationByHandle(
                self.handle.as_raw_handle(),
                FileRenameInfo,
                base.cast(),
                total as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_links_lead_away() {
        let marked = FILE_ATTRIBUTE_REPARSE_POINT;
        for link in [0xA000_000C, 0xA000_0003] {
            assert!(leads_away(marked, link)); // a symbolic link, a junction
        }
        for file in [0x9000_001A, 0x9000_601A, 0x8000_0013, 0x8000_0017] {
            assert!(!leads_away(marked, file)); // OneDrive's two, deduplicated, compressed
        }
        assert!(!leads_away(0, 0));
    }
}
