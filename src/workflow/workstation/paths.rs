//! Descriptor-relative reads for paths whose contents a workstation can change.
use anyhow::{ensure, Context, Result};
use std::{
    ffi::CString,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
};

fn open_at(dir: RawFd, path: &Path, flags: i32, resolve: u64) -> Result<File> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.resolve = resolve | libc::RESOLVE_NO_SYMLINKS;
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir,
            path.as_ptr(),
            &how,
            size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(unsafe { File::from_raw_fd(fd as RawFd) })
}

pub(crate) fn root(path: &Path) -> Result<File> {
    ensure!(path.is_absolute(), "workstation root must be absolute");
    open_at(libc::AT_FDCWD, path, libc::O_DIRECTORY | libc::O_RDONLY, 0)
}

pub(crate) fn absolute(path: &Path) -> Result<File> {
    ensure!(path.is_absolute(), "workstation source must be absolute");
    open_at(libc::AT_FDCWD, path, libc::O_PATH, 0)
}

pub(crate) fn child(dir: &File, path: &Path) -> Result<File> {
    open_at(
        dir.as_raw_fd(),
        path,
        libc::O_PATH,
        libc::RESOLVE_BENEATH | libc::RESOLVE_NO_XDEV,
    )
}

/// Only the launcher-installed read-only Git overlay may cross this mount.
/// Its object must still match the descriptor recorded in the grant.
pub(super) fn readonly_git_overlay(
    cwd: &File,
    expected: (u64, u64, i64, i64, u64),
) -> Result<File> {
    let file = open_at(
        cwd.as_raw_fd(),
        Path::new(".git"),
        libc::O_PATH,
        libc::RESOLVE_BENEATH,
    )?;
    let meta = file.metadata()?;
    ensure!(
        stamp(&meta) == expected && (meta.is_file() || meta.is_dir()),
        "mounted Git entry does not match the workstation grant"
    );
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::fstatvfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).context("inspect Git overlay mount flags");
    }
    ensure!(
        unsafe { stat.assume_init() }.f_flag & libc::ST_RDONLY != 0,
        "workstation Git overlay must be read-only"
    );
    Ok(file)
}

pub(crate) fn name(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub(crate) fn identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

pub(crate) fn stamp(metadata: &Metadata) -> (u64, u64, i64, i64, u64) {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.ctime(),
        metadata.ctime_nsec(),
        metadata.len(),
    )
}

pub(crate) fn regular(file: &File) -> Result<File> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1,
        "expected an unaliased regular file"
    );
    File::open(name(file)).context("read pinned regular file")
}

pub(crate) fn read_regular(file: &File, limit: u64) -> Result<Vec<u8>> {
    let before = file.metadata()?;
    ensure!(
        before.len() <= limit,
        "workstation object exceeds its size limit"
    );
    let mut data = Vec::new();
    regular(file)?.take(limit + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= limit && stamp(&before) == stamp(&file.metadata()?),
        "workstation object changed while reading it"
    );
    Ok(data)
}

pub(crate) fn entries(dir: &File) -> Result<fs::ReadDir> {
    ensure!(dir.metadata()?.is_dir(), "expected a pinned directory");
    Ok(fs::read_dir(name(dir))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_report_directory_cannot_be_redirected() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("wfc-pinned-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&temp)?;
        let result = (|| -> Result<()> {
            let original = temp.join("original");
            let stored = temp.join("stored");
            let sibling = temp.join("sibling");
            fs::create_dir(&original)?;
            fs::create_dir(&sibling)?;
            fs::write(original.join("report"), b"expected")?;
            fs::write(sibling.join("report"), b"foreign")?;
            let pinned = root(&original)?;
            fs::rename(&original, &stored)?;
            std::os::unix::fs::symlink(&sibling, &original)?;
            std::os::unix::fs::symlink(&sibling, stored.join("sessions"))?;
            std::os::unix::fs::symlink(sibling.join("report"), stored.join("alias"))?;
            assert!(root(&original).is_err());
            assert!(child(&pinned, Path::new("sessions/report")).is_err());
            assert!(child(&pinned, Path::new("alias")).is_err());
            assert!(child(&pinned, Path::new("../sibling/report")).is_err());
            let file = child(&pinned, Path::new("report"))?;
            assert_eq!(read_regular(&file, 1024)?, b"expected");
            Ok(())
        })();
        fs::remove_dir_all(temp)?;
        result
    }
}
