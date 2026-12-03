//! The host sources exposed to a scoped worker and their backing mount paths.
use anyhow::{ensure, Context, Result};
use std::{
    fs,
    io::ErrorKind,
    os::{fd::AsRawFd, unix::ffi::OsStringExt},
    path::{Path, PathBuf},
};

pub(crate) const SYSTEM_DIRS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64"];
pub(crate) const SYSTEM_FILES: &[&str] = &[
    "/etc/ld.so.cache",
    "/etc/nsswitch.conf",
    "/etc/passwd",
    "/etc/group",
    "/etc/localtime",
];

struct Mount {
    id: u64,
    device: String,
    root: PathBuf,
    point: PathBuf,
}

fn decode(mut tail: &[u8]) -> Result<PathBuf> {
    let mut bytes = Vec::new();
    while let Some((&byte, rest)) = tail.split_first() {
        tail = rest;
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let escaped = tail.get(..3).context("invalid mount path escape")?;
        bytes.push(u8::from_str_radix(std::str::from_utf8(escaped)?, 8)?);
        tail = &tail[3..];
    }
    Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

fn parse(info: &str) -> Result<Vec<Mount>> {
    info.lines()
        .map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let id = fields.next().context("missing mount ID")?.parse()?;
            fields.next().context("missing parent mount ID")?;
            let device = fields.next().context("missing mount device")?.to_owned();
            let root = decode(fields.next().context("missing mount root")?.as_bytes())?;
            let point = decode(fields.next().context("missing mount point")?.as_bytes())?;
            Ok(Mount {
                id,
                device,
                root,
                point,
            })
        })
        .collect()
}

fn mounts() -> Result<Vec<Mount>> {
    parse(&fs::read_to_string("/proc/self/mountinfo")?)
}

pub(super) fn points() -> Result<Vec<PathBuf>> {
    Ok(mounts()?.into_iter().map(|mount| mount.point).collect())
}

fn backing<'a>(path: &Path, mounts: &'a [Mount]) -> Result<(&'a str, PathBuf)> {
    let mount = mounts
        .iter()
        .filter(|mount| path.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.components().count())
        .context("path has no enclosing mount")?;
    Ok((
        &mount.device,
        mount.root.join(path.strip_prefix(&mount.point)?),
    ))
}

fn descriptor_backing<'a>(
    path: &Path, file: &fs::File, mounts: &'a [Mount],
) -> Result<(&'a str, PathBuf)> {
    ensure!(
        fs::read_link(super::paths::name(file))? == path,
        "workstation mount source moved"
    );
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    let id: u64 = info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .context("missing descriptor mount ID")?
        .trim()
        .parse()?;
    backing_on(path, id, mounts)
}

fn backing_on<'a>(path: &Path, id: u64, mounts: &'a [Mount]) -> Result<(&'a str, PathBuf)> {
    let mount = mounts.iter().find(|mount| mount.id == id)
        .context("descriptor mount is no longer visible")?;
    Ok((&mount.device, mount.root.join(path.strip_prefix(&mount.point)?)))
}

fn check_allocation_backing(
    allocation: (&str, PathBuf), state: (&str, PathBuf),
) -> Result<()> {
    ensure!(
        allocation.0 != state.0 || !super::overlaps(&allocation.1, &state.1),
        "workstation allocation backing overlaps controller state"
    );
    Ok(())
}

/// All grant roots must be opened beneath the checked allocation without
/// crossing a mount. This also excludes aliases mounted inside the allocation.
pub(super) fn allocation(path: &Path, state: &Path) -> Result<(fs::File, fs::File)> {
    let state_file = super::paths::root(state)?;
    let allocation = super::paths::root(path)?;
    let table = mounts()?;
    check_allocation_backing(
        descriptor_backing(path, &allocation, &table)?,
        descriptor_backing(state, &state_file, &table)?,
    )?;
    Ok((allocation, state_file))
}

pub(super) fn grants_overlap(
    proposed: &[(fs::File, &Path, bool); 4],
    existing: &[(fs::File, &Path, bool); 4],
) -> Result<bool> {
    let table = mounts()?;
    let backings = |roots: &[(fs::File, &Path, bool); 4]| -> Result<Vec<(&str, PathBuf)>> {
        roots.iter().map(|(file, path, _)| descriptor_backing(path, file, &table)).collect()
    };
    let proposed = backings(proposed)?;
    let existing = backings(existing)?;
    Ok(proposed.iter().any(|(device, path)| {
        existing.iter().any(|(other, occupied)| device == other && super::overlaps(path, occupied))
    }))
}

fn check_source(path: &Path, private: &[&Path], mounts: &[Mount]) -> Result<()> {
    let (device, source) = backing(path, mounts)?;
    for protected in private {
        let (other, state) = backing(protected, mounts)?;
        ensure!(
            !super::overlaps(path, protected)
                && (device != other || !super::overlaps(&source, &state)),
            "mount would expose controller or allocation state"
        );
    }
    ensure!(
        !mounts
            .iter()
            .any(|child| child.point != path && child.point.starts_with(path)),
        "mount contains a nested host mount"
    );
    Ok(())
}

pub(super) fn system_sources(private: &[&Path]) -> Result<Vec<(fs::File, PathBuf)>> {
    let mounts = mounts()?;
    let mut sources = Vec::new();
    for (destination, dir) in SYSTEM_DIRS
        .iter()
        .map(|path| (path, true))
        .chain(SYSTEM_FILES.iter().map(|path| (path, false)))
    {
        let destination = Path::new(destination);
        let resolved = match destination.canonicalize() {
            Ok(resolved) => resolved,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("resolve system mount source"),
        };
        let file = super::paths::absolute(&resolved)?;
        let meta = file.metadata()?;
        ensure!(
            if dir { meta.is_dir() } else { meta.is_file() },
            "unexpected system mount object"
        );
        check_source(&resolved, private, &mounts)?;
        sources.push((file, destination.to_owned()));
    }
    Ok(sources)
}

pub(super) fn check_git_source(path: &Path, private: &[&Path]) -> Result<()> {
    check_source(path, private, &mounts()?).context("verify shared Git mount backing")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_backing_uses_the_opened_mount_and_checks_both_directions() -> Result<()> {
        let table = parse(concat!(
            "1 0 8:1 / / rw - ext4 /dev/a rw\n",
            "2 1 8:2 / /volume rw - ext4 /dev/b rw\n",
            "3 2 8:1 /private /volume rw - ext4 /dev/a rw\n",
        ))?;
        let allocation = Path::new("/volume/allocations");
        let state = Path::new("/private/allocations/seat-1/work/controller");
        assert!(check_allocation_backing(
            backing_on(allocation, 3, &table)?, backing_on(state, 1, &table)?,
        ).is_err());
        assert!(check_allocation_backing(
            backing_on(state, 1, &table)?, backing_on(allocation, 3, &table)?,
        ).is_err());
        check_allocation_backing(backing_on(allocation, 2, &table)?, backing_on(state, 1, &table)?)?;
        check_allocation_backing(
            backing_on(allocation, 3, &table)?,
            backing_on(Path::new("/private/other"), 1, &table)?,
        )?;
        Ok(())
    }

    #[test]
    fn system_exposure_rejects_bind_aliases_and_nested_mounts() -> Result<()> {
        let table = parse("1 0 8:1 / / rw - ext4 /dev/a rw\n2 1 8:1 /var/control /usr/local rw - ext4 /dev/a rw\n3 1 8:2 / /work rw - ext4 /dev/b rw\n")?;
        let state = Path::new("/var/control/state");
        assert!(check_source(Path::new("/usr/local"), &[state], &table).is_err());
        assert!(check_source(Path::new("/usr"), &[state], &table).is_err());
        assert!(check_source(Path::new("/var/control"), &[state], &table).is_err());
        assert!(check_source(Path::new("/bin"), &[state], &table).is_ok());
        assert!(check_source(Path::new("/usr/local"), &[Path::new("/work/state")], &table).is_ok());
        Ok(())
    }
}
