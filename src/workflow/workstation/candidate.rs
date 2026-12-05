//! Deterministic content identity for a controller-frozen review directory.
use super::{failure, paths, MAX_TREE_DEPTH, SCAN_LIMIT};
use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    time::{Duration, Instant},
};

struct Fingerprint {
    hash: Sha256,
    entries: usize,
    bytes: usize,
    deadline: Instant,
}

impl Fingerprint {
    fn add(&mut self, text: &[u8]) {
        self.hash.update((text.len() as u64).to_be_bytes());
        self.hash.update(text);
    }

    fn check_deadline(&self) -> Result<()> {
        ensure!(
            Instant::now() < self.deadline,
            failure(SCAN_LIMIT, "review candidate check timed out")
        );
        Ok(())
    }

    fn walk(&mut self, dir: &File, depth: usize) -> Result<()> {
        ensure!(
            depth <= MAX_TREE_DEPTH,
            failure(SCAN_LIMIT, "review candidate is nested too deeply")
        );
        let mut names = Vec::new();
        for entry in paths::entries(dir)? {
            self.entries = self
                .entries
                .checked_sub(1)
                .ok_or_else(|| failure(SCAN_LIMIT, "review candidate exceeds entry limit"))?;
            self.check_deadline()?;
            let entry = entry?;
            names.push((entry.file_name(), entry.file_type()?));
        }
        names.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (name, kind) in names {
            self.check_deadline()?;
            self.add(name.as_bytes());
            if kind.is_symlink() {
                self.hash.update(b"L");
                self.add(
                    fs::read_link(paths::name(dir).join(name))?
                        .as_os_str()
                        .as_bytes(),
                );
                continue;
            }
            let object = paths::child(dir, Path::new(&name))?;
            let meta = object.metadata()?;
            if meta.is_dir() {
                self.hash.update(b"D");
                self.walk(&object, depth + 1)?;
                self.hash.update(b"E");
            } else {
                ensure!(meta.is_file(), "unsupported object in review candidate");
                self.hash.update(b"F");
                self.hash.update((meta.mode() & 0o777).to_be_bytes());
                let len = usize::try_from(meta.len())?;
                self.bytes = self
                    .bytes
                    .checked_sub(len)
                    .ok_or_else(|| failure(SCAN_LIMIT, "review candidate exceeds size limit"))?;
                self.add(&paths::read_regular(&object, len as u64)?);
            }
        }
        self.check_deadline()
    }
}

pub(crate) fn hash(path: &Path) -> Result<String> {
    hash_until(path, Instant::now() + Duration::from_secs(3))
}

pub(crate) fn hash_until(path: &Path, deadline: Instant) -> Result<String> {
    let mut fingerprint = Fingerprint {
        hash: Sha256::new(),
        entries: 50_000,
        bytes: 256 * 1024 * 1024,
        deadline,
    };
    fingerprint.walk(&paths::root(path)?, 0)?;
    Ok(format!("{:x}", fingerprint.hash.finalize()))
}
