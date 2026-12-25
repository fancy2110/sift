//! Read-only, descriptor-bound reader for quick views. Never fall back to
//! opening an absolute child path after a failed relative open.
use super::{BulkBuffer, RawEntry, ReadErrorKind};
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

pub struct PreviewRoot {
    path: PathBuf,
    #[cfg(unix)]
    directory: File,
    #[cfg(windows)]
    _parents: Vec<File>,
    identity: (u64, u64),
}

impl PreviewRoot {
    pub fn open(path: &Path) -> io::Result<Self> {
        if !path.is_absolute()
            || path.to_str().is_none()
            || path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let directory = open_root(path)?;
            let meta = directory.metadata()?;
            if meta.dev() == 0 || meta.ino() == 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Self {
                path: path.into(),
                directory,
                identity: (meta.dev(), meta.ino()),
            })
        }
        #[cfg(windows)]
        {
            let parents = pin_chain(path)?;
            let identity = windows_identity(parents.last().ok_or(io::ErrorKind::InvalidInput)?)?;
            Ok(Self {
                path: path.into(),
                _parents: parents,
                identity,
            })
        }
        #[cfg(not(any(unix, windows)))]
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn identity(&self) -> (u64, u64) {
        self.identity
    }
    pub fn unchanged(&self) -> bool {
        Self::open(&self.path).is_ok_and(|current| current.identity == self.identity)
    }

    pub fn read(
        &self,
        path: &Path,
        buffer: &mut BulkBuffer,
        mut emit: impl FnMut(Vec<RawEntry>) -> bool,
    ) -> Result<Vec<RawEntry>, ReadErrorKind> {
        self.read_inner(path, buffer, &mut emit)
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => ReadErrorKind::NotFound,
                io::ErrorKind::PermissionDenied => ReadErrorKind::PermissionTcc,
                _ => ReadErrorKind::Other,
            })
    }

    fn read_inner(
        &self,
        path: &Path,
        _buffer: &mut BulkBuffer,
        emit: &mut dyn FnMut(Vec<RawEntry>) -> bool,
    ) -> io::Result<Vec<RawEntry>> {
        let relative = path
            .strip_prefix(&self.path)
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        if relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let file = descend(&self.directory, relative, Some(self.identity.0))?;
            #[cfg(target_os = "macos")]
            return super::macos::read_chunks(
                file.as_raw_fd(),
                true,
                &mut _buffer.inner,
                8192,
                emit,
            )
            .map_err(|e| e.into_io());
            #[cfg(not(target_os = "macos"))]
            {
                // The kernel resolves this link to our pinned descriptor, even
                // if an ancestor is concurrently replaced. No pathname retry.
                let pinned = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
                super::DirReader::portable_chunks(&pinned, true, 8192, emit)
                    .map(|r| r.into_parts().1)
            }
        }
        #[cfg(windows)]
        {
            let chain = pin_chain(path)?;
            let id = windows_identity(chain.last().ok_or(io::ErrorKind::InvalidInput)?)?;
            if id.0 != self.identity.0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            super::DirReader::portable_chunks(path, true, 8192, emit).map(|r| r.into_parts().1)
        }
        #[cfg(not(any(unix, windows)))]
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(target_os = "macos")]
fn open_root(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY)
        .open(path)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn open_root(path: &Path) -> io::Result<File> {
    descend(
        &File::open("/")?,
        path.strip_prefix("/")
            .map_err(|_| io::ErrorKind::InvalidInput)?,
        None,
    )
}

#[cfg(unix)]
fn descend(root: &File, relative: &Path, device: Option<u64>) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    let mut current = root.try_clone()?;
    for part in relative.components() {
        let Component::Normal(name) = part else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let name = std::ffi::CString::new(name.as_bytes())?;
        // SAFETY: the borrowed parent stays alive across openat and each
        // successful descriptor is transferred exactly once into File.
        let fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_DIRECTORY | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        current = unsafe { File::from_raw_fd(fd) };
        if let Some(dev) = device {
            if current.metadata()?.dev() != dev {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
    }
    Ok(current)
}

#[cfg(windows)]
fn pin_chain(path: &Path) -> io::Result<Vec<File>> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    let mut parents = Vec::new();
    // No FILE_SHARE_DELETE while reading. Open the reparse point itself
    // before considering the next component. Reject device/UNC namespaces.
    if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(),std::path::Prefix::Disk(_)))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut chain = path.ancestors().collect::<Vec<_>>();
    chain.reverse();
    for part in chain {
        if !part.is_absolute() {
            continue;
        }
        let file = File::options()
            .access_mode(0x80)
            .share_mode(3)
            .custom_flags(0x02000000 | 0x00200000)
            .open(part)?;
        let meta = file.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        parents.push(file);
    }
    Ok(parents)
}

#[cfg(windows)]
fn windows_identity(file: &File) -> io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(handle: *mut std::ffi::c_void, info: *mut u32) -> i32;
    }
    // BY_HANDLE_FILE_INFORMATION consists of thirteen DWORDs (three
    // FILETIMEs). The volume serial and file index bind the open object.
    let mut info = [0u32; 13];
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let id = (info[7] as u64, (info[11] as u64) << 32 | info[12] as u64);
    if id.0 == 0 || id.1 == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(id)
}
