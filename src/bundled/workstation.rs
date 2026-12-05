//! Filesystem boundary and callback transport for a scoped Codex launch.
use super::{wire, *};
use crate::workflow::{
    controller,
    workstation::{self, Grant, ScanLimit},
};
use serde::Deserialize;
use std::collections::HashSet;
use std::ffi::OsString;
use std::os::fd::AsRawFd;
use std::os::unix::{
    fs::{DirBuilderExt, DirEntryExt, MetadataExt},
    net::{UnixListener, UnixStream},
};
use std::sync::{
    atomic::{AtomicBool, AtomicU8, Ordering},
    Arc,
};

const WFC: &str = "/run/wfc/wfc";
const CODEX: &str = "/run/wfc/codex";
const CALLBACK: &str = "/run/wfc/callback.sock";
const CALLBACK_ENV: &str = "WFC_WORKSTATION_CALLBACK";
pub(super) const STAGE_SECRET: &str = "WFC_WORKSTATION_STAGE_SECRET";
const STAGE_PENDING: u8 = 0;
const STAGE_MOUNTED: u8 = 1;
const STAGE_ABORTED: u8 = 2;
pub(super) const MOUNT_TIMEOUT: Duration = TIMEOUT;
pub(super) const BOOT_TIMEOUT: Duration = Duration::from_secs(8);
struct Sandbox {
    launcher: File,
    args: Vec<OsString>,
    sources: Vec<File>,
}

impl Sandbox {
    fn mount(&mut self, src: &Path, dst: &Path, writable: bool) -> Result<()> {
        self.mount_file(workstation::paths::absolute(src)?, dst, writable);
        Ok(())
    }

    fn mount_file(&mut self, source: File, dst: &Path, writable: bool) {
        let flag = if writable {
            "--bind-fd"
        } else {
            "--ro-bind-fd"
        };
        self.args.extend([
            flag.into(),
            source.as_raw_fd().to_string().into(),
            dst.into(),
        ]);
        self.sources.push(source);
    }

    fn command(self) -> Command {
        let mut command = Command::new(workstation::paths::name(&self.launcher));
        command.args(&self.args);
        // The descriptor options consume these explicitly named sources.
        unsafe {
            command.pre_exec(move || {
                // Retain the checked launcher until exec resolves its descriptor.
                let _launcher = &self.launcher;
                for source in &self.sources {
                    if libc::fcntl(source.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        command
    }
}

fn sandbox(grant: &Grant, task: &Value, callback: Option<&Path>) -> Result<Sandbox> {
    let (launcher, sources) = grant.host_mount_sources(Path::new(WFC), Path::new(CODEX))?;
    let args = [
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-net",
        "--unshare-uts",
        "--die-with-parent",
        "--cap-drop",
        "ALL",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    let mut sandbox = Sandbox {
        launcher,
        args,
        sources: Vec::new(),
    };
    for (source, destination, writable) in sources {
        sandbox.mount_file(source, &destination, writable);
    }
    if let Some(git) = grant.git_source()?.filter(|_| grant.writes_cwd()) {
        sandbox.mount_file(git, &grant.cwd().join(".git"), false);
    }
    ensure!(
        grant.task_binding(Path::new(field(task, "path")?))? == *task,
        "workstation task changed"
    );
    if let Some(socket) = callback {
        sandbox.mount(socket, Path::new(CALLBACK), false)?;
        sandbox
            .args
            .extend(["--setenv".into(), CALLBACK_ENV.into(), CALLBACK.into()]);
    }
    for (key, value) in [
        ("HOME", "home"),
        ("CODEX_HOME", "codex"),
        ("TMPDIR", "tmp"),
        ("XDG_RUNTIME_DIR", "xdg-runtime"),
    ] {
        sandbox.args.extend([
            "--setenv".into(),
            key.into(),
            grant.runtime().join(value).into(),
        ]);
    }
    sandbox.args.extend([
        "--chdir".into(),
        grant.cwd().into(),
        "--".into(),
        WFC.into(),
        "--workstation-stage".into(),
        serde_json::to_string(grant)?.into(),
        serde_json::to_string(task)?.into(),
    ]);
    Ok(sandbox)
}

pub(crate) fn isolate(args: &[OsString]) -> Result<()> {
    let [grant, task, socket, codex @ ..] = args else {
        bail!("missing scoped launch specification")
    };
    let grant: Grant =
        serde_json::from_str(grant.to_str().context("invalid workstation binding")?)?;
    let task: Value = serde_json::from_str(task.to_str().context("invalid workstation task")?)?;
    let mut sandbox = sandbox(&grant, &task, Some(Path::new(socket)))?;
    sandbox.args.extend_from_slice(codex);
    Err(sandbox.command().exec()).context("enter workstation namespaces")
}

pub(crate) fn preflight(grant: &Grant, task_binding: &Value) -> Result<()> {
    let preflight = || -> Result<Value> {
        let mut child = sandbox(grant, task_binding, None)?
            .command()
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .context("run workstation isolation probe")?;
        let deadline = Instant::now() + MOUNT_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(TICK),
                result => {
                    // This child owns the process group created above.
                    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                    let _ = child.wait();
                    result.context("wait for workstation probe")?;
                    bail!("workstation isolation probe exceeded its deadline");
                }
            }
        }
        let output = child.wait_with_output()?;
        ensure!(
            output.status.success(),
            "workstation isolation probe exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(serde_json::from_slice(&output.stdout).context("missing workstation probe result")?)
    };
    let answer = preflight()
        .map_err(|error| workstation::failure("workstation_unsupported", format!("{error:#}")))?;
    if let Some(error) = answer["error"].as_str() {
        let category = if answer["category"] == workstation::SCAN_LIMIT {
            workstation::SCAN_LIMIT
        } else {
            "workstation_path_unwritable"
        };
        return Err(workstation::failure(category, error));
    }
    ensure!(answer["ok"] == true, "invalid workstation probe result");
    Ok(())
}

fn scratch(path: &Path) -> Result<()> {
    let probe = path.join(format!(".wfc-write-{}", fresh()));
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&probe)
        .with_context(|| format!("create a temporary file in {}", path.display()))?;
    drop(file);
    fs::remove_file(&probe).with_context(|| format!("remove temporary file in {}", path.display()))
}

struct Scan {
    remaining: usize,
    deadline: Instant,
}

impl Scan {
    fn entry(&mut self) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or(ScanLimit::TreeEntries)?;
        self.check_deadline()
    }

    fn check_deadline(&self) -> Result<()> {
        ensure!(Instant::now() < self.deadline, ScanLimit::TreeDeadline);
        Ok(())
    }

    fn check_depth(depth: usize, limit: ScanLimit) -> Result<()> {
        ensure!(depth <= workstation::MAX_TREE_DEPTH, limit);
        Ok(())
    }

    fn system_dirs(&mut self) -> Result<()> {
        use workstation::paths;
        let mut roots = Vec::new();
        for &path in workstation::mounts::SYSTEM_DIRS {
            let dir = match paths::root(Path::new(path)) {
                Ok(dir) => dir,
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|io| io.kind() == io::ErrorKind::NotFound) =>
                {
                    continue;
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("open system mount {path}"))
                }
            };
            let identity = paths::identity(&dir.metadata()?);
            roots.push((path, dir, identity));
        }
        let mut pending_roots: HashSet<_> =
            roots.iter().map(|(_, _, identity)| *identity).collect();
        for (path, dir, identity) in roots {
            if pending_roots.remove(&identity) {
                let (device, _) = identity;
                self.system_tree(&dir, device, &mut pending_roots, 0)
                    .with_context(|| format!("scan system mount {path}"))?;
                self.check_deadline()?;
            }
        }
        Ok(())
    }

    // Keep one pinned directory and iterator per ancestor. On merged-/usr
    // hosts, separately mounted roots like /bin can also appear under /usr.
    // Only stat a child when its inode could match one of those roots.
    fn system_tree(
        &mut self,
        dir: &File,
        device: u64,
        pending_roots: &mut HashSet<(u64, u64)>,
        depth: usize,
    ) -> Result<()> {
        use workstation::paths;
        Self::check_depth(depth, ScanLimit::SystemDepth)?;
        // read_dir requires a directory, and the descriptor pins the object.
        for entry in fs::read_dir(paths::name(dir))? {
            self.entry()?;
            let entry = entry?;
            let kind = entry.file_type()?;
            ensure!(
                kind.is_file() || kind.is_dir() || kind.is_symlink(),
                "unexpected IPC or device node in system mount"
            );
            if kind.is_dir() {
                let child = paths::child(dir, Path::new(&entry.file_name()))?;
                // The entry inode is a hint. Remove an alias only after checking
                // the device and inode of the opened child descriptor.
                if pending_roots.contains(&(device, entry.ino())) {
                    pending_roots.remove(&paths::identity(&child.metadata()?));
                }
                self.system_tree(&child, device, pending_roots, depth + 1)?;
            }
        }
        Ok(())
    }

    fn tree(&mut self, root: &Path, protected: Option<&Path>, writable: bool) -> Result<()> {
        let directory = workstation::paths::root(root)?;
        self.pinned_tree(&directory, root, protected, writable, 0)
            .with_context(|| format!("scan workstation mount {}", root.display()))
    }

    fn pinned_tree(
        &mut self,
        directory: &File,
        path: &Path,
        protected: Option<&Path>,
        writable: bool,
        depth: usize,
    ) -> Result<()> {
        use workstation::paths;
        Self::check_depth(depth, ScanLimit::WorkstationDepth)?;
        for entry in paths::entries(directory)? {
            self.entry()?;
            let entry = entry?;
            let name = entry.file_name();
            let looked_up = path.join(&name);
            if Some(looked_up.as_path()) == protected || entry.file_type()?.is_symlink() {
                continue;
            }
            let pinned = paths::child(directory, Path::new(&name))?;
            let metadata = pinned.metadata()?;
            ensure!(
                metadata.is_dir() || metadata.is_file(),
                "unsupported workstation file type at {}",
                looked_up.display()
            );
            ensure!(
                !writable || !metadata.is_file() || metadata.nlink() == 1,
                "writable workstation file has hardlink aliases at {}",
                looked_up.display()
            );
            if metadata.is_dir() {
                self.pinned_tree(&pinned, &looked_up, protected, writable, depth + 1)?;
            }
        }
        Ok(())
    }
}

fn verify_mounts(grant: &Grant, task: &Value) -> Result<()> {
    let mut scan = Scan {
        remaining: 750_000,
        deadline: Instant::now() + MOUNT_TIMEOUT - Duration::from_secs(1),
    };
    scan.system_dirs()?;
    grant.check_mounted_binary(Path::new(CODEX))?;
    ensure!(
        grant.task_binding(Path::new(field(task, "path")?))? == *task,
        "mounted workstation task changed"
    );
    let marker = grant.check_mounted()?;
    if grant.writes_cwd() {
        scan.tree(grant.cwd(), Some(&grant.cwd().join(".git")), true)?;
        scratch(grant.cwd())?;
    } else {
        let probe = grant.cwd().join(format!(".wfc-readonly-{}", fresh()));
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&probe)
        {
            Err(error) if error.raw_os_error() == Some(libc::EROFS) => (),
            Ok(_) => {
                fs::remove_file(probe)?;
                bail!("candidate is writable");
            }
            Err(error) => return Err(error).context("verify the candidate's read-only mount"),
        }
    }
    // Read-only mounts can still carry filesystem sockets and device nodes.
    scan.tree(grant.tasks(), None, false)?;
    if !grant.writes_cwd() {
        scan.tree(grant.cwd(), None, false)?;
        ensure!(
            Some(workstation::candidate::hash_until(grant.cwd(), scan.deadline)?.as_str())
                == grant.candidate_sha256(),
            "review candidate differs from the controller-frozen snapshot"
        );
    } else if let Some(marker) = marker {
        if marker.metadata()?.is_dir() {
            scan.pinned_tree(&marker, &grant.cwd().join(".git"), None, false, 0)?;
        }
    }
    if let Some(git) = grant.git_read() {
        scan.tree(git, None, false)?;
    }
    for dir in [grant.reports(), grant.runtime()] {
        scan.tree(dir, None, true)?;
        scratch(dir)?;
    }
    for name in ["home", "codex", "tmp", "xdg-runtime"] {
        let path = grant.runtime().join(name);
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error).with_context(|| format!("create {}", path.display())),
        }
        let stat = fs::symlink_metadata(&path)?;
        ensure!(
            stat.is_dir() && stat.uid() == unsafe { libc::geteuid() } && stat.mode() & 0o077 == 0,
            "scoped Codex state must be private at {}",
            path.display()
        );
        scratch(&path)?;
    }
    scan.check_deadline()
}

fn mount_rejection(error: &anyhow::Error) -> Value {
    let errno = error
        .downcast_ref::<io::Error>()
        .and_then(io::Error::raw_os_error);
    let mut payload = json!({"phase":"mount_rejected","errno":errno});
    if let Some(limit) = error.downcast_ref::<ScanLimit>() {
        payload["scanLimit"] = json!(limit);
    }
    payload
}

fn mount_scan_limit(evidence: &Value) -> Option<ScanLimit> {
    if evidence["phase"] == "mount_rejected" {
        return ScanLimit::deserialize(&evidence["scanLimit"]).ok();
    }
    None
}

pub(crate) fn stage(args: &[OsString]) -> Result<std::process::ExitCode> {
    let (binding, tail) = args.split_first().context("missing workstation grant")?;
    let (task, codex) = tail
        .split_first()
        .context("missing workstation task binding")?;
    let task: Value =
        serde_json::from_str(task.to_str().context("invalid workstation task binding")?)?;
    let grant: Grant =
        serde_json::from_str(binding.to_str().context("invalid workstation grant")?)?;
    if codex.is_empty() {
        let result = verify_mounts(&grant, &task);
        println!(
            "{}",
            match result {
                Ok(()) => json!({"ok":true}),
                Err(error) => {
                    let category = if error.is::<ScanLimit>() {
                        Some(workstation::SCAN_LIMIT)
                    } else {
                        error
                            .downcast_ref::<workstation::Preflight>()
                            .map(|failure| failure.category)
                    };
                    json!({"error":format!("{error:#}"),"category":category})
                }
            }
        );
        return Ok(std::process::ExitCode::SUCCESS);
    }
    // The launched process runs under the same UID inside the namespace.
    // Keep the stage's distinct authorization capability out of its procfs.
    ensure!(
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) } == 0,
        "protect workstation stage identity"
    );
    let deadline = Instant::now() + TIMEOUT;
    if let Err(error) = verify_mounts(&grant, &task) {
        callback_request("stage-failed", mount_rejection(&error), deadline)?;
        bail!("scoped mount verification failed");
    }
    loop {
        if workstation::check_worker_expiry(&grant).is_err() || Instant::now() >= deadline {
            let _ = callback_request(
                "stage-failed",
                json!({"phase":"authorization_expired"}),
                Instant::now() + wire::FRAME,
            );
            bail!("workstation launch was not authorized");
        }
        match callback_request("startup-gate", Value::Null, deadline) {
            Ok(value) if value == true => break,
            Ok(_) => thread::sleep(TICK),
            Err(error) => {
                let _ = callback_request(
                    "stage-failed",
                    json!({"phase":"authorization_rejected"}),
                    Instant::now() + wire::FRAME,
                );
                return Err(error);
            }
        }
    }
    let mut command = Command::new(CODEX);
    command.args(codex).env_remove(STAGE_SECRET);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            callback_request(
                "stage-failed",
                json!({"phase":"codex_exec_failed"}),
                Instant::now() + wire::FRAME,
            )?;
            return Err(error).context("start scoped Codex");
        }
    };
    if let Err(error) = callback_request(
        "stage-entered",
        json!(child.id()),
        Instant::now() + wire::FRAME,
    ) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    use std::os::unix::process::ExitStatusExt;
    let status = child.wait()?;
    Ok(std::process::ExitCode::from(
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)) as u8,
    ))
}

pub(super) struct Callback {
    stop: Arc<AtomicBool>,
    stage: Arc<AtomicU8>,
}

impl Drop for Callback {
    fn drop(&mut self) {
        // The callback process is contained in this execution's cgroup.
        // Closing or exiting the runtime shuts down the listener too.
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Callback {
    pub(super) fn wait_for_stage(&self, store: &Store) -> Result<()> {
        let deadline = Instant::now() + MOUNT_TIMEOUT;
        loop {
            if self.stage.load(Ordering::Acquire) == STAGE_MOUNTED {
                return Ok(());
            }
            if store.signed("codex-unstarted").is_ok() {
                bail!("scoped worker did not enter Codex");
            }
            if Instant::now() >= deadline {
                if self
                    .stage
                    .compare_exchange(
                        STAGE_PENDING,
                        STAGE_ABORTED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    store.save_signed("codex-unstarted", json!({"phase":"mount_not_ready"}))?;
                    bail!("scoped worker did not confirm its mounted paths");
                }
                continue;
            }
            thread::sleep(TICK);
        }
    }

    pub(super) fn start(
        state: &Path,
        store: Arc<Store>,
        request: &Value,
        grant: Grant,
    ) -> Result<(PathBuf, Self)> {
        let directory = File::open(&store.run)?;
        // A directory descriptor keeps long state paths out of sockaddr_un.
        let socket = PathBuf::from(format!(
            "/proc/self/fd/{}/callback.sock",
            directory.as_raw_fd()
        ));
        let listener = UnixListener::bind(socket)?;
        let mount_path = store.run.join("callback.sock");
        listener.set_nonblocking(true)?;
        let state = state.to_owned();
        let launch = request["env"].clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let stage = Arc::new(AtomicU8::new(STAGE_PENDING));
        let mounted = stage.clone();
        thread::Builder::new()
            .name("workstation-callback".into())
            .spawn(move || {
                while !stopping.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let peer = peer_pid(&stream);
                            let mut socket = wire::Wire::new(stream);
                            if let Ok(data) = socket.read(64 * 1024, Instant::now() + wire::PREAUTH)
                            {
                                let result = (|| -> Result<Value> {
                                    let command = field(&data, "command")?;
                                    if command == "stage-failed" {
                                        return record_stage_failure(&store, &launch, &data);
                                    }
                                    authenticate(&launch, &data, command)?;
                                    match command {
                                        "startup-gate" => {
                                            ensure!(
                                                matches!(
                                                    mounted.compare_exchange(
                                                        STAGE_PENDING,
                                                        STAGE_MOUNTED,
                                                        Ordering::AcqRel,
                                                        Ordering::Acquire
                                                    ),
                                                    Ok(_) | Err(STAGE_MOUNTED)
                                                ),
                                                "workstation's mount wait expired"
                                            );
                                            let ready = store.signed_optional("ready")?.is_some();
                                            if ready {
                                                ensure!(
                                                    store.signed_optional("unstarted")?.is_none()
                                                        && store
                                                            .signed_optional("codex-unstarted")?
                                                            .is_none()
                                                        && store
                                                            .signed_optional("cleanup")?
                                                            .is_none(),
                                                    "workstation startup is already stopped"
                                                );
                                                grant.check_live_owner(&state)?;
                                            }
                                            return Ok(json!(ready));
                                        }
                                        "stage-entered" => {
                                            store.signed("ready")?;
                                            ensure!(
                                                store.signed_optional("codex-unstarted")?.is_none()
                                                    && store
                                                        .signed_optional("codex-entered")?
                                                        .is_none(),
                                                "conflicting Codex launch evidence"
                                            );
                                            let process = peer.and_then(|pid| {
                                                codex_process(pid, data["payload"].as_u64()?)
                                            });
                                            store.save_signed(
                                                "codex-entered",
                                                json!({"process":process}),
                                            )?;
                                            return Ok(json!(true));
                                        }
                                        _ => (),
                                    }
                                    grant.check_live_owner(&state)?;
                                    require_callback_exec(&store)?;
                                    broker(&state, &launch, &data)
                                })();
                                let answer = match result {
                                    Ok(receipt) => json!({"receipt":receipt}),
                                    Err(error) if error.is::<CallbackPending>() => {
                                        json!({"error":"workstation_start_pending"})
                                    }
                                    Err(_) => json!({"error":"workstation_callback_rejected"}),
                                };
                                let _ = socket.write(&answer, Instant::now() + wire::FRAME);
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(TICK)
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok((mount_path, Self { stop, stage }))
    }
}

fn require_callback_exec(store: &Store) -> Result<()> {
    if store.signed_optional("codex-entered")?.is_none()
        && store.signed_optional("codex-unstarted")?.is_none()
        && store.signed_optional("unstarted")?.is_none()
        && store.signed_optional("cleanup")?.is_none()
        && store.signed_optional("ready")?.is_some()
    {
        // No request was published. Let the listener process the stage's
        // exec receipt while the CLI waits and retries.
        return Err(CallbackPending.into());
    }
    ensure!(
        launch_result(store).is_some_and(|launch| launch["result"] == "accepted"),
        "workstation execution has no confirmed Codex start"
    );
    Ok(())
}

fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let mut info: libc::ucred = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of_val(&info) as libc::socklen_t;
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut info as *mut libc::ucred).cast(),
            &mut size,
        )
    };
    (status == 0 && info.pid > 0).then_some(info.pid as u32)
}

fn codex_process(stage: u32, namespace_pid: u64) -> Option<Value> {
    let children = fs::read_to_string(format!("/proc/{stage}/task/{stage}/children")).ok()?;
    for child in children.split_ascii_whitespace().take(8) {
        let pid: u32 = child.parse().ok()?;
        let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        if status.lines().any(|line| {
            line.strip_prefix("NSpid:")
                .and_then(|line| line.split_ascii_whitespace().last())
                .and_then(|last| last.parse().ok())
                == Some(namespace_pid)
        }) {
            return store::identity(pid).ok();
        }
    }
    None
}

fn credential(command: &str) -> &str {
    if matches!(command, "startup-gate" | "stage-entered" | "stage-failed") {
        STAGE_SECRET
    } else {
        controller::WORKER_CALLBACK
    }
}

fn authenticate(launch: &Value, data: &Value, command: &str) -> Result<()> {
    let secret = field(launch, credential(command))?;
    let supplied = field(data, "callback")?;
    store::verify(secret, b"workstation-callback", supplied)
}

fn record_stage_failure(store: &Store, launch: &Value, data: &Value) -> Result<Value> {
    authenticate(launch, data, "stage-failed")?;
    let payload = &data["payload"];
    let phase = payload["phase"].as_str().context("missing startup phase")?;
    ensure!(
        matches!(
            phase,
            "mount_rejected"
                | "authorization_expired"
                | "authorization_rejected"
                | "codex_exec_failed"
        ) && store.signed_optional("codex-entered")?.is_none()
            && store.signed_optional("codex-unstarted")?.is_none(),
        "invalid startup phase"
    );
    let mut evidence = json!({"phase":phase});
    if let Some(limit) = mount_scan_limit(payload) {
        evidence["scanLimit"] = json!(limit);
    }
    if phase == "mount_rejected" {
        if let Some(errno) = payload["errno"]
            .as_u64()
            .filter(|errno| (1..=4095).contains(errno))
        {
            evidence["errno"] = json!(errno);
        }
    }
    store.save_signed("codex-unstarted", evidence)?;
    Ok(json!(true))
}

fn broker(state: &Path, launch: &Value, data: &Value) -> Result<Value> {
    ensure!(
        data["command"] == "callback",
        "invalid workstation callback operation"
    );
    let mut child = Command::new("/proc/self/exe");
    child
        .env_clear()
        .env("WFC_STATE", state)
        .arg("--workstation-callback")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(home) = std::env::var_os("HOME") {
        child.env("HOME", home);
    }
    for name in [
        controller::WORKER_CALLBACK,
        "WFC_DISPATCH",
        "WFC_ATTEMPT",
        "WFC_ROUND",
        "WFC_SCOPE",
    ] {
        child.env(name, field(launch, name)?);
    }
    let mut child = child.spawn()?;
    let input = serde_json::to_writer(
        child.stdin.take().context("missing callback pipe")?,
        &data["payload"],
    );
    let output = child.wait_with_output()?;
    input?;
    ensure!(
        output.status.success(),
        "workstation callback publisher rejected request"
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

pub(crate) fn read_callback_payload() -> Result<Vec<u8>> {
    let mut data = Vec::new();
    io::stdin().take(65537).read_to_end(&mut data)?;
    ensure!(
        data.len() <= 65536,
        "workstation callback payload exceeds its size limit"
    );
    Ok(data)
}

#[derive(Debug)]
struct CallbackPending;

impl std::fmt::Display for CallbackPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("workstation startup receipt is pending")
    }
}

impl std::error::Error for CallbackPending {}

pub(crate) fn forward(
    request: &crate::workflow::messages::ScopedCallback<&Path, &str>,
) -> Result<Option<Value>> {
    if std::env::var_os(CALLBACK_ENV).is_none() {
        return Ok(None);
    }
    let retry_until = Instant::now() + TIMEOUT;
    let deadline = Instant::now() + Duration::from_secs(30);
    let payload = json!(request);
    loop {
        match callback_request("callback", payload.clone(), deadline) {
            Err(error) if error.is::<CallbackPending>() && Instant::now() < retry_until => {
                thread::sleep(TICK)
            }
            result => return result.map(Some),
        }
    }
}

fn callback_request(command: &str, payload: Value, deadline: Instant) -> Result<Value> {
    let secret = std::env::var(credential(command)).context("missing workstation callback")?;
    let mut socket =
        wire::Wire::new(UnixStream::connect(CALLBACK).context("connect to workstation callback")?);
    socket.write(
        &json!({"command":command,"payload":payload,
        "callback":store::sign(&secret, b"workstation-callback")}),
        Instant::now() + wire::FRAME,
    )?;
    let answer = socket.read(wire::LIMIT, deadline)?;
    if let Some(error) = answer["error"].as_str() {
        if error == "workstation_start_pending" {
            return Err(CallbackPending.into());
        }
        bail!("{error}");
    }
    Ok(answer
        .get("receipt")
        .context("missing workstation callback receipt")?
        .clone())
}

pub(super) fn scoped_environment(env: &mut serde_json::Map<String, Value>) {
    env.retain(|key, _| {
        matches!(
            key.as_str(),
            "WFC_DISPATCH"
                | "WFC_REPORT"
                | "WFC_ROLE"
                | "WFC_ROUND"
                | "WFC_SCOPE"
                | "WFC_TASK"
                | "WFC_ATTEMPT"
                | "WFC_WORKER_CALLBACK"
                | STAGE_SECRET
        )
    });
    env.insert("PATH".into(), json!("/usr/bin:/bin"));
    env.insert("LANG".into(), json!("C.UTF-8"));
    env.insert("WFC_BIN".into(), json!(WFC));
}

pub(super) fn pending_phase(store: &Store) -> Option<&'static str> {
    if store.signed_optional("ready").ok()?.is_some() {
        return Some("authorized");
    }
    let prepared = store.signed_optional("prepared").ok()??;
    match store.startup_decision(&prepared).ok()? {
        None => Some("mounted"),
        Some(store::StartupDecision::Aborted) => Some("aborted-awaiting-cleanup"),
        Some(store::StartupDecision::Ready) => None,
    }
}

pub(super) fn launch_result(store: &Store) -> Option<Value> {
    let ticket = &store.ticket;
    let ready = store.signed_optional("ready").ok()?;
    if ticket["workstationProtocol"] != 1 {
        return ready
            .map(|identity| json!({"result":"accepted","ticket":ticket,"identity":identity}));
    }
    let entered = store.signed_optional("codex-entered").ok()?;
    let unstarted = store.signed_optional("codex-unstarted").ok()?;
    let native_unstarted = store.signed_optional("unstarted").ok()?;
    let cleanup = store.signed_optional("cleanup").ok()?;
    let proof = if cleanup.is_some() {
        Some(store.proof().ok()?)
    } else {
        None
    };
    match (ready, entered, unstarted, native_unstarted) {
        (Some(identity), Some(entered), None, None) => {
            Some(json!({"result":"accepted","ticket":ticket,
            "identity":identity,"startup":"codex-entered","codexProcess":entered["process"]}))
        }
        (_, None, Some(unstarted), None) => {
            let phase = unstarted["phase"].as_str()?;
            let diagnostic = mount_scan_limit(&unstarted)
                .map(|limit| format!("{} ({limit})", workstation::SCAN_LIMIT))
                .unwrap_or_else(|| phase.to_owned());
            Some(json!({"result":"definitely-not-sent","ticket":ticket,
                "startup":"unstarted","category":"workstation_startup_rejected","unstarted":unstarted,
                "diagnostic":diagnostic,"cleanup":if proof.is_some() {"confirmed"} else {"unknown"}}))
        }
        (None, None, None, Some(info)) => {
            let reason = info["reason"].as_str()?;
            Some(
                json!({"result":"definitely-not-sent","ticket":ticket,"startup":"unstarted",
                "category":"workstation_startup_rejected","unstarted":info,"diagnostic":reason,
                "cleanup":if store.authorizes_unstarted().ok()? {"confirmed"} else {"unknown"}}),
            )
        }
        (None, None, None, None) => {
            let proof = proof?;
            let phase = match proof["state"].as_str()? {
                "startup-aborted" => "startup_aborted_before_authorization",
                // Recheck after reading the proof: a fault can also have
                // been signed against a ready identity published meanwhile.
                "faulted" if store.signed_optional("ready").ok()?.is_none()
                    && store.signed_optional("prepared").ok()?.is_none() =>
                {
                    "runtime_failed_before_authorization"
                }
                _ => return None,
            };
            Some(json!({"result":"definitely-not-sent","ticket":ticket,"startup":"unstarted",
                "category":"workstation_startup_rejected","proof":proof,"diagnostic":phase,
                "cleanup":"confirmed"}))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_mount_rejection_preserves_only_safe_scan_limit_evidence() -> Result<()> {
        let root = std::env::temp_dir().join(format!("wfc-scoped-scan-{}", fresh()));
        fs::create_dir(&root)?;
        let result = (|| -> Result<()> {
            let secret = fresh();
            let launch = json!({(STAGE_SECRET):secret,
                (controller::WORKER_CALLBACK):"worker-callback"});
            let private_path = root.join("private-tree");
            let mut leaf = private_path.clone();
            for _ in 0..=workstation::MAX_TREE_DEPTH {
                leaf.push("nested");
            }
            fs::create_dir_all(leaf)?;
            let mut scan = Scan {
                remaining: 1_000,
                deadline: Instant::now() + MOUNT_TIMEOUT,
            };
            let error = scan.tree(&private_path, None, false).unwrap_err();
            let mut rejected = mount_rejection(&error);
            assert_eq!(
                rejected,
                json!({"phase":"mount_rejected","scanLimit":"workstation_depth","errno":null})
            );
            rejected["diagnostic"] = json!(private_path);
            let cases = [
                (
                    rejected,
                    json!({"phase":"mount_rejected","scanLimit":"workstation_depth"}),
                    "workstation_scan_limit (workstation mount is nested too deeply)",
                ),
                (
                    json!({"phase":"mount_rejected","scanLimit":private_path}),
                    json!({"phase":"mount_rejected"}),
                    "mount_rejected",
                ),
                (
                    json!({"phase":"mount_rejected","errno":13}),
                    json!({"phase":"mount_rejected","errno":13}),
                    "mount_rejected",
                ),
            ];
            for (payload, evidence, diagnostic) in cases {
                let run = root.join(fresh());
                fs::create_dir(&run)?;
                let store = Store {
                    run,
                    ticket: json!({"workstationProtocol":1,"unit":fresh(),"attempt":fresh()}),
                    token: fresh(),
                };
                let send = |credential: &str| {
                    let data = json!({"command":"stage-failed","payload":payload,
                        "callback":store::sign(credential, b"workstation-callback")});
                    record_stage_failure(&store, &launch, &data)
                };
                assert!(send("worker-callback").is_err());
                assert!(launch_result(&store).is_none());
                assert_eq!(send(&secret)?, true);
                assert_eq!(store.signed("codex-unstarted")?, evidence);
                assert!(store.signed_optional("codex-entered")?.is_none());
                assert!(require_callback_exec(&store).is_err());
                let receipt = launch_result(&store).context("missing signed mount rejection")?;
                assert_eq!(receipt["unstarted"], evidence);
                assert_eq!(receipt["diagnostic"], diagnostic);
                assert_eq!(receipt["result"], "definitely-not-sent");
                assert_eq!(receipt["startup"], "unstarted");
                assert_eq!(receipt["category"], "workstation_startup_rejected");
                assert_eq!(receipt["ticket"], store.ticket);
                assert_eq!(receipt["cleanup"], "unknown");

                let identity = json!({"guardian":store::identity(std::process::id())?,
                    "containment":{"kind":"cgroup-v2","path":"/fixture","device":1,"inode":2}});
                store.save_signed("starting", identity.clone())?;
                store.save_signed(
                    "cleanup",
                    json!({
                        "state":"faulted","identity":identity,"proves":"execution-empty",
                    }),
                )?;
                let mut cleaned = receipt;
                cleaned["cleanup"] = json!("confirmed");
                assert_eq!(launch_result(&store), Some(cleaned));
            }
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }

    #[test]
    fn scoped_fault_before_ready_requires_verified_cleanup() -> Result<()> {
        for managed in [true, false] {
            check_scoped_pre_ready_fault(managed)?;
        }
        Ok(())
    }

    fn check_scoped_pre_ready_fault(managed: bool) -> Result<()> {
        let run = std::env::temp_dir().join(format!("wfc-scoped-start-{}", fresh()));
        fs::create_dir(&run)?;
        let store = Store {
            run: run.clone(),
            ticket: json!({"startupProtocol":u8::from(managed),"workstationProtocol":1}),
            token: "scoped-start-fixture".into(),
        };
        let result = (|| -> Result<()> {
            let process = json!({"pid":7,"start_ticks":5,"boot":fresh()});
            let identity = json!({"guardian":process,"service":process,
                "containment":{"kind":"cgroup-v2","path":"/fixture","device":1,"inode":2}});
            store.save_signed("starting", identity.clone())?;
            assert!(launch_result(&store).is_none());
            store.save_signed("cleanup", json!({
                "state":"faulted","identity":identity,"proves":"execution-empty",
            }))?;
            let receipt = launch_result(&store).context("missing verified pre-ready fault")?;
            assert_eq!(receipt["result"], "definitely-not-sent");
            assert_eq!(receipt["cleanup"], "confirmed");
            assert_eq!(receipt["diagnostic"], "runtime_failed_before_authorization");
            let mut proposal = identity;
            proposal["kernel"] = process.clone();
            proposal["worker"] = process;
            proposal["kernel_generation"] = json!(fresh());
            proposal["endpoint"] = json!(42);
            if managed {
                store.save_signed("prepared", proposal.clone())?;
                assert!(launch_result(&store).is_none());
                fs::remove_file(run.join("cleanup.json"))?;
                store.commit_ready(&proposal, || Ok(()))?;
            } else {
                fs::remove_file(run.join("cleanup.json"))?;
                store.save_signed("ready", proposal.clone())?;
            }
            store.save_signed("cleanup", json!({
                "state":"faulted","identity":proposal,"proves":"execution-empty",
            }))?;
            assert!(launch_result(&store).is_none());
            Ok(())
        })();
        fs::remove_dir_all(run)?;
        result
    }

    #[test]
    fn scoped_ready_remains_unconfirmed_until_the_exec_receipt() -> Result<()> {
        let run = std::env::temp_dir().join(format!("wfc-scoped-start-{}", fresh()));
        fs::create_dir(&run)?;
        let store = Store {
            run: run.clone(),
            ticket: json!({"workstationProtocol":1}),
            token: "scoped-start-fixture".into(),
        };
        let result = (|| -> Result<()> {
            assert!(launch_result(&store).is_none());
            store.save_signed("ready", json!({"worker":"mount-stage"}))?;
            assert!(launch_result(&store).is_none());
            assert!(require_callback_exec(&store)
                .unwrap_err()
                .is::<CallbackPending>());
            store.save_signed("codex-entered", json!({"process":{"pid":1234}}))?;
            let accepted = launch_result(&store).context("missing Codex exec receipt")?;
            assert_eq!(accepted["result"], "accepted");
            assert_eq!(accepted["startup"], "codex-entered");
            assert_eq!(accepted["codexProcess"]["pid"], 1234);
            require_callback_exec(&store)?;
            fs::write(run.join("codex-unstarted.json"), "{}")?;
            assert!(launch_result(&store).is_none());
            assert!(!require_callback_exec(&store)
                .unwrap_err()
                .is::<CallbackPending>());
            store.save_signed("codex-unstarted", json!({"phase":"codex_exec_failed"}))?;
            assert!(launch_result(&store).is_none());
            Ok(())
        })();
        fs::remove_dir_all(run)?;
        result
    }
}
