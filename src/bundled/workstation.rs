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
    atomic::{AtomicBool, Ordering},
    Arc,
};

const BWRAP: &str = "/usr/bin/bwrap";
const WFC: &str = "/run/wfc/wfc";
const CODEX: &str = "/run/wfc/codex";
const CALLBACK: &str = "/run/wfc/callback.sock";
const CALLBACK_ENV: &str = "WFC_WORKSTATION_CALLBACK";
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

pub(super) fn sandbox(
    grant: &Grant,
    task: &Path,
    callback: Option<&Path>,
) -> Result<Vec<OsString>> {
    let mut args = [
        BWRAP,
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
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
    for path in [grant.reports(), grant.runtime()] {
        mount(&mut args, "--bind", path, path);
    }
    let cwd_mode = if grant.writes_cwd() {
        "--bind"
    } else {
        "--ro-bind"
    };
    mount(&mut args, cwd_mode, grant.cwd(), grant.cwd());
    let git = grant.cwd().join(".git");
    match fs::symlink_metadata(&git) {
        Ok(meta) => {
            ensure!(
                meta.is_file() || meta.is_dir(),
                "unexpected .git entry at {}",
                git.display()
            );
            mount(&mut args, "--ro-bind", &git, &git);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error).context("check worktree Git entry"),
    }
    if let Some(git) = grant.git_read() {
        mount(&mut args, "--ro-bind", git, git);
    }
    grant.check_task(task)?;
    mount(&mut args, "--ro-bind", grant.tasks(), grant.tasks());
    let exe = std::env::current_exe()?;
    grant.check_binary_path(&exe)?;
    let running = fs::metadata("/proc/self/exe")?;
    let named = fs::metadata(&exe).context("resolve the running WFC binary")?;
    ensure!(
        (running.dev(), running.ino()) == (named.dev(), named.ino()),
        "the running WFC binary was replaced"
    );
    mount(&mut args, "--ro-bind", &exe, Path::new(WFC));
    mount(&mut args, "--ro-bind", grant.codex(), Path::new(CODEX));
    if let Some(socket) = callback {
        mount(&mut args, "--ro-bind", socket, Path::new(CALLBACK));
        args.extend(["--setenv".into(), CALLBACK_ENV.into(), CALLBACK.into()]);
    }
    for (key, value) in [
        ("HOME", "home"),
        ("CODEX_HOME", "codex"),
        ("TMPDIR", "tmp"),
        ("XDG_RUNTIME_DIR", "xdg-runtime"),
    ] {
        args.extend([
            "--setenv".into(),
            key.into(),
            grant.runtime().join(value).into(),
        ]);
    }
    args.extend([
        "--chdir".into(),
        grant.cwd().into(),
        "--".into(),
        WFC.into(),
        "--workstation-stage".into(),
        serde_json::to_string(grant)?.into(),
    ]);
    Ok(args)
}

pub(crate) fn preflight(grant: &Grant, task: &Path) -> Result<()> {
    let preflight = || -> Result<Value> {
        let args = sandbox(grant, task, None)?;
        let output = Command::new(&args[0])
            .args(&args[1..])
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .context("run workstation isolation probe")?;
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

fn check_writable_tree(root: &Path, protected: Option<&Path>) -> Result<()> {
    let mut directories = vec![root.to_owned()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if Some(entry.path().as_path()) == protected {
                continue;
            }
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                directories.push(entry.path());
            }
            ensure!(
                !metadata.is_file() || metadata.nlink() == 1,
                "writable workstation file has hardlink aliases at {}",
                entry.path().display()
            );
        }
    }
    Ok(())
}

fn verify_mounts(grant: &Grant) -> Result<()> {
    grant.check_mounted()?;
    if grant.writes_cwd() {
        check_writable_tree(grant.cwd(), Some(&grant.cwd().join(".git")))?;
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
    for dir in [grant.reports(), grant.runtime()] {
        check_writable_tree(dir, None)?;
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

pub(crate) fn stage(args: &[OsString]) -> Result<()> {
    let (binding, codex) = args.split_first().context("missing workstation grant")?;
    let grant: Grant =
        serde_json::from_str(binding.to_str().context("invalid workstation grant")?)?;
    if codex.is_empty() {
        let result = verify_mounts(&grant);
        println!(
            "{}",
            match result {
                Ok(()) => json!({"ok":true}),
                Err(error) => json!({"error":format!("{error:#}")}),
            }
        );
        return Ok(());
    }
    verify_mounts(&grant)?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        workstation::check_worker_expiry(&grant)?;
        ensure!(
            Instant::now() < deadline,
            "workstation launch was not authorized"
        );
        if callback_request("startup-gate", &[], deadline)? == true {
            break;
        }
        thread::sleep(TICK);
    }
    Err(Command::new(CODEX).args(codex).exec()).context("start scoped Codex")
}

pub(super) struct Callback {
    stop: Arc<AtomicBool>,
    staged: Arc<AtomicBool>,
}

impl Drop for Callback {
    fn drop(&mut self) {
        // The callback process is contained in this execution's cgroup.
        // Closing or exiting the runtime shuts down the listener too.
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Callback {
    pub(super) fn wait_for_stage(&self) -> Result<()> {
        let deadline = Instant::now() + wire::FRAME;
        while !self.staged.load(Ordering::Acquire) {
            ensure!(
                Instant::now() < deadline,
                "scoped worker did not confirm its mounted paths"
            );
            thread::sleep(TICK);
        }
        Ok(())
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
        let staged = Arc::new(AtomicBool::new(false));
        let mounted = staged.clone();
        thread::Builder::new()
            .name("workstation-callback".into())
            .spawn(move || {
                while !stopping.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let mut socket = wire::Wire::new(stream);
                            if let Ok(data) = socket.read(64 * 1024, Instant::now() + wire::PREAUTH)
                            {
                                let result = (|| -> Result<Value> {
                                    authenticate(&launch, &data)?;
                                    if data["command"] == "startup-gate" {
                                        mounted.store(true, Ordering::Release);
                                        let ready = store.signed("ready").is_ok();
                                        if ready {
                                            grant.check_live_owner(&state)?;
                                        }
                                        return Ok(json!(ready));
                                    }
                                    broker(&state, &grant, &launch, &data)
                                })();
                                let answer = match result {
                                    Ok(receipt) => json!({"receipt":receipt}),
                                    Err(error) => json!({"error":format!("{error:#}")}),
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
        Ok((mount_path, Self { stop, staged }))
    }
}

fn authenticate(launch: &Value, data: &Value) -> Result<()> {
    let secret = field(launch, controller::WORKER_CALLBACK)?;
    let supplied = field(data, "callback")?;
    store::verify(secret, b"workstation-callback", supplied)
}

fn broker(state: &Path, grant: &Grant, launch: &Value, data: &Value) -> Result<Value> {
    let command = field(data, "command")?;
    ensure!(
        matches!(command, "done" | "ask"),
        "invalid workstation callback operation"
    );
    let args: Vec<String> = serde_json::from_value(data["args"].clone())?;
    ensure!(
        !args.iter().any(|arg| arg == "--owner-token"),
        "invalid workstation callback option"
    );
    if command == "done" {
        let report = args
            .windows(2)
            .find(|args| args[0] == "--report")
            .context("missing workstation callback report")?;
        grant.check_report(Path::new(&report[1]))?;
    }
    let mut child = Command::new("/proc/self/exe");
    child
        .env_clear()
        .env("WFC_STATE", state)
        .arg(command)
        .args(args)
        .stdin(Stdio::null());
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
    let output = child.output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

pub(crate) fn forward(command: &str, args: &[OsString]) -> Result<Option<Value>> {
    if std::env::var_os(CALLBACK_ENV).is_none() {
        return Ok(None);
    }
    let args = args
        .iter()
        .map(|arg| arg.to_str().context("invalid callback argument"))
        .collect::<Result<Vec<_>>>()?;
    callback_request(command, &args, Instant::now() + Duration::from_secs(30)).map(Some)
}

fn callback_request(command: &str, args: &[&str], deadline: Instant) -> Result<Value> {
    let secret =
        std::env::var(controller::WORKER_CALLBACK).context("missing workstation callback")?;
    let mut socket =
        wire::Wire::new(UnixStream::connect(CALLBACK).context("connect to workstation callback")?);
    socket.write(
        &json!({"command":command,"args":args,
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
        )
    });
    env.insert("PATH".into(), json!("/usr/bin:/bin"));
    env.insert("LANG".into(), json!("C.UTF-8"));
    env.insert("WFC_BIN".into(), json!(WFC));
}
