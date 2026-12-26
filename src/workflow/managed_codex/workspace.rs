//! Writable threads may persist project trust. Accept only an existing decision
//! for this checkout or a linked worktree verified in both directions.
use serde_json::Value;
use std::fs;
use std::path::{Component, Path, PathBuf, Prefix};

/// Pin the Git-visible work at a question, including edits in already-dirty
/// files. Never save file contents in the dispatch or stage anything in Git.
pub(super) fn stamp(cwd: &Path) -> Option<String> {
    use crate::workflow::git_snapshot::git_output;
    use sha2::{Digest, Sha256};
    use std::io::{self, Read};
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    const STATUS_LIMIT: u64 = 4 * 1024 * 1024;
    let mut remaining = 64 * 1024 * 1024u64;
    let mut state = Sha256::new();
    let status = git_output(
        cwd,
        &[
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--no-ahead-behind",
            "--no-renames",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )
    .ok()?;
    let mut records = Vec::new();
    status
        .take(STATUS_LIMIT + 1)
        .read_to_end(&mut records)
        .ok()?;
    if records.len() as u64 > STATUS_LIMIT || !records.starts_with(b"# branch.oid ") {
        return None;
    }
    state.update(&records);
    for entry in records.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        // Porcelain v2 includes the branch, HEAD, index object IDs and
        // path states, but not the bytes of modified or untracked files.
        let entry = std::str::from_utf8(entry).ok()?;
        let name = if entry.starts_with("# ") {
            continue;
        } else if let Some(path) = entry.strip_prefix("? ") {
            path
        } else if entry.starts_with("1 ") {
            let fields: Vec<_> = entry.splitn(9, ' ').collect();
            if fields.len() != 9 || fields[2] != "N..." {
                return None;
            }
            if fields[5] == "000000" {
                continue; // Deleted on disk.
            }
            fields[8]
        } else {
            return None; // Conflicts and unfamiliar records need a human.
        };
        let mut path = cwd.to_owned();
        for component in Path::new(name).components() {
            let Component::Normal(part) = component else {
                return None;
            };
            path.push(part);
            if path.symlink_metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return None;
            }
        }
        let file = fs::File::open(path).ok()?;
        let info = file.metadata().ok()?;
        if !info.is_file() || info.len() > remaining {
            return None;
        }
        state.update(info.len().to_le_bytes());
        let bytes = io::copy(&mut file.take(info.len() + 1), &mut state).ok()?;
        if bytes != info.len() {
            return None;
        }
        remaining -= bytes;
    }
    Some(format!("{:x}", state.finalize()))
}

fn metadata_text(path: &Path) -> Option<String> {
    let info = path.symlink_metadata().ok()?;
    if !info.is_file() || info.len() > 4096 {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn has_head(dir: &Path) -> bool {
    metadata_text(&dir.join("HEAD")).is_some_and(|text| {
        let head = text.trim_end();
        head.strip_prefix("ref: refs/")
            .is_some_and(|name| !name.is_empty() && !name.contains(char::is_whitespace))
            || matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

fn is_repository(git: &Path) -> bool {
    has_head(git)
        && ["objects", "refs"]
            .iter()
            .all(|dir| git.join(dir).symlink_metadata().is_ok_and(|m| m.is_dir()))
}

fn local_path(base: &Path, value: &str) -> Option<PathBuf> {
    let path = Path::new(value.trim_end());
    if path.as_os_str().is_empty() {
        return None;
    }
    // A checkout can supply these paths. Never follow a network or device
    // prefix from its metadata while checking trust.
    if let Some(Component::Prefix(p)) = path.components().next() {
        if !matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) || !path.is_absolute() {
            return None;
        }
    }
    let path = base.join(path);
    if path.symlink_metadata().ok()?.is_symlink() {
        return None;
    }
    path.canonicalize().ok()
}

fn project_root(cwd: &Path) -> Option<PathBuf> {
    let marker = cwd.join(".git");
    if marker.symlink_metadata().ok()?.is_dir() {
        return is_repository(&marker).then(|| cwd.to_owned());
    }
    let text = metadata_text(&marker)?;
    let admin = local_path(cwd, text.strip_prefix("gitdir: ")?)?;
    let worktrees = admin.parent()?;
    let git = worktrees.parent()?;
    if worktrees.file_name()? != "worktrees" || git.file_name()? != ".git" {
        return None;
    }
    let link = |name: &str| local_path(&admin, &metadata_text(&admin.join(name))?);
    if link("gitdir")? != marker
        || link("commondir")? != git
        || !has_head(&admin)
        || !is_repository(git)
    {
        return None;
    }
    Some(git.parent()?.to_owned())
}

fn drive_path(path: &Path) -> Option<&str> {
    let Component::Prefix(prefix) = path.components().next()? else {
        return None;
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
        return None;
    }
    let path = path.to_str()?;
    Some(path.strip_prefix(r"\\?\").unwrap_or(path))
}

fn decision(config: &Value, path: &Path) -> Option<bool> {
    let path = drive_path(path)?;
    let mut matched = None;
    for (key, project) in config["projects"].as_object()? {
        // Codex only folds ASCII case on native lookup keys. Equivalent
        // spellings can veto a grant, but cannot supply one.
        if project["trust_level"] == "trusted" {
            if key
                .strip_prefix(r"\\?\")
                .unwrap_or(key)
                .eq_ignore_ascii_case(path)
            {
                matched = Some(true);
            }
        } else {
            let key = key.replace('/', r"\");
            let key = key.strip_prefix(r"\\?\").unwrap_or(&key);
            if Path::new(&key.to_ascii_lowercase()) == Path::new(&path.to_ascii_lowercase()) {
                return Some(false);
            }
        }
    }
    matched
}

pub(super) fn trusted(config: &Value, cwd: &Path) -> bool {
    let Ok(canonical) = cwd.canonicalize() else {
        return false;
    };
    // A junction or short-name alias can have a separate native trust entry.
    if !drive_path(cwd)
        .zip(drive_path(&canonical))
        .is_some_and(|(original, resolved)| original.eq_ignore_ascii_case(resolved))
    {
        return false;
    }
    let Some(root) = project_root(&canonical) else {
        return false;
    };
    let allows = |settings: &Value| {
        decision(settings, &root) == Some(true) && decision(settings, &canonical) != Some(false)
    };
    // Project-local config cannot grant itself trust.
    allows(&config["config"])
        && config["layers"].as_array().is_some_and(|layers| {
            layers.iter().any(|layer| {
                layer["name"]["type"] == "user"
                    && layer["disabledReason"].is_null()
                    && allows(&layer["config"])
            })
        })
}
