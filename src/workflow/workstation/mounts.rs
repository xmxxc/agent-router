//! The host sources exposed to a scoped worker and their backing mount paths.
use anyhow::{ensure, Context, Result};
use std::{
    fs,
    io::ErrorKind,
    os::unix::ffi::OsStringExt,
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
            let mut fields = line.split_ascii_whitespace().skip(2);
            let device = fields.next().context("missing mount device")?.to_owned();
            let root = decode(fields.next().context("missing mount root")?.as_bytes())?;
            let point = decode(fields.next().context("missing mount point")?.as_bytes())?;
            Ok(Mount {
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
