//! Filesystem boundary and callback transport for a scoped Codex launch.
use super::{wire, *};
use crate::workflow::{
    controller,
    workstation::{self, Grant},
};
use std::ffi::OsString;
use std::os::fd::AsRawFd;
use std::os::unix::{
    fs::{DirBuilderExt, MetadataExt},
    net::{UnixListener, UnixStream},
};
use std::sync::{
    atomic::{AtomicBool, AtomicU8, Ordering},
    Arc,
};

const BWRAP: &str = "/usr/bin/bwrap";
const WFC: &str = "/run/wfc/wfc";
const CODEX: &str = "/run/wfc/codex";
const CALLBACK: &str = "/run/wfc/callback.sock";
const CALLBACK_ENV: &str = "WFC_WORKSTATION_CALLBACK";
pub(super) const STAGE_SECRET: &str = "WFC_WORKSTATION_STAGE_SECRET";
const STAGE_PENDING: u8 = 0;
const STAGE_MOUNTED: u8 = 1;
const STAGE_ABORTED: u8 = 2;
const FILESYSTEMS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64"];
const SYSTEM_FILES: &[&str] = &[
    "/etc/ld.so.cache",
    "/etc/ssl",
    "/etc/hosts",
    "/etc/resolv.conf",
    "/etc/nsswitch.conf",
    "/etc/passwd",
    "/etc/group",
    "/etc/localtime",
];

fn mount(args: &mut Vec<OsString>, flag: &str, src: &Path, dst: &Path) {
    args.extend([flag.into(), src.into(), dst.into()]);
}

struct Sandbox {
    args: Vec<OsString>,
    sources: Vec<File>,
}

impl Sandbox {
    fn mount(&mut self, src: &Path, dst: &Path, writable: bool) -> Result<()> {
        let source = workstation::paths::absolute(src)?;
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
        Ok(())
    }

    fn command(self) -> Command {
        let mut command = Command::new(&self.args[0]);
        command.args(&self.args[1..]);
        // The descriptor options consume these explicitly named sources.
        unsafe {
            command.pre_exec(move || {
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
    let mut args = [
        BWRAP,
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
    for system in FILESYSTEMS.iter().chain(SYSTEM_FILES) {
        mount(
            &mut args,
            "--ro-bind-try",
            Path::new(system),
            Path::new(system),
        );
    }
    let mut sandbox = Sandbox {
        args,
        sources: Vec::new(),
    };
    for path in [grant.reports(), grant.runtime()] {
        sandbox.mount(path, path, true)?;
    }
    sandbox.mount(grant.cwd(), grant.cwd(), grant.writes_cwd())?;
    let git = grant.cwd().join(".git");
    match fs::symlink_metadata(&git) {
        Ok(meta) => {
            ensure!(
                meta.is_file() || meta.is_dir(),
                "unexpected .git entry at {}",
                git.display()
            );
            sandbox.mount(&git, &git, false)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error).context("check worktree Git entry"),
    }
    if let Some(git) = grant.git_read() {
        sandbox.mount(git, git, false)?;
    }
    ensure!(
        grant.task_binding(Path::new(field(task, "path")?))? == *task,
        "workstation task changed"
    );
    sandbox.mount(grant.tasks(), grant.tasks(), false)?;
    let exe = std::env::current_exe()?;
    grant.check_binary_path(&exe)?;
    let running = fs::metadata("/proc/self/exe")?;
    let named = fs::metadata(&exe).context("resolve the running WFC binary")?;
    ensure!(
        (running.dev(), running.ino()) == (named.dev(), named.ino()),
        "the running WFC binary was replaced"
    );
    sandbox.mount(&exe, Path::new(WFC), false)?;
    sandbox.mount(grant.codex(), Path::new(CODEX), false)?;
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
        let deadline = Instant::now() + TIMEOUT;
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
        return Err(workstation::failure("workstation_path_unwritable", error));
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

fn check_tree(root: &Path, protected: Option<&Path>, writable: bool) -> Result<()> {
    use workstation::paths;
    let mut directories = vec![(paths::root(root)?, root.to_owned())];
    let mut budget = 100_000usize;
    let deadline = Instant::now() + wire::FRAME;
    while let Some((directory, path)) = directories.pop() {
        for entry in paths::entries(&directory)? {
            budget = budget
                .checked_sub(1)
                .context("workstation tree exceeds entry limit")?;
            ensure!(
                Instant::now() < deadline,
                "workstation tree scan exceeded its deadline"
            );
            let entry = entry?;
            let name = entry.file_name();
            let looked_up = path.join(&name);
            if Some(looked_up.as_path()) == protected || entry.file_type()?.is_symlink() {
                continue;
            }
            let pinned = paths::child(&directory, Path::new(&name))?;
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
                directories.push((pinned, looked_up));
            }
        }
    }
    Ok(())
}

fn verify_mounts(grant: &Grant, task: &Value) -> Result<()> {
    grant.check_mounted_binary(Path::new(CODEX))?;
    ensure!(
        grant.task_binding(Path::new(field(task, "path")?))? == *task,
        "mounted workstation task changed"
    );
    grant.check_mounted()?;
    if grant.writes_cwd() {
        check_tree(grant.cwd(), Some(&grant.cwd().join(".git")), true)?;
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
    check_tree(grant.tasks(), None, false)?;
    if !grant.writes_cwd() {
        check_tree(grant.cwd(), None, false)?;
        ensure!(
            Some(workstation::candidate::hash(grant.cwd())?.as_str()) == grant.candidate_sha256(),
            "review candidate differs from the controller-frozen snapshot"
        );
    } else if grant.cwd().join(".git").is_dir() {
        check_tree(&grant.cwd().join(".git"), None, false)?;
    }
    if let Some(git) = grant.git_read() {
        check_tree(git, None, false)?;
    }
    for dir in [grant.reports(), grant.runtime()] {
        check_tree(dir, None, true)?;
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
    Ok(())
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
                Err(error) => json!({"error":format!("{error:#}")}),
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
    if verify_mounts(&grant, &task).is_err() {
        callback_request("stage-failed", json!("mount_rejected"), deadline)?;
        bail!("scoped mount verification failed");
    }
    loop {
        if workstation::check_worker_expiry(&grant).is_err() || Instant::now() >= deadline {
            let _ = callback_request(
                "stage-failed",
                json!("authorization_expired"),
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
                    json!("authorization_rejected"),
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
                json!("codex_exec_failed"),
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
        let deadline = Instant::now() + wire::FRAME * 2;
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
                                            let ready = store.signed("ready").is_ok();
                                            if ready {
                                                grant.check_live_owner(&state)?;
                                            }
                                            return Ok(json!(ready));
                                        }
                                        "stage-entered" => {
                                            store.signed("ready")?;
                                            ensure!(
                                                store.signed("codex-unstarted").is_err()
                                                    && store.signed("codex-entered").is_err(),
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
                                        "stage-failed" => {
                                            let reason = data["payload"]
                                                .as_str()
                                                .context("missing startup phase")?;
                                            ensure!(
                                                matches!(
                                                    reason,
                                                    "mount_rejected"
                                                        | "authorization_expired"
                                                        | "authorization_rejected"
                                                        | "codex_exec_failed"
                                                ) && store.signed("codex-entered").is_err()
                                                    && store.signed("codex-unstarted").is_err(),
                                                "invalid startup phase"
                                            );
                                            store.save_signed(
                                                "codex-unstarted",
                                                json!({"phase":reason}),
                                            )?;
                                            return Ok(json!(true));
                                        }
                                        _ => (),
                                    }
                                    grant.check_live_owner(&state)?;
                                    broker(&state, &launch, &data)
                                })();
                                let answer = match result {
                                    Ok(receipt) => json!({"receipt":receipt}),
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

pub(crate) fn forward(
    request: &crate::workflow::messages::ScopedCallback<&Path, &str>,
) -> Result<Option<Value>> {
    if std::env::var_os(CALLBACK_ENV).is_none() {
        return Ok(None);
    }
    callback_request(
        "callback",
        json!(request),
        Instant::now() + Duration::from_secs(30),
    )
    .map(Some)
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

pub(super) fn launch_result(store: &Store) -> Option<Value> {
    let ticket = &store.ticket;
    let ready = store.signed("ready").ok();
    if ticket["workstationProtocol"] != 1 {
        return ready
            .map(|identity| json!({"result":"accepted","ticket":ticket,"identity":identity}));
    }
    match (
        store.signed("codex-entered"),
        store.signed("codex-unstarted"),
    ) {
        (Ok(entered), Err(_)) => ready.map(|identity| {
            json!({"result":"accepted","ticket":ticket,
            "identity":identity,"startup":"codex-entered","codexProcess":entered["process"]})
        }),
        (Err(_), Ok(unstarted)) => Some(json!({"result":"definitely-not-sent","ticket":ticket,
            "startup":"unstarted","category":"workstation_startup_rejected","unstarted":unstarted,
            "diagnostic":unstarted["phase"]})),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            store.save_signed("codex-entered", json!({"process":{"pid":1234}}))?;
            let accepted = launch_result(&store).context("missing Codex exec receipt")?;
            assert_eq!(accepted["result"], "accepted");
            assert_eq!(accepted["startup"], "codex-entered");
            assert_eq!(accepted["codexProcess"]["pid"], 1234);
            store.save_signed("codex-unstarted", json!({"phase":"codex_exec_failed"}))?;
            assert!(launch_result(&store).is_none());
            Ok(())
        })();
        fs::remove_dir_all(run)?;
        result
    }
}
