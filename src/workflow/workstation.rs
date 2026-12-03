//! Grants issued by the controller for Linux bundled Codex workstations.
use anyhow::{bail, ensure, Context, Result};
pub(crate) mod candidate;
pub(crate) mod paths;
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

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Grant {
    policy: PathBuf,
    controller_state: PathBuf,
    allocation_root: PathBuf,
    authority: [(u64, u64); 2],
    executable: FileStamp,
    git_identity: Option<(u64, u64)>,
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
    let metadata = paths::root(path)
        .with_context(|| format!("inspect {}", path.display()))?
        .metadata()?;
    ensure!(
        path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o022 == 0,
        "expected a canonical directory owned by the current user at {}",
        path.display()
    );
    Ok(metadata)
}

fn regular(path: &Path) -> Result<fs::Metadata> {
    let metadata = paths::absolute(path)
        .with_context(|| format!("inspect {}", path.display()))?
        .metadata()?;
    ensure!(
        path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
            && metadata.is_file()
            && metadata.nlink() == 1,
        "expected a canonical unaliased regular file at {}",
        path.display()
    );
    Ok(metadata)
}

fn executable(path: &Path) -> Result<FileStamp> {
    let metadata = regular(path)?;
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

fn check_policy_layout(policy: &Policy, policy_path: &Path) -> Result<()> {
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
        check_policy_layout(&definition, policy)?;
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
            executable: executable(&seat.codex)?,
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
        grant.check_report(report)?;
        grant.check_paths(state)?;
        grant.check_task(Path::new(row["task"].as_str().context("missing task")?))?;
        grant.check_domain(true)?;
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
            grant.report_name(Path::new(row["report"].as_str().context("missing report")?))?;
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
    pub(crate) fn recheck(&self, state: &Path, generation: &Value) -> Result<()> {
        self.check_expiry()?;
        let current = || -> Result<()> {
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
            ensure!(
                identities(&self.seat)? == self.directories,
                "workstation directories were replaced"
            );
            self.check_paths(state)?;
            self.check_domain(false)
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

    fn check_paths(&self, state: &Path) -> Result<()> {
        ensure!(
            state == self.controller_state
                && self.authority
                    == [
                        paths::identity(&directory(state)?),
                        paths::identity(&directory(&self.allocation_root)?),
                    ],
            "workstation controller or allocation root changed"
        );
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
        ensure!(
            sensitive.iter().all(|path| !overlaps(self.codex(), path)),
            "workstation Codex binary overlaps controller state or policy"
        );
        ensure!(
            executable(self.codex())? == self.executable,
            "scoped executable was replaced"
        );
        if let Some(git) = self.git_read() {
            ensure!(
                !protected_mount(git) && sensitive.iter().all(|path| !overlaps(git, path)),
                "workstation Git directory overlaps protected state"
            );
            ensure!(
                Some(paths::identity(&directory(git)?)) == self.git_identity,
                "workstation Git directory was replaced"
            );
            self.check_git_link(git)?;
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
        ensure!(
            !mounts.contains(&self.allocation_root)
                && !mounts.contains(&self.allocation_root.join(&self.seat.id)),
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
                !mounts.iter().any(|point| point.starts_with(root)),
                "workstation directory is or contains another mount at {}",
                root.display()
            );
        }
        Ok(())
    }

    fn check_git_link(&self, git: &Path) -> Result<()> {
        let cwd = paths::root(self.cwd())?;
        let marker = paths::child(&cwd, Path::new(".git"))?;
        let text = paths::read_regular(&marker, 4096)?;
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

    pub(crate) fn check_mounted(&self) -> Result<()> {
        ensure!(
            identities(&self.seat)? == self.directories,
            "mounted workstation directories changed"
        );
        if let Some(git) = self.git_read() {
            ensure!(
                Some(paths::identity(&directory(git)?)) == self.git_identity,
                "mounted shared Git directory changed"
            );
            self.check_git_link(git)?;
        }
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
            if old == *self {
                continue;
            }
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

pub(super) fn bind_create(row: &mut Value, mut receipt: Value) {
    for key in ["dispatch", "attempt", "round", "scope"] {
        receipt[key] = row[key].clone();
    }
    row["backendHandle"] = receipt["ticket"].clone();
    if receipt["result"] == "definitely-not-sent" {
        row["worker"] = json!({"state":"not_started","exit_code":null,"signal":null});
    }
    row["create"] = receipt;
}

pub(super) fn initial_replay(mut row: Value) -> Value {
    if let Some(data) = row.as_object_mut() {
        data.remove(super::controller::CALLBACK_HASH);
        data.remove(super::controller::CALLBACK_REF_HASH);
        data.insert("duplicate".into(), json!(true));
    }
    row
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
    let file = match fs::File::open(&claim) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if serde_json::from_reader::<_, Grant>(file)? != grant {
        return Ok(false);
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
