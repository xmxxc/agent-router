use super::*;
use anyhow::{ensure, Result};
use std::{env, fs, os::windows::fs::OpenOptionsExt, path::Path};

const ROLE: &str = "WFC_TEST_BACKGROUND_ROLE";
const ROOT: &str = "WFC_TEST_BACKGROUND_ROOT";
const REMOVE: &str = "WFC_TEST_BACKGROUND_REMOVED";
const FIXTURE: &str = "windows_process::background_tests::background_fixture";
const ARG: &str = "scope with spaces and a \\\"quote\\\" and a slash\\";
const FIXTURE_LIMIT: Duration = Duration::from_secs(20);

fn fixture(role: &str, root: &Path) -> io::Result<Command> {
    let mut command = Command::new(env::current_exe()?);
    command
        .args(["--exact", FIXTURE, "--nocapture"])
        .env(ROLE, role)
        .env(ROOT, root);
    Ok(command)
}

#[test]
fn background_fixture() -> Result<()> {
    let Some(role) = env::var_os(ROLE) else {
        return Ok(());
    };
    let root = std::path::PathBuf::from(env::var_os(ROOT).context("fixture root")?);
    // This also bounds failure cases where an inherited pipe blocks a read.
    thread::spawn(|| {
        thread::sleep(FIXTURE_LIMIT);
        std::process::exit(124);
    });
    if role == "missing-exe" {
        check_create_failure(&root)?;
        std::process::exit(0);
    }
    if role == "worker" {
        ensure!(env::args().last().as_deref() == Some(ARG));
        ensure!(
            env::var_os(REMOVE).is_none(),
            "removed environment entry was inherited"
        );
        let mut input = io::stdin().lock();
        observe_staging(&mut input)?;
        let mut grant = [0; 2];
        input.read_exact(&mut grant)?;
        ensure!(grant == *b"01" && input.read(&mut [0])? == 0);
        writeln!(io::stderr(), "worker diagnostic")?;
        fs::write(
            root.join("ready"),
            serde_json::to_vec(&current_identity()?)?,
        )?;
        while !root.join("release").try_exists()? {
            thread::sleep(TICK);
        }
    } else {
        let mut command = fixture("worker", &root)?;
        command
            .args(["--skip", ARG])
            .env_remove(REMOVE.to_ascii_lowercase());
        let log = (role == "relay")
            .then(|| {
                fs::File::options()
                    .append(true)
                    .open(root.join("stderr.log"))
            })
            .transpose()?;
        // Exercise the real spawn and protocol with a test-owned child,
        // independently of whether the host Job permits production staging.
        let mut child = spawn_background(&command, log.as_ref())?;
        let output = BufReader::new(child.stdout.take().context("evidence stdout")?);
        let mut input = child.stdin.take().context("grant stdin")?;
        input.write_all(&[STAGING_QUERY])?;
        // The test harness prints a prelude before the staging reply.
        let evidence = output
            .lines()
            .find_map(|line| serde_json::from_str::<StagingEvidence>(&line.ok()?).ok())
            .context("fixture staging evidence")?;
        let identity = identity(child.id(), child.as_raw_handle())?;
        ensure!(identity == json!({"pid":evidence.pid,"creation":evidence.creation.to_string()}));
        println!("fixture receipt {identity}");
        io::stdout().flush()?;
        input.write_all(b"01")?;
    }
    // The protocol fixture's stdout can already be closed by its parent.
    std::process::exit(0)
}

fn capture(mut reader: impl Read + Send + 'static) -> mpsc::Receiver<io::Result<String>> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut text = String::new();
        let result = reader.read_to_string(&mut text).map(|_| text);
        let _ = send.send(result);
    });
    receive
}

#[test]
fn relay_background_capture_reaches_eof_before_worker_exit() -> Result<()> {
    check_background("relay", true)
}

#[test]
fn guardian_background_capture_reaches_eof_before_worker_exit() -> Result<()> {
    check_background("guardian", true)
}

#[test]
fn background_can_start_without_client_capture() -> Result<()> {
    check_background("relay", false)
}

#[test]
fn background_create_failure_releases_log_handle() -> Result<()> {
    let path = env::temp_dir().join(format!("wfc-background-log-{}", uuid::Uuid::new_v4()));
    // The client is isolated from the test harness's concurrent legacy spawns.
    let mut client = fixture("missing-exe", &path)?
        .stdin(Stdio::null())
        .spawn()?;
    let status = wait_for_exit(client.as_raw_handle(), 5000)?;
    if status.is_none() {
        stop_staged(&mut client)?;
    }
    if path.try_exists()? {
        fs::remove_file(path)?;
    }
    ensure!(
        status == Some(0),
        "failed-create fixture exited with {status:?}"
    );
    Ok(())
}

fn check_create_failure(path: &Path) -> Result<()> {
    let open = || {
        fs::File::options()
            .write(true)
            .create(true)
            .share_mode(0)
            .open(path)
    };
    let log = open()?;
    let command = Command::new(path.with_extension("missing.exe"));
    assert!(
        matches!(spawn_background(&command, Some(&log)), Err(e) if e.kind() == io::ErrorKind::NotFound)
    );
    drop(log);
    open()?;
    Ok(())
}

fn check_background(role: &str, capture_client: bool) -> Result<()> {
    let root = env::temp_dir().join(format!(
        "wfc background 测试 {}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir(&root)?;
    let mut worker = None;
    let verified = (|| -> Result<()> {
        if role == "relay" {
            fs::write(root.join("stderr.log"), "existing log\n")?;
        }
        let mut command = fixture(role, &root)?;
        command.stdin(Stdio::null()).env(REMOVE, "fixture");
        if capture_client {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
        } else {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let mut client = command.spawn()?;
        let stdout = client.stdout.take().map(capture);
        let stderr = client.stderr.take().map(capture);
        let status = wait_for_exit(client.as_raw_handle(), 5000)?;
        if status.is_none() {
            stop_staged(&mut client)?;
        }
        ensure!(
            status == Some(0),
            "fixture client {role} exited with {status:?}"
        );
        let deadline = Instant::now() + STAGING_LIMIT;
        let identity: Value = loop {
            if let Ok(bytes) = fs::read(root.join("ready")) {
                if let Ok(value) = serde_json::from_slice(&bytes) {
                    break value;
                }
            }
            ensure!(
                Instant::now() < deadline,
                "fixture worker never received authorization"
            );
            thread::sleep(TICK);
        };
        worker = Some(open(&identity)?.context("verify live fixture worker identity")?);
        let original = worker.as_ref().unwrap().as_raw_handle();
        ensure!(
            exit_code(original)?.is_none(),
            "fixture worker exited before EOF"
        );
        if let (Some(stdout), Some(stderr)) = (stdout, stderr) {
            let deadline = Instant::now() + Duration::from_secs(2);
            let out = stdout.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            let err = stderr.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            ensure!(
                exit_code(original)?.is_none(),
                "fixture worker exited while checking EOF"
            );
            ensure!(out.is_ok() && err.is_ok(), "{role} client capture still open with live worker {identity}: stdout EOF={}, stderr EOF={}", out.is_ok(), err.is_ok());
            let receipt = format!("fixture receipt {identity}");
            ensure!(
                out??.lines().any(|line| line == receipt),
                "missing matching client receipt"
            );
            ensure!(err??.is_empty(), "worker diagnostic reached client stderr");
        }
        if role == "relay" {
            ensure!(fs::read_to_string(root.join("stderr.log"))?
                .lines()
                .eq(["existing log", "worker diagnostic"]));
        }
        Ok(())
    })();
    let release = fs::write(root.join("release"), []);
    if let Some(worker) = worker {
        let original = worker.as_raw_handle();
        ensure!(
            wait_for_exit(original, 5000)? == Some(0),
            "fixture worker did not exit cleanly"
        );
        eprintln!(
            "{role} fixture worker {} exited 0",
            identity(unsafe { GetProcessId(original.cast()) }, original)?
        );
    }
    fs::remove_dir_all(root)?;
    release?;
    verified
}
