//! Grants issued by the controller for Linux bundled Codex workstations.
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::ErrorKind,
    os::unix::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) const CONFIG: &str = "WFC_WORKSTATION_CONFIG";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Access {
    Implement,
    Review,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Seat {
    id: String,
    scope: String,
    role: String,
    access: Access,
    cwd: PathBuf,
    tasks: PathBuf,
    reports: PathBuf,
    runtime: PathBuf,
    codex: PathBuf,
    git_read: Option<PathBuf>,
    expires_at: u64,
}

impl Seat {
    fn roots(&self) -> [&Path; 3] {
        [&self.cwd, &self.reports, &self.runtime]
    }

    fn paths(&self) -> impl Iterator<Item = &Path> {
        self.roots().into_iter().chain([self.tasks.as_path()])
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Grant {
    policy: PathBuf,
    seat: Seat,
    dispatch: String,
    owner_generation: Value,
    directories: [(u64, u64); 4],
}

#[derive(Debug)]
pub(crate) struct Preflight {
    pub category: &'static str,
    pub diagnostic: String,
}

impl std::fmt::Display for Preflight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.diagnostic)
    }
}

impl std::error::Error for Preflight {}

pub(crate) fn failure(category: &'static str, error: impl std::fmt::Display) -> anyhow::Error {
    Preflight {
        category,
        diagnostic: error.to_string(),
    }
    .into()
}

pub(super) fn is_preflight(category: &str) -> bool {
    matches!(
        category,
        "workstation_denied"
            | "workstation_stale"
            | "workstation_path_unwritable"
            | "workstation_unsupported"
            | "bundled_delegation_unavailable"
    )
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn directory(path: &Path) -> Result<fs::Metadata> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("inspect {}", path.display()))?;
    ensure!(
        path.is_absolute()
            && path.canonicalize()?.as_os_str() == path.as_os_str()
            && metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o022 == 0,
        "expected a canonical directory owned by the current user at {}",
        path.display()
    );
    Ok(metadata)
}

fn regular(path: &Path) -> Result<fs::Metadata> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("inspect {}", path.display()))?;
    ensure!(
        path.is_absolute()
            && path.canonicalize()?.as_os_str() == path.as_os_str()
            && metadata.is_file(),
        "expected a canonical regular file at {}",
        path.display()
    );
    Ok(metadata)
}

fn protected_mount(path: &Path) -> bool {
    [
        "/usr", "/etc", "/dev", "/proc", "/sys", "/lib", "/lib64", "/bin", "/sbin", "/run/wfc",
    ]
    .iter()
    .any(|reserved| overlaps(path, Path::new(reserved)))
}

fn mount_points() -> Result<Vec<PathBuf>> {
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    mounts
        .lines()
        .map(|line| {
            let point = line
                .split_ascii_whitespace()
                .nth(4)
                .context("missing mount point")?;
            let mut bytes = Vec::new();
            let mut tail = point.as_bytes();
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
        })
        .collect()
}

fn read_policy(path: &Path) -> Result<Vec<Seat>> {
    let metadata = regular(path)?;
    ensure!(
        metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o022 == 0,
        "workstation policy must be controlled by the current user"
    );
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        file.metadata()?.ino() == metadata.ino()
            && file.metadata()?.dev() == metadata.dev()
            && metadata.len() <= 1024 * 1024,
        "workstation policy changed or exceeds the size limit"
    );
    use std::io::Read;
    let seats: Vec<Seat> = serde_json::from_reader(file.take(1024 * 1024 + 1))?;
    check_policy_layout(&seats, path)?;
    Ok(seats)
}

fn check_policy_layout(seats: &[Seat], policy: &Path) -> Result<()> {
    let mut roots = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    let mut directories = std::collections::BTreeSet::new();
    for seat in seats {
        ensure!(
            !seat.id.is_empty()
                && ids.insert(&seat.id)
                && !seat.scope.is_empty()
                && !seat.role.is_empty(),
            "missing or duplicate workstation identity"
        );
        for root in seat
            .roots()
            .into_iter()
            .chain(std::iter::once(seat.tasks.as_path()))
        {
            ensure!(
                root.is_absolute()
                    && !protected_mount(root)
                    && !overlaps(root, policy)
                    && !roots.iter().any(|prior: &&Path| overlaps(prior, root)),
                "workstation root overlaps another grant or a protected path at {}",
                root.display()
            );
            if let Ok(metadata) = fs::metadata(root) {
                ensure!(
                    directories.insert((metadata.dev(), metadata.ino())),
                    "workstation paths share the same directory at {}",
                    root.display()
                );
            }
            roots.push(root);
        }
    }
    for seat in seats {
        for source in std::iter::once(&seat.codex).chain(seat.git_read.iter()) {
            ensure!(
                source.is_absolute() && !roots.iter().any(|root| overlaps(source, root)),
                "workstation read source overlaps a grant at {}",
                source.display()
            );
        }
    }
    Ok(())
}

pub(super) fn configured() -> Option<PathBuf> {
    env::var_os(CONFIG).map(PathBuf::from)
}

pub(super) fn issue(
    policy: &Path,
    state: &Path,
    report: &Path,
    row: &Value,
    owner_generation: Value,
) -> Result<Grant> {
    let issue = || -> Result<Grant> {
        ensure!(
            !owner_generation.is_null(),
            "workstations require a managed scope"
        );
        let cwd = Path::new(row["cwd"].as_str().context("missing workstation cwd")?);
        let mut matches = read_policy(policy)?.into_iter().filter(|seat| {
            row["scope"] == seat.scope && row["role"] == seat.role && cwd == seat.cwd
        });
        let seat = matches
            .next()
            .context("no workstation is assigned to this scope, role and cwd")?;
        ensure!(matches.next().is_none(), "ambiguous workstation assignment");
        let directories = identities(&seat)?;
        let grant = Grant {
            policy: policy.to_owned(),
            seat,
            dispatch: row["dispatch"]
                .as_str()
                .context("missing dispatch")?
                .to_owned(),
            owner_generation,
            directories,
        };
        grant.check_report(report)?;
        grant.check_paths(state)?;
        grant.check_task(Path::new(row["task"].as_str().context("missing task")?))?;
        Ok(grant)
    };
    let grant = issue().map_err(|error| failure("workstation_denied", format!("{error:#}")))?;
    grant.check_expiry()?;
    Ok(grant)
}

fn identities(seat: &Seat) -> Result<[(u64, u64); 4]> {
    let [cwd, reports, runtime] = seat.roots();
    let identity = |path| directory(path).map(|metadata| (metadata.dev(), metadata.ino()));
    Ok([
        identity(cwd)?,
        identity(reports)?,
        identity(runtime)?,
        identity(&seat.tasks)?,
    ])
}

pub(crate) fn on_row(row: &Value) -> Result<Option<Grant>> {
    row.get("workstation")
        .map(|saved| {
            let grant: Grant = serde_json::from_value(saved.clone())?;
            ensure!(
                row["dispatch"] == grant.dispatch
                    && row["scope"] == grant.seat.scope
                    && row["role"] == grant.seat.role
                    && row["cwd"] == json!(grant.seat.cwd),
                "workstation does not match its dispatch"
            );
            grant.check_report(Path::new(row["report"].as_str().context("missing report")?))?;
            grant.check_task(Path::new(row["task"].as_str().context("missing task")?))?;
            Ok(grant)
        })
        .transpose()
}

impl Grant {
    pub(crate) fn cwd(&self) -> &Path {
        &self.seat.cwd
    }

    pub(crate) fn reports(&self) -> &Path {
        &self.seat.reports
    }

    pub(crate) fn tasks(&self) -> &Path {
        &self.seat.tasks
    }

    pub(crate) fn runtime(&self) -> &Path {
        &self.seat.runtime
    }

    pub(crate) fn codex(&self) -> &Path {
        &self.seat.codex
    }

    pub(crate) fn git_read(&self) -> Option<&Path> {
        self.seat.git_read.as_deref()
    }

    pub(crate) fn writes_cwd(&self) -> bool {
        self.seat.access == Access::Implement
    }

    fn check_expiry(&self) -> Result<()> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        if now >= self.seat.expires_at {
            bail!(failure(
                "workstation_stale",
                "workstation permission expired"
            ));
        }
        Ok(())
    }

    // The persisted grant is reused. A changed policy, lease, or inode cannot
    // silently authorize replacement paths for an existing dispatch.
    pub(crate) fn recheck(&self, state: &Path, generation: &Value) -> Result<()> {
        self.check_expiry()?;
        let current = || -> Result<()> {
            ensure!(
                generation == &self.owner_generation,
                "workstation belongs to a different scope owner generation"
            );
            ensure!(
                read_policy(&self.policy)?
                    .iter()
                    .any(|seat| seat == &self.seat),
                "workstation permission was withdrawn or changed"
            );
            ensure!(
                identities(&self.seat)? == self.directories,
                "workstation directories were replaced"
            );
            self.check_paths(state)
        };
        current().map_err(|error| failure("workstation_stale", format!("{error:#}")))
    }

    pub(crate) fn check_live_owner(&self, state: &Path) -> Result<()> {
        let owner = super::controller::Owners::read(state)?
            .public(&self.seat.scope)?
            .context("workstation scope has no owner")?;
        ensure!(
            owner["active"] == true,
            "workstation scope owner's lease expired"
        );
        self.recheck(state, &owner["generation"])?;
        self.check_claim(state, false)
    }

    fn check_paths(&self, state: &Path) -> Result<()> {
        let state = state
            .canonicalize()
            .context("resolve managed controller state")?;
        let sensitive = [state.as_path(), self.policy.as_path()];
        for root in self.seat.roots() {
            ensure!(
                sensitive.iter().all(|path| !overlaps(root, path)),
                "workstation overlaps controller state or policy at {}",
                root.display()
            );
        }
        ensure!(
            sensitive.iter().all(|path| !overlaps(self.codex(), path)),
            "workstation Codex binary overlaps controller state or policy"
        );
        let executable = regular(self.codex())?;
        ensure!(
            executable.mode() & 0o111 != 0,
            "scoped Codex binary is not executable"
        );
        if let Some(git) = self.git_read() {
            ensure!(
                !protected_mount(git) && sensitive.iter().all(|path| !overlaps(git, path)),
                "workstation Git directory overlaps protected state"
            );
            directory(git)?;
        }
        ensure!(
            !protected_mount(&self.seat.tasks)
                && sensitive
                    .iter()
                    .all(|path| !overlaps(&self.seat.tasks, path)),
            "workstation task directory overlaps protected state"
        );
        directory(&self.seat.tasks)?;
        let mounts = mount_points()?;
        for root in self
            .seat
            .roots()
            .into_iter()
            .chain([self.tasks()])
            .chain(self.git_read())
        {
            ensure!(
                !mounts
                    .iter()
                    .any(|point| point != root && point.starts_with(root)),
                "workstation directory contains another mount at {}",
                root.display()
            );
        }
        Ok(())
    }

    pub(crate) fn check_task(&self, task: &Path) -> Result<()> {
        ensure!(
            task.parent() == Some(self.seat.tasks.as_path()) && !protected_mount(task),
            "task must be directly inside the assigned workstation task directory"
        );
        regular(task)?;
        Ok(())
    }

    pub(crate) fn check_report(&self, report: &Path) -> Result<()> {
        ensure!(
            report.file_name().is_some() && report.parent() == Some(self.reports()),
            "report must be directly inside the assigned workstation report directory"
        );
        match fs::symlink_metadata(report) {
            Ok(metadata) => ensure!(
                metadata.is_file()
                    && metadata.nlink() == 1
                    && metadata.uid() == unsafe { libc::geteuid() },
                "report must be a regular, unaliased file owned by the current user"
            ),
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(error) => return Err(error).context("check workstation report destination"),
        }
        Ok(())
    }

    pub(crate) fn check_mounted(&self) -> Result<()> {
        ensure!(
            identities(&self.seat)? == self.directories,
            "mounted workstation directories changed"
        );
        Ok(())
    }
    pub(crate) fn check_binary_path(&self, path: &Path) -> Result<()> {
        ensure!(
            self.seat.roots().iter().all(|root| !overlaps(root, path)),
            "worker isolation cannot launch WFC from a workstation root"
        );
        Ok(())
    }

    fn claim_path(&self, state: &Path) -> PathBuf {
        state.join("workstations").join(format!(
            "{}.json",
            super::messages::body_hash(&self.seat.id)
        ))
    }

    pub(super) fn check_available(&self, state: &Path) -> Result<()> {
        let claims = match fs::read_dir(state.join("workstations")) {
            Ok(claims) => claims,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("check workstation assignments"),
        };
        for claim in claims {
            let claim = claim?;
            if claim.path().extension() != Some("json".as_ref()) {
                continue;
            }
            let old: Grant = serde_json::from_reader(fs::File::open(claim.path())?)?;
            if old.seat.id == self.seat.id
                || old
                    .directories
                    .iter()
                    .any(|id| self.directories.contains(id))
                || old
                    .seat
                    .paths()
                    .any(|old| self.seat.paths().any(|path| overlaps(old, path)))
            {
                return Err(failure(
                    "workstation_stale",
                    "workstation overlaps an existing dispatch grant",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn check_claim(&self, state: &Path, establish: bool) -> Result<()> {
        let claim = self.claim_path(state);
        let dir = claim
            .parent()
            .context("missing workstation assignment directory")?;
        match fs::File::open(&claim) {
            Ok(file) => {
                ensure!(
                    serde_json::from_reader::<_, Grant>(file)? == *self,
                    "workstation already belongs to another dispatch"
                );
            }
            Err(error) if error.kind() == ErrorKind::NotFound && establish => {
                fs::create_dir_all(dir)?;
                super::write_json(&claim, &json!(self), None)?;
                super::messages::sync_directory(dir)?;
            }
            Err(error) => return Err(error).context("read workstation assignment"),
        }
        Ok(())
    }
}

pub(super) fn recheck_row(state: &Path, row: &Value, owner_generation: &Value) -> Result<()> {
    if let Some(grant) = on_row(row)? {
        grant.recheck(state, owner_generation)?;
        grant.check_claim(state, false)?;
    }
    Ok(())
}

pub(crate) fn check_worker_expiry(grant: &Grant) -> Result<()> {
    grant.check_expiry()
}
