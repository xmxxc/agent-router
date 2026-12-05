//! Grants issued by the controller for Linux bundled Codex workstations.
use anyhow::{bail, ensure, Context, Result};
pub(crate) mod candidate;
pub(crate) mod mounts;
pub(crate) mod paths;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(super) use tests::with_reply_grant;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::ErrorKind,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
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
    candidate_sha256: Option<String>,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Policy {
    controller_state: PathBuf,
    allocation_root: PathBuf,
    seats: Vec<Seat>,
}

type FileStamp = (u64, u64, i64, i64, u64);
type MountRoots<'a> = [(fs::File, &'a Path, bool); 4];
type LaunchTools = [(fs::File, PathBuf); 3];

struct VerifiedPaths<'a> {
    roots: MountRoots<'a>,
    tools: LaunchTools,
}


#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Grant {
    policy: PathBuf,
    controller_state: PathBuf,
    allocation_root: PathBuf,
    authority: [(u64, u64); 2],
    executable: FileStamp,
    git_identity: Option<(u64, u64)>,
    #[serde(default)]
    git_marker: Option<FileStamp>,
    seat: Seat,
    dispatch: String,
    owner_generation: Value,
    directories: [(u64, u64); 4],
}

fn read_claim_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let file = paths::absolute(path)?;
    let contents = paths::read_regular(&file, 1024 * 1024)?;
    Ok(serde_json::from_slice(&contents)?)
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

pub(crate) const SCAN_LIMIT: &str = "workstation_scan_limit";
pub(crate) const MAX_TREE_DEPTH: usize = 64;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ScanLimit {
    TreeEntries,
    TreeDeadline,
    SystemDepth,
    WorkstationDepth,
    CandidateDeadline,
    CandidateDepth,
    CandidateEntries,
    CandidateSize,
}

impl std::fmt::Display for ScanLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TreeEntries => "workstation tree exceeds entry limit",
            Self::TreeDeadline => "workstation tree scan exceeded its deadline",
            Self::SystemDepth => "system mount is nested too deeply",
            Self::WorkstationDepth => "workstation mount is nested too deeply",
            Self::CandidateDeadline => "review candidate check timed out",
            Self::CandidateDepth => "review candidate is nested too deeply",
            Self::CandidateEntries => "review candidate exceeds entry limit",
            Self::CandidateSize => "review candidate exceeds size limit",
        })
    }
}

impl std::error::Error for ScanLimit {}

pub(super) fn is_preflight(category: &str) -> bool {
    matches!(
        category,
        "workstation_denied"
            | "workstation_stale"
            | "workstation_path_unwritable"
            | SCAN_LIMIT
            | "workstation_unsupported"
            | "workstation_task_changed"
            | "workstation_unsubmitted"
            | "bundled_delegation_unavailable"
    )
}

fn missing_path(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == ErrorKind::NotFound)
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn directory(path: &Path) -> Result<fs::Metadata> {
    let metadata = paths::root(path)
        .with_context(|| format!("inspect {}", path.display()))?
        .metadata()?;
    check_directory(path, &metadata)?;
    Ok(metadata)
}

fn check_directory(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    ensure!(
        path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
            && metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o022 == 0,
        "expected a canonical directory owned by the current user at {}",
        path.display()
    );
    Ok(())
}

fn regular(path: &Path) -> Result<fs::Metadata> {
    let metadata = paths::absolute(path)
        .with_context(|| format!("inspect {}", path.display()))?
        .metadata()?;
    check_regular(path, &metadata)?;
    Ok(metadata)
}

fn check_regular(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    ensure!(
        path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
            && metadata.is_file()
            && metadata.nlink() == 1,
        "expected a canonical unaliased regular file at {}",
        path.display()
    );
    Ok(())
}

fn executable(path: &Path, file: &fs::File) -> Result<FileStamp> {
    let metadata = file.metadata()?;
    check_regular(path, &metadata)?;
    ensure!(
        matches!(metadata.uid(), 0) || metadata.uid() == unsafe { libc::geteuid() },
        "scoped executable has an untrusted owner"
    );
    ensure!(
        metadata.mode() & 0o111 != 0 && metadata.mode() & 0o6022 == 0,
        "scoped executable must be an executable that other users cannot edit"
    );
    Ok(paths::stamp(&metadata))
}

fn protected_mount(path: &Path) -> bool {
    [
        "/usr", "/etc", "/dev", "/proc", "/sys", "/lib", "/lib64", "/bin", "/sbin", "/run/wfc",
    ]
    .iter()
    .any(|reserved| overlaps(path, Path::new(reserved)))
}

fn read_policy(path: &Path) -> Result<Policy> {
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
    let policy: Policy = serde_json::from_reader(file.take(1024 * 1024 + 1))?;
    ensure!(
        path == policy.allocation_root.join(".wfc-policy.json"),
        "workstation policy must be in the allocation root"
    );
    directory(&policy.controller_state)?;
    directory(&policy.allocation_root)?;
    ensure!(
        !overlaps(&policy.controller_state, &policy.allocation_root),
        "controller state overlaps the workstation allocation root"
    );
    Ok(policy)
}

fn check_policy_layout(policy: &Policy, policy_path: &Path, mounts: &mounts::Snapshot) -> Result<()> {
    let (allocation, _, _) = mounts.allocation(&policy.allocation_root, &policy.controller_state)?;
    let mut roots = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    let mut directories = std::collections::BTreeSet::new();
    for seat in &policy.seats {
        ensure!(
            !seat.id.is_empty()
                && seat
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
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
                root.parent() == Some(policy.allocation_root.join(&seat.id).as_path())
                    && !protected_mount(root)
                    && !overlaps(root, policy_path)
                    && !roots.iter().any(|prior: &&Path| overlaps(prior, root)),
                "workstation root overlaps another grant or a protected path at {}",
                root.display()
            );
            match paths::child(&allocation, root.strip_prefix(&policy.allocation_root)?) {
                Ok(file) => {
                    let metadata = file.metadata()?;
                    ensure!(
                        metadata.is_dir() && directories.insert(paths::identity(&metadata)),
                        "workstation paths share or do not name a directory at {}",
                        root.display()
                    );
                }
                Err(error) if error.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == ErrorKind::NotFound) => (),
                Err(error) => return Err(error).context("open workstation root beneath its allocation"),
            }
            roots.push(root);
        }
    }
    for seat in &policy.seats {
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
        let definition = read_policy(policy)?;
        let mounts = mounts::Snapshot::read()?;
        check_policy_layout(&definition, policy, &mounts)?;
        ensure!(
            state == definition.controller_state,
            "policy belongs to a different controller state"
        );
        let authority = [
            paths::identity(&directory(state)?),
            paths::identity(&directory(&definition.allocation_root)?),
        ];
        let mut matches = definition.seats.into_iter().filter(|seat| {
            row["scope"] == seat.scope && row["role"] == seat.role && cwd == seat.cwd
        });
        let seat = matches
            .next()
            .context("no workstation is assigned to this scope, role and cwd")?;
        ensure!(matches.next().is_none(), "ambiguous workstation assignment");
        let directories = identities(&seat)?;
        let grant = Grant {
            policy: policy.to_owned(),
            controller_state: definition.controller_state,
            allocation_root: definition.allocation_root,
            authority,
            executable: executable(&seat.codex, &paths::absolute(&seat.codex)?)?,
            git_marker: git_entry(&seat.cwd)?
                .as_ref()
                .map(|file| file.metadata().map(|meta| paths::stamp(&meta)))
                .transpose()?,
            git_identity: seat
                .git_read
                .as_ref()
                .map(|git| Ok::<_, anyhow::Error>(paths::identity(&directory(git)?)))
                .transpose()?,
            seat,
            dispatch: row["dispatch"]
                .as_str()
                .context("missing dispatch")?
                .to_owned(),
            owner_generation,
            directories,
        };
        grant.check_expiry()?;
        grant.check_report(report)?;
        grant.check_paths(state, &mounts)?;
        mounts.system_sources(&[state, &grant.allocation_root])?;
        grant.check_task(Path::new(row["task"].as_str().context("missing task")?))?;
        grant.check_domain(true)?;
        Ok(grant)
    };
    issue().map_err(|error| {
        if error.is::<Preflight>() {
            error
        } else {
            failure("workstation_denied", format!("{error:#}"))
        }
    })
}

fn git_entry(cwd: &Path) -> Result<Option<fs::File>> {
    match paths::child(&paths::root(cwd)?, Path::new(".git")) {
        Ok(file) => {
            let meta = file.metadata()?;
            ensure!(
                meta.is_dir() || (meta.is_file() && meta.nlink() == 1),
                "expected a Git directory or an unaliased Git pointer"
            );
            Ok(Some(file))
        }
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).context("open verified workstation Git entry"),
    }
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
            grant.report_name(Path::new(row["report"].as_str().context("missing report")?))?;
            Ok(grant)
        })
        .transpose()
}

impl Grant {
    pub(crate) fn host_mount_sources(
        &self, wfc_destination: &Path, codex_destination: &Path,
    ) -> Result<(fs::File, Vec<(fs::File, PathBuf, bool)>)> {
        let mounts = mounts::Snapshot::read()?;
        let mut sources: Vec<_> = mounts
            .system_sources(&[&self.controller_state, &self.allocation_root])?
            .into_iter()
            .map(|(file, path)| (file, path, false))
            .collect();
        sources.extend(self.mount_roots(&mounts)?.map(|(file, path, writable)| {
            (file, path.to_owned(), writable)
        }));
        if let Some(path) = self.git_read() {
            sources.push((self.checked_git_read(path, &mounts)?, path.to_owned(), false));
        }
        let [(launcher, _), (wfc, _), (codex, _)] = self.checked_tools(&mounts)?;
        sources.push((wfc, wfc_destination.to_owned(), false));
        sources.push((codex, codex_destination.to_owned(), false));
        Ok((launcher, sources))
    }

    fn checked_tools(&self, mounts: &mounts::Snapshot) -> Result<LaunchTools> {
        let launcher_path = PathBuf::from(mounts::BWRAP);
        let launcher = paths::absolute(&launcher_path).map_err(|error| {
            if missing_path(&error) {
                failure("workstation_unsupported", "missing workstation isolation launcher /usr/bin/bwrap")
            } else {
                error
            }
        })?;
        let wfc_path = env::current_exe()?;
        let wfc = fs::File::open("/proc/self/exe")?;
        let installed = launcher.metadata()?;
        let bin_dir = paths::root(Path::new("/usr/bin"))?.metadata()?;
        ensure!(
            installed.is_file() && installed.mode() & 0o111 != 0
                && (installed.mode() | bin_dir.mode()) & 0o022 == 0
                && installed.uid() == bin_dir.uid(),
            "untrusted workstation launcher at {}", launcher_path.display()
        );
        // WFC is the already-verified running controller executable. Its
        // descriptor also has to lie outside every writable grant.
        let running = wfc.metadata()?;
        ensure!(
            running.is_file() && running.mode() & 0o111 != 0 && running.mode() & 0o002 == 0,
            "untrusted running WFC executable at {}", wfc_path.display()
        );
        let codex = paths::absolute(self.codex())?;
        ensure!(
            executable(self.codex(), &codex)? == self.executable,
            "scoped executable was replaced"
        );
        let private = [self.controller_state.as_path(), self.allocation_root.as_path()];
        let tools = [(launcher, launcher_path), (wfc, wfc_path), (codex, self.codex().to_owned())];
        mounts.check_tool_sources(&tools, &private)?;
        Ok(tools)
    }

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

    pub(super) fn sessions(&self) -> Result<fs::File> {
        let runtime = paths::root(self.runtime())?;
        ensure!(
            paths::identity(&runtime.metadata()?) == self.directories[2],
            "runtime directory was replaced"
        );
        let sessions = paths::child(&runtime, Path::new("codex/sessions"))?;
        ensure!(
            sessions.metadata()?.is_dir(),
            "Codex sessions is not a workstation directory"
        );
        Ok(sessions)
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
    fn recheck(
        &self, state: &Path, generation: &Value, mounts: &mounts::Snapshot,
    ) -> Result<VerifiedPaths<'_>> {
        self.check_expiry()?;
        let current = || -> Result<_> {
            ensure!(
                generation == &self.owner_generation,
                "workstation belongs to a different scope owner generation"
            );
            ensure!(
                {
                    let policy = read_policy(&self.policy)?;
                    policy.controller_state == self.controller_state
                        && policy.allocation_root == self.allocation_root
                        && policy.seats.iter().any(|seat| seat == &self.seat)
                },
                "workstation permission was withdrawn or changed"
            );
            let paths = self.check_paths(state, mounts)?;
            self.check_domain(false)?;
            Ok(paths)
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
        self.recheck(state, &owner["generation"], &mounts::Snapshot::read()?)?;
        self.check_claim(state, false)
    }

    pub(super) fn lock_seat(&self, state: &Path) -> Result<fs::File> {
        super::controller::lock_scope(
            state,
            &format!(
                "\0workstation-seat:{}:{}",
                self.policy.display(),
                self.seat.id
            ),
        )
    }

    fn check_domain(&self, establish: bool) -> Result<()> {
        let root = paths::root(&self.allocation_root)?;
        ensure!(
            paths::identity(&root.metadata()?) == self.authority[1],
            "allocation root was replaced"
        );
        let marker = Path::new(".wfc-controller.json");
        let expected = json!({"state": self.controller_state, "authority": self.authority});
        if establish
            && paths::child(&root, marker).is_err_and(|error| {
                error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == ErrorKind::NotFound)
            })
        {
            let pinned = paths::name(&root);
            let staging = pinned.join(format!(".wfc-domain-{}", uuid::Uuid::new_v4().simple()));
            let publish = (|| -> Result<()> {
                let file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&staging)?;
                serde_json::to_writer(&file, &expected)?;
                file.sync_all()?;
                match fs::hard_link(&staging, pinned.join(marker)) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
                    Err(error) => Err(error.into()),
                }
            })();
            let _ = fs::remove_file(staging);
            publish?;
            root.sync_all()?;
        }
        let bound = paths::child(&root, marker)?;
        let metadata = bound.metadata()?;
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o022 == 0,
            "allocation domain belongs to an untrusted writer"
        );
        let recorded: Value = serde_json::from_slice(&paths::read_regular(&bound, 16 * 1024)?)?;
        ensure!(
            recorded == expected,
            "allocation root is already bound to another controller"
        );
        Ok(())
    }

    fn checked_allocation<'a>(
        &self, mounts: &'a mounts::Snapshot,
    ) -> Result<(fs::File, mounts::Backing<'a>)> {
        let (allocation, controller, backing) =
            mounts.allocation(&self.allocation_root, &self.controller_state)?;
        ensure!(
            self.authority == [
                paths::identity(&controller.metadata()?),
                paths::identity(&allocation.metadata()?),
            ],
            "workstation controller or allocation root changed"
        );
        Ok((allocation, backing))
    }

    fn open_root(&self, allocation: &fs::File, path: &Path, index: usize) -> Result<fs::File> {
        let relative = path.strip_prefix(&self.allocation_root)?;
        let file = paths::child(allocation, relative)?;
        let meta = file.metadata()?;
        check_directory(path, &meta)?;
        ensure!(
            paths::identity(&meta) == self.directories[index],
            "workstation directory was replaced at {}",
            path.display()
        );
        Ok(file)
    }

    /// The same checked file descriptors are passed to bwrap as mount sources.
    fn mount_roots(&self, mounts: &mounts::Snapshot) -> Result<MountRoots<'_>> {
        let (allocation, _) = self.checked_allocation(mounts)?;
        Ok([
            (self.open_root(&allocation, self.cwd(), 0)?, self.cwd(), self.writes_cwd()),
            (self.open_root(&allocation, self.reports(), 1)?, self.reports(), true),
            (self.open_root(&allocation, self.runtime(), 2)?, self.runtime(), true),
            (self.open_root(&allocation, self.tasks(), 3)?, self.tasks(), false),
        ])
    }

    fn check_paths(
        &self, state: &Path, mounts: &mounts::Snapshot,
    ) -> Result<VerifiedPaths<'_>> {
        ensure!(state == self.controller_state, "workstation controller state changed");
        let roots = self.mount_roots(mounts)?;
        directory(&self.allocation_root.join(&self.seat.id))?;
        let sensitive = [state, self.policy.as_path()];
        ensure!(
            self.writes_cwd() == self.seat.candidate_sha256.is_none(),
            "review workstations require a frozen candidate SHA-256"
        );
        if let Some(digest) = self.candidate_sha256() {
            ensure!(
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "invalid frozen candidate SHA-256"
            );
        }
        for root in self.seat.roots() {
            ensure!(
                sensitive.iter().all(|path| !overlaps(root, path)),
                "workstation overlaps controller state or policy at {}",
                root.display()
            );
        }
        let tools = self.checked_tools(mounts)?;
        if let Some(git) = self.git_read() {
            ensure!(
                !protected_mount(git) && sensitive.iter().all(|path| !overlaps(git, path)),
                "workstation Git directory overlaps protected state"
            );
            self.checked_git_read(git, mounts)?;
            let marker = self
                .git_source()?
                .context("linked worktree is missing its Git pointer")?;
            self.check_git_link(git, &marker)?;
        }
        ensure!(
            !protected_mount(&self.seat.tasks)
                && sensitive
                    .iter()
                    .all(|path| !overlaps(&self.seat.tasks, path)),
            "workstation task directory overlaps protected state"
        );
        let seat = self.allocation_root.join(&self.seat.id);
        ensure!(
            !mounts.points().any(|point| point == self.allocation_root || point == seat),
            "workstation allocation is a separate mount"
        );
        for root in self
            .seat
            .roots()
            .into_iter()
            .chain([self.tasks()])
            .chain(self.git_read())
        {
            ensure!(
                !mounts.points().any(|point| point.starts_with(root)),
                "workstation directory is or contains another mount at {}",
                root.display()
            );
        }
        Ok(VerifiedPaths { roots, tools })
    }

    fn checked_git_read(&self, path: &Path, mounts: &mounts::Snapshot) -> Result<fs::File> {
        let file = paths::root(path)?;
        let metadata = file.metadata()?;
        check_directory(path, &metadata)?;
        ensure!(
            Some(paths::identity(&metadata)) == self.git_identity,
            "workstation Git directory was replaced"
        );
        mounts.check_source(path, &file, &[&self.controller_state, &self.allocation_root])
            .context("verify shared Git mount backing")?;
        Ok(file)
    }

    pub(crate) fn git_source(&self) -> Result<Option<fs::File>> {
        let file = git_entry(self.cwd())?;
        let stamp = file
            .as_ref()
            .map(|file| file.metadata().map(|meta| paths::stamp(&meta)))
            .transpose()?;
        ensure!(
            stamp == self.git_marker,
            "workstation Git entry was replaced"
        );
        Ok(file)
    }

    fn check_git_link(&self, git: &Path, marker: &fs::File) -> Result<()> {
        let text = paths::read_regular(marker, 4096)?;
        let gitdir = std::str::from_utf8(&text)?
            .trim_end()
            .strip_prefix("gitdir: ")
            .context("missing linked worktree Git directory")?;
        let gitdir = Path::new(gitdir);
        let git_root = paths::root(git)?;
        let rel = gitdir
            .strip_prefix(git)
            .context("Git source is outside the linked worktree's project")?;
        ensure!(
            !rel.as_os_str().is_empty()
                && rel.starts_with("worktrees")
                && paths::child(&git_root, rel)?.metadata()?.is_dir()
                && paths::child(&git_root, Path::new("objects"))?
                    .metadata()?
                    .is_dir(),
            "invalid shared Git source"
        );
        let metadata = paths::child(&git_root, &rel.join("commondir"))?;
        ensure!(
            std::str::from_utf8(&paths::read_regular(&metadata, 4096)?)?.trim_end() == "../..",
            "linked Git metadata names a different common directory"
        );
        Ok(())
    }

    pub(crate) fn check_mounted_binary(&self, path: &Path) -> Result<()> {
        ensure!(
            paths::stamp(&regular(path)?) == self.executable,
            "mounted Codex executable changed"
        );
        Ok(())
    }

    pub(crate) fn candidate_sha256(&self) -> Option<&str> {
        self.seat.candidate_sha256.as_deref()
    }

    pub(crate) fn check_task(&self, task: &Path) -> Result<()> {
        self.task_binding(task).map(|_| ())
    }

    pub(crate) fn task_binding(&self, task: &Path) -> Result<Value> {
        use sha2::{Digest, Sha256};
        ensure!(
            task.parent() == Some(self.seat.tasks.as_path()) && !protected_mount(task),
            "task must be directly inside the assigned workstation task directory"
        );
        let root = paths::root(self.tasks())?;
        ensure!(
            paths::identity(&root.metadata()?) == self.directories[3],
            "task directory was replaced"
        );
        let pinned = paths::child(
            &root,
            Path::new(task.file_name().context("missing task filename")?),
        )?;
        let before = pinned.metadata()?;
        ensure!(
            before.uid() == unsafe { libc::geteuid() } && before.mode() & 0o022 == 0,
            "task file must be controller-owned"
        );
        let bytes = paths::read_regular(&pinned, 2 * 1024 * 1024)?;
        ensure!(
            paths::stamp(&before) == paths::stamp(&pinned.metadata()?),
            "task changed while reading"
        );
        Ok(
            json!({"path":task,"stamp":paths::stamp(&before),"sha256":format!("{:x}",Sha256::digest(bytes))}),
        )
    }

    pub(crate) fn check_report(&self, report: &Path) -> Result<()> {
        self.report_name(report)?;
        let dir = self.report_dir()?;
        match paths::child(&dir, Path::new(report.file_name().unwrap())) {
            Ok(file) => {
                let metadata = file.metadata()?;
                ensure!(
                    metadata.is_file()
                        && metadata.nlink() == 1
                        && metadata.uid() == unsafe { libc::geteuid() },
                    "report must be a regular, unaliased file owned by the current user"
                );
            }
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == ErrorKind::NotFound) =>
            {
                ()
            }
            Err(error) => return Err(error).context("check workstation report destination"),
        }
        Ok(())
    }

    fn report_name<'a>(&self, report: &'a Path) -> Result<&'a Path> {
        ensure!(
            report.parent() == Some(self.reports()),
            "report must be directly inside the assigned workstation report directory"
        );
        Ok(Path::new(
            report.file_name().context("missing report filename")?,
        ))
    }

    fn report_dir(&self) -> Result<fs::File> {
        let dir = paths::root(self.reports())?;
        ensure!(
            paths::identity(&dir.metadata()?) == self.directories[1],
            "report directory was replaced"
        );
        Ok(dir)
    }

    pub(super) fn save_report(&self, state: &Path, report: &Path, attempt: &str) -> Result<Value> {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        ensure!(
            super::valid_identity(attempt, "a-"),
            "invalid report attempt"
        );
        let report = paths::child(&self.report_dir()?, self.report_name(report)?)?;
        ensure!(
            report.metadata()?.uid() == unsafe { libc::geteuid() },
            "wrong report owner"
        );
        let body = paths::read_regular(&report, 16 * 1024 * 1024)?;
        let sha = format!("{:x}", Sha256::digest(&body));
        let dir = state.join("workstation-reports");
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}-{attempt}-{sha}.md", self.dispatch));
        let tmp = dir.join(format!(".{}", uuid::Uuid::new_v4().simple()));
        let result = (|| -> Result<()> {
            let mut copy = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o400)
                .open(&tmp)?;
            copy.write_all(&body)?;
            copy.sync_all()?;
            match fs::hard_link(&tmp, &path) {
                Ok(()) => (),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error.into()),
            }
            super::messages::sync_directory(&dir)
        })();
        let _ = fs::remove_file(tmp);
        result?;
        Ok(json!({"path":path,"sha256":sha,"bytes":body.len()}))
    }

    pub(crate) fn check_mounted(&self) -> Result<Option<fs::File>> {
        ensure!(
            identities(&self.seat)? == self.directories,
            "mounted workstation directories changed"
        );
        let marker = if let (true, Some(expected)) = (self.writes_cwd(), self.git_marker) {
            Some(paths::readonly_git_overlay(
                &paths::root(self.cwd())?,
                expected,
            )?)
        } else {
            self.git_source()?
        };
        if let Some(git) = self.git_read() {
            ensure!(
                Some(paths::identity(&directory(git)?)) == self.git_identity,
                "mounted shared Git directory changed"
            );
            self.check_git_link(git, marker.as_ref().context("missing mounted Git entry")?)?;
        }
        Ok(marker)
    }
    fn claim_path(&self, state: &Path) -> PathBuf {
        state.join("workstations").join(format!(
            "{}.json",
            super::messages::body_hash(&self.seat.id)
        ))
    }

    pub(super) fn check_available(&self, state: &Path) -> Result<()> {
        let mounts = mounts::Snapshot::read()?;
        let roots = self.mount_roots(&mounts)?;
        let tools = self.checked_tools(&mounts)?;
        self.check_claims(state, &mounts, &roots, &tools)
    }

    pub(super) fn recheck_available(&self, state: &Path, generation: &Value) -> Result<()> {
        let mounts = mounts::Snapshot::read()?;
        let paths = self.recheck(state, generation, &mounts)?;
        self.check_claims(state, &mounts, &paths.roots, &paths.tools)
    }

    fn check_claims(
        &self, state: &Path, mounts: &mounts::Snapshot,
        roots: &MountRoots<'_>, tools: &[(fs::File, PathBuf)],
    ) -> Result<()> {
        let claims = match fs::read_dir(state.join("workstations")) {
            Ok(claims) => claims,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("check workstation assignments"),
        };
        let (allocation, backing) = self.checked_allocation(mounts)?;
        let proposed = mounts.grant_backings(roots)?;
        let tools = tools.iter()
            .map(|(file, path)| mounts.backing(path, file))
            .collect::<Result<Vec<_>>>()?;
        for claim in claims {
            let claim = claim?;
            if claim.path().extension() != Some("json".as_ref()) {
                continue;
            }
            let old: Grant = read_claim_record(&claim.path()).context("read workstation claim")?;
            if old == *self {
                continue;
            }
            if old.seat.id == self.seat.id
                || old.seat.paths().any(|old| self.seat.paths().any(|path| overlaps(old, path)))
            {
                return Err(failure(
                    "workstation_stale",
                    "workstation overlaps an existing dispatch grant",
                ));
            }
            let distinct;
            let (old_root, old_backing) = if old.allocation_root == self.allocation_root
                && old.controller_state == self.controller_state && old.authority == self.authority
            {
                (&allocation, &backing)
            } else {
                distinct = match old.checked_allocation(mounts) {
                    Ok(bound) => bound,
                    Err(error) if missing_path(&error)
                        && old.controller_state == state
                        && paths::identity(&directory(state)?) == old.authority[0]
                        && old.execution_clean(state).unwrap_or(false) => {
                        // Allocation roots are ordinary directories. Resolve
                        // the former location through the surviving parent.
                        let parent = old.allocation_root.parent().context("missing allocation parent")?;
                        let name = old.allocation_root.file_name().context("missing allocation directory name")?;
                        let (device, parent_backing) = mounts.backing(parent, &paths::root(parent)?)?;
                        let former = [(device, parent_backing.join(name))];
                        ensure!(
                            !mounts::grants_overlap(&proposed, &former)
                                && !mounts::grants_overlap(&tools, &former),
                            "workstation overlaps the backing of an existing allocation"
                        );
                        continue;
                    }
                    Err(error) => return Err(error.context("inspect existing workstation allocation")),
                };
                (&distinct.0, &distinct.1)
            };

            if mounts::grants_overlap(&tools, std::slice::from_ref(old_backing)) {
                return Err(failure(
                    "workstation_stale", "trusted workstation tool overlaps an existing allocation",
                ));
            }
            let mut missing = false;
            if old.codex() != self.codex() {
                match paths::absolute(old.codex()) {
                    Ok(file) => {
                        let source = mounts.backing(old.codex(), &file)?;
                        if mounts::grants_overlap(&[source], std::slice::from_ref(&backing)) {
                            return Err(failure(
                                "workstation_stale", "workstation allocation overlaps an existing trusted tool",
                            ));
                        }
                    }
                    Err(error) if missing_path(&error) => missing = true,
                    Err(error) => return Err(error.context("inspect existing workstation tool")),
                }
            }
            for (index, path) in old.seat.paths().enumerate() {
                // Existing grant roots cannot cross a mount. Compare the
                // backing location even when the original directory is gone.
                let relative = path.strip_prefix(&old.allocation_root)?;
                let occupied = (old_backing.0, old_backing.1.join(relative));
                if mounts::grants_overlap(&proposed, &[occupied]) {
                    return Err(failure(
                        "workstation_stale", "workstation backing overlaps an existing dispatch grant",
                    ));
                }
                ensure!(
                    !mounts.points().any(|point| point.starts_with(path)),
                    "existing workstation directory is or contains another mount at {}",
                    path.display()
                );
                match old.open_root(old_root, path, index) {
                    Ok(_) if self.directories.contains(&old.directories[index]) => {
                        return Err(failure(
                            "workstation_stale", "workstation shares an existing grant directory",
                        ));
                    }
                    Ok(_) => (),
                    Err(error) if missing_path(&error) => missing = true,
                    Err(error) => {
                        return Err(failure(
                            "workstation_stale", format!("cannot verify active workstation backing: {error:#}"),
                        ));
                    }
                }
            }
            if missing && !old.execution_clean(state).unwrap_or(false) {
                return Err(failure(
                    "workstation_stale", "missing workstation root or tool lacks verified execution cleanup",
                ));
            }
        }
        Ok(())
    }

    fn execution_clean(&self, state: &Path) -> Result<bool> {
        let Some(row) = super::assignment::public_record(&state.join("dispatches"), &self.dispatch)? else {
            return Ok(false);
        };
        let ticket = &row["create"]["ticket"];
        if on_row(&row)?.as_ref() != Some(self) || row["backendHandle"] != *ticket
            || ticket["unit"] != self.dispatch || row["create"]["result"] != "accepted"
        {
            return Ok(false);
        }
        crate::bundled::workstation_execution_clean(state, ticket)
    }

    pub(super) fn check_claim(&self, state: &Path, establish: bool) -> Result<()> {
        let claim = self.claim_path(state);
        let dir = claim
            .parent()
            .context("missing workstation assignment directory")?;
        match read_claim_record::<Grant>(&claim) {
            Ok(saved) => {
                ensure!(saved == *self, "workstation already belongs to another dispatch");
            }
            Err(error) if establish && error.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == ErrorKind::NotFound) =>
            {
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
        grant.recheck_available(state, owner_generation)?;
        grant.check_claim(state, false)?;
        ensure!(
            grant.task_binding(Path::new(row["task"].as_str().context("missing task")?))?
                == row["workstationTask"],
            "workstation task was replaced"
        );
    }
    Ok(())
}

pub(crate) fn check_worker_expiry(grant: &Grant) -> Result<()> {
    grant.check_expiry()
}

const INITIAL_OPTIONAL_FIELDS: [&str; 4] = ["executionId", "rounds", "audit", "hostSession"];

pub(super) fn bind_create(row: &mut Value, mut receipt: Value) {
    for key in ["dispatch", "attempt", "round", "scope"] {
        receipt[key] = row[key].clone();
    }
    row["backendHandle"] = receipt["ticket"].clone();
    match receipt["result"].as_str() {
        Some("definitely-not-sent") => {
            row["worker"] = json!({"state":"not_started","exit_code":null,"signal":null});
        }
        Some("uncertain") => row["worker"] = json!({"state":"unknown"}),
        _ => (),
    }
    row["create"] = receipt;
    if matches!(
        row["create"]["result"].as_str(),
        Some("accepted" | "definitely-not-sent")
    ) {
        let mut initial = json!({
            "attempt":row["attempt"],"round":row["round"],"task":row["task"],"report":row["report"],
            "create":row["create"],"worker":row["worker"],"backendHandle":row["backendHandle"],
            "workstationTask":row["workstationTask"],
        });
        for name in INITIAL_OPTIONAL_FIELDS {
            initial[name] = row[name].clone();
        }
        row["workstationInitial"] = initial;
    }
}

fn initial_attempt(row: &Value) -> Option<String> {
    let request = row["workstationRequest"].as_str()?;
    let (dispatch, attempt) = request.split_at_checked(32)?;
    (attempt.len() == 32 && row["dispatch"] == format!("d-{dispatch}"))
        .then(|| format!("a-{attempt}"))
}

pub(super) fn is_initial_attempt(row: &Value) -> bool {
    row["round"] == 1 && initial_attempt(row).is_some_and(|attempt| row["attempt"] == attempt)
}

pub(super) fn initial_result(mut row: Value, duplicate: bool) -> Value {
    if duplicate {
        let initial = row["workstationInitial"].clone();
        let expected = initial_attempt(&row);
        if expected.as_deref().is_some_and(|attempt| {
            initial["attempt"] == attempt
                && initial["round"] == 1
                && initial["create"]["attempt"] == attempt
                && initial["create"]["dispatch"] == row["dispatch"]
        }) {
            for name in [
                "attempt",
                "round",
                "task",
                "report",
                "create",
                "worker",
                "backendHandle",
                "workstationTask",
            ] {
                row[name] = initial[name].clone();
            }
            for name in INITIAL_OPTIONAL_FIELDS {
                if initial[name].is_null() {
                    row.as_object_mut().unwrap().remove(name);
                } else {
                    row[name] = initial[name].clone();
                }
            }
        } else if let Some(attempt) = expected.filter(|attempt| row["attempt"] != *attempt) {
            let original = row["rounds"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|round| round["attempt"] == attempt && round["round"] == 1)
                .cloned()
                .unwrap_or(Value::Null);
            row["attempt"] = json!(attempt);
            row["round"] = json!(1);
            row["task"] = original["task"].clone();
            row["report"] = original["report"].clone();
            row["create"] = Value::Null;
            row["worker"] = json!({"state":"unknown"});
            row["backendHandle"] = Value::Null;
            for name in INITIAL_OPTIONAL_FIELDS {
                row.as_object_mut().unwrap().remove(name);
            }
        }
    }
    let result = row["create"]["result"]
        .as_str()
        .unwrap_or("uncertain")
        .to_owned();
    if result == "uncertain" {
        row["worker"] = json!({"state":"unknown"});
    }
    let diagnostic = row["create"]["diagnostic"]
        .as_str()
        .unwrap_or(if result == "uncertain" {
            "original workstation launch awaits signed evidence"
        } else {
            ""
        })
        .to_owned();
    if let Some(data) = row.as_object_mut() {
        data.remove(super::controller::CALLBACK_HASH);
        data.remove(super::controller::CALLBACK_REF_HASH);
        data.remove("workstationInitial");
        data.insert("duplicate".into(), json!(duplicate));
        data.insert("result".into(), json!(result));
        if !diagnostic.is_empty() {
            data.insert("diagnostic".into(), json!(diagnostic));
        }
    }
    row
}

pub(super) fn request_lock(state: &Path, key: &str) -> Result<fs::File> {
    ensure!(
        key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid workstation request key"
    );
    super::controller::lock_scope(state, &format!("\0workstation:{key}"))
}

/// An intent binds any recovered backend receipt to the original request.
pub(super) fn has_launch_intent(dir: &Path, dispatch: &str, row: &Value) -> Result<bool> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(format!("{dispatch}.workstation-intent")))
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    ensure!(metadata.is_file() && metadata.len() <= 4096, "invalid workstation launch intent");
    let saved: Value = serde_json::from_reader(file)?;
    ensure!(
        saved == json!({"request":row["workstationRequest"],"dispatch":dispatch,
            "attempt":row["attempt"],"scope":row["scope"]}),
        "unverified workstation launch intent"
    );
    Ok(true)
}

/// The caller holds the request and publication locks and has authorized use.
pub(super) fn publish_recovered(
    dir: &Path, dispatch: &str, prior: &Value, receipt: Value,
) -> Result<Value> {
    ensure!(
        super::assignment::workstation_record(dir, dispatch)?.as_ref() == Some(prior),
        "workstation request changed during startup recovery"
    );
    let mut recovered = prior.clone();
    recovered.as_object_mut().context("invalid workstation request")?.remove("createPending");
    bind_create(&mut recovered, receipt);
    super::write_json(&dir.join(format!("{dispatch}.json")), &recovered, None)?;
    super::messages::sync_directory(dir)?;
    super::assignment::finish_publication(&dir.join(format!("{dispatch}.pending")))?;
    Ok(recovered)
}

pub(super) fn historically_retired(state: &Path, row: &Value) -> Result<bool> {
    if row["workstationRetired"] == true {
        return Ok(true);
    }
    archived_release(state, row)
}

fn archived_release(state: &Path, row: &Value) -> Result<bool> {
    let dispatch = row["dispatch"]
        .as_str()
        .filter(|id| super::valid_id(id))
        .context("invalid dispatch")?;
    let path = state
        .join("workstations")
        .join("retired")
        .join(format!("{dispatch}.json"));
    match read_claim_record::<Value>(&path) {
        Ok(release) => {
            ensure!(
                release["release"] == "verified-unstarted"
                    && release["grant"] == row["workstation"]
                    && release["create"] == row["create"],
                "cannot verify original workstation retirement"
            );
            Ok(true)
        }
        Err(error) if error.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == ErrorKind::NotFound) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The caller holds the original request and scope locks.
pub(super) fn retire_unsubmitted(state: &Path, row: &Value) -> Result<Option<Value>> {
    if row["round"] != 1 {
        return Ok(None);
    }
    let dir = state.join("dispatches");
    let dispatch = row["dispatch"]
        .as_str()
        .filter(|id| super::valid_id(id))
        .context("invalid dispatch")?;
    let request = row["workstationRequest"]
        .as_str()
        .context("missing workstation request")?;
    let Some((request_id, request_attempt)) = request.split_at_checked(32) else {
        bail!("invalid workstation request");
    };
    ensure!(
        dispatch == format!("d-{request_id}") && row["attempt"] == format!("a-{request_attempt}"),
        "original workstation request does not match its reservation"
    );
    let _ledger = super::messages::lock_for_publish(state)?;
    ensure!(
        super::assignment::workstation_record(&dir, dispatch)?.as_ref() == Some(row),
        "workstation assignment changed before retirement"
    );
    let mut retired = row.clone();
    if row["createPending"] == true {
        // A pending assignment can only enter the backend after its intent is
        // durable. A native unit without that intent contradicts the reservation.
        if !row["create"].is_null() || on_row(row)?.is_none() {
            return Ok(None);
        }
        for path in [
            dir.join(format!("{dispatch}.workstation-intent")),
            state.join("bundled").join(dispatch),
        ] {
            match path.symlink_metadata() {
                Err(error) if error.kind() == ErrorKind::NotFound => (),
                Ok(_) => return Ok(None),
                Err(error) => return Err(error.into()),
            }
        }
        bind_create(
            &mut retired,
            json!({"result":"definitely-not-sent","category":"workstation_unsubmitted",
            "startup":"unstarted","diagnostic":"workstation reservation retired before submitting a launch intent"}),
        );
        retired.as_object_mut().unwrap().remove("createPending");
    } else if row["create"]["result"] != "definitely-not-sent"
        || !row["create"]["ticket"].is_null()
        || !row["create"]["category"].as_str().is_some_and(is_preflight)
    {
        return Ok(None);
    }
    retired["workstationRetired"] = json!(true);
    super::write_json(&dir.join(format!("{dispatch}.json")), &retired, None)?;
    super::messages::sync_directory(&dir)?;
    super::assignment::finish_publication(&dir.join(format!("{dispatch}.pending")))?;
    Ok(Some(retired))
}

// The caller has the assignment's scope lock and has authorized close.
pub(super) fn release_unstarted(state: &Path, row: &Value) -> Result<bool> {
    if row["create"]["result"] != "definitely-not-sent" {
        return Ok(false);
    }
    let Some(grant) = on_row(row)? else {
        return Ok(false);
    };
    let ticket = &row["create"]["ticket"];
    if !ticket.is_null()
        && !crate::bundled::workstation_unstarted_and_clean(state, ticket).unwrap_or(false)
    {
        return Ok(false);
    }
    if ticket.is_null() && !row["create"]["category"].as_str().is_some_and(is_preflight) {
        return Ok(false);
    }
    let _ledger = super::messages::lock_for_publish(state)?;
    let current = super::assignment::public_record(&state.join("dispatches"), &grant.dispatch)?;
    if current.as_ref() != Some(row) {
        return Ok(false);
    }
    let claim = grant.claim_path(state);
    let saved: Grant = match read_claim_record(&claim) {
        Ok(saved) => saved,
        Err(error) if error.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == ErrorKind::NotFound) => return archived_release(state, row),
        Err(error) => return Err(error),
    };
    if saved != grant {
        return archived_release(state, row);
    }
    let directory = claim.parent().context("missing workstation directory")?;
    let history = directory.join("retired");
    fs::create_dir_all(&history)?;
    super::write_json(
        &history.join(format!("{}.json", grant.dispatch)),
        &json!({"grant":grant,"release":"verified-unstarted","create":row["create"]}),
        None,
    )?;
    super::messages::sync_directory(&history)?;
    fs::remove_file(&claim)?;
    super::messages::sync_directory(directory)?;
    Ok(true)
}
