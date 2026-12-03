//! The host sources exposed to a scoped worker and their backing mount paths.
use anyhow::{ensure, Context, Result};
use std::{
    fs,
    io::{ErrorKind, Read},
    os::{fd::AsRawFd, unix::ffi::OsStringExt},
    path::{Path, PathBuf},
};

pub(super) const BWRAP: &str = "/usr/bin/bwrap";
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

pub(super) type Backing<'a> = (&'a str, PathBuf);

/// One view of the controller's trusted mount namespace for a validation pass.
pub(super) struct Snapshot(Vec<Mount>);

impl Snapshot {
    pub(super) fn read() -> Result<Self> {
        const MAX_BYTES: u64 = 8 * 1024 * 1024;
        let mut info = String::new();
        fs::File::open("/proc/self/mountinfo")?
            .take(MAX_BYTES + 1)
            .read_to_string(&mut info)?;
        ensure!(
            info.len() as u64 <= MAX_BYTES,
            "workstation mount table exceeds its size limit"
        );
        Ok(Self(parse(&info)?))
    }

    pub(super) fn points(&self) -> impl Iterator<Item = &Path> {
        self.0.iter().map(|mount| mount.point.as_path())
    }

    /// Grant roots must be opened beneath the checked allocation without
    /// crossing a mount. This excludes aliases mounted inside the allocation.
    pub(super) fn allocation(
        &self,
        path: &Path,
        state: &Path,
    ) -> Result<(fs::File, fs::File, Backing<'_>)> {
        let state_file = super::paths::root(state)?;
        let allocation = super::paths::root(path)?;
        let backing = self.backing(path, &allocation)?;
        check_allocation_backing(&backing, &self.backing(state, &state_file)?)?;
        Ok((allocation, state_file, backing))
    }

    pub(super) fn backing(&self, path: &Path, file: &fs::File) -> Result<Backing<'_>> {
        descriptor_backing(path, file, &self.0)
    }

    pub(super) fn grant_backings(
        &self,
        roots: &[(fs::File, &Path, bool); 4],
    ) -> Result<Vec<Backing<'_>>> {
        roots
            .iter()
            .map(|(file, path, _)| descriptor_backing(path, file, &self.0))
            .collect()
    }

    fn private_backings<'a, 'p>(
        &'a self,
        paths: &[&'p Path],
    ) -> Result<Vec<(&'p Path, Backing<'a>)>> {
        paths
            .iter()
            .map(|&path| {
                let file = super::paths::root(path)?;
                Ok((path, descriptor_backing(path, &file, &self.0)?))
            })
            .collect()
    }

    pub(super) fn system_sources(&self, private: &[&Path]) -> Result<Vec<(fs::File, PathBuf)>> {
        let private = self.private_backings(private)?;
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
            check_source(
                &resolved,
                &descriptor_backing(&resolved, &file, &self.0)?,
                &private,
                &self.0,
            )?;
            sources.push((file, destination.to_owned()));
        }
        Ok(sources)
    }

    pub(super) fn check_tool_sources(
        &self,
        tools: &[(fs::File, PathBuf)],
        private: &[&Path],
    ) -> Result<()> {
        let private = self.private_backings(private)?;
        for (file, path) in tools {
            let check = || check_source(path, &self.backing(path, file)?, &private, &self.0);
            check().with_context(|| {
                format!(
                    "verify trusted workstation tool source at {}",
                    path.display()
                )
            })?;
        }
        Ok(())
    }

    pub(super) fn check_source(
        &self,
        path: &Path,
        file: &fs::File,
        private: &[&Path],
    ) -> Result<()> {
        let private = self.private_backings(private)?;
        check_source(
            path,
            &descriptor_backing(path, file, &self.0)?,
            &private,
            &self.0,
        )
    }
}

fn descriptor_backing<'a>(
    path: &Path,
    file: &fs::File,
    mounts: &'a [Mount],
) -> Result<(&'a str, PathBuf)> {
    ensure!(
        fs::read_link(super::paths::name(file))? == path,
        "workstation mount source moved"
    );
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    let id: u64 = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .context("missing descriptor mount ID")?
        .trim()
        .parse()?;
    backing_on(path, id, mounts)
}

fn backing_on<'a>(path: &Path, id: u64, mounts: &'a [Mount]) -> Result<(&'a str, PathBuf)> {
    let mount = mounts
        .iter()
        .find(|mount| mount.id == id)
        .context("descriptor mount is no longer visible")?;
    Ok((
        &mount.device,
        mount.root.join(path.strip_prefix(&mount.point)?),
    ))
}

fn check_allocation_backing(allocation: &Backing<'_>, state: &Backing<'_>) -> Result<()> {
    ensure!(
        allocation.0 != state.0 || !super::overlaps(&allocation.1, &state.1),
        "workstation allocation backing overlaps controller state"
    );
    Ok(())
}

pub(super) fn grants_overlap(proposed: &[Backing<'_>], existing: &[Backing<'_>]) -> bool {
    proposed.iter().any(|(device, path)| {
        existing
            .iter()
            .any(|(other, occupied)| device == other && super::overlaps(path, occupied))
    })
}

fn check_source(
    path: &Path,
    (device, source): &Backing<'_>,
    private: &[(&Path, Backing<'_>)],
    mounts: &[Mount],
) -> Result<()> {
    for (protected, (other, state)) in private {
        ensure!(
            !super::overlaps(path, protected)
                && (device != other || !super::overlaps(source, state)),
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
            &backing_on(allocation, 3, &table)?,
            &backing_on(state, 1, &table)?,
        )
        .is_err());
        assert!(check_allocation_backing(
            &backing_on(state, 1, &table)?,
            &backing_on(allocation, 3, &table)?,
        )
        .is_err());
        check_allocation_backing(
            &backing_on(allocation, 2, &table)?,
            &backing_on(state, 1, &table)?,
        )?;
        check_allocation_backing(
            &backing_on(allocation, 3, &table)?,
            &backing_on(Path::new("/private/other"), 1, &table)?,
        )?;
        Ok(())
    }

    #[test]
    fn system_exposure_rejects_bind_aliases_and_nested_mounts() -> Result<()> {
        let table = parse("1 0 8:1 / / rw - ext4 /dev/a rw\n2 1 8:1 /var/control /usr/local rw - ext4 /dev/a rw\n3 1 8:2 / /work rw - ext4 /dev/b rw\n")?;
        let check = |path: &str, mount, protected: &str, protected_mount| -> Result<()> {
            let path = Path::new(path);
            let protected = Path::new(protected);
            check_source(
                path,
                &backing_on(path, mount, &table)?,
                &[(protected, backing_on(protected, protected_mount, &table)?)],
                &table,
            )
        };
        assert!(check("/usr/local", 2, "/var/control/state", 1).is_err());
        assert!(check("/usr", 1, "/var/control/state", 1).is_err());
        assert!(check("/var/control", 1, "/var/control/state", 1).is_err());
        assert!(check("/bin", 1, "/var/control/state", 1).is_ok());
        assert!(check("/usr/local", 2, "/work/state", 3).is_ok());
        Ok(())
    }
}
