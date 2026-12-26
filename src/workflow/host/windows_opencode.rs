//! OpenCode 2.x. Create and run in the same supervised Windows Job and store.
use super::{Launch, Options};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env,
    io::Read,
    os::windows::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
};

#[derive(Debug)]
pub(crate) enum SessionFailure {
    Create,
    Mismatch,
}

impl std::fmt::Display for SessionFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Create => "OpenCode session creation failed",
            Self::Mismatch => "OpenCode session identity mismatch",
        })
    }
}

impl std::error::Error for SessionFailure {}

pub(super) fn prepare(
    options: &Options<'_>,
    row: &mut Value,
    launch: &mut Launch,
    brief: String,
) -> Result<()> {
    ensure!(
        options.effort.is_none(),
        "OpenCode 2 uses --model provider/model#variant"
    );
    let program = launch
        .argv
        .first_mut()
        .context("missing OpenCode executable")?;
    if program == "opencode" || program == "opencode.exe" {
        let path = launch
            .env
            .get("PATH")
            .and_then(Value::as_str)
            .map(Into::into)
            .or_else(|| env::var_os("PATH"))
            .unwrap_or_default();
        let exe = env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .flat_map(|dir| {
                [
                    dir.join("opencode.exe"),
                    dir.join("node_modules/@opencode/cli/bin/opencode.exe"),
                ]
            })
            .find(|file| file.is_file())
            .context(
                "OpenCode 2 executable missing; configure an absolute .exe in --launch-config",
            )?;
        *program = exe.to_str().context("non-UTF8 executable path")?.to_owned();
    }
    ensure!(
        Path::new(program).is_absolute() && program.to_ascii_lowercase().ends_with(".exe"),
        "Windows OpenCode requires an absolute .exe"
    );
    ensure!(
        launch
            .argv
            .iter()
            .skip(1)
            .all(|a| Path::new(a).is_absolute()),
        "OpenCode prefix accepts only absolute script paths"
    );
    let session = format!("ses_{}", uuid::Uuid::new_v4().simple());
    let dispatch = row["dispatch"].as_str().context("missing dispatch")?;
    let role = row["role"].as_str().unwrap_or("worker");
    let title = format!("[WFC] {role} {dispatch}");
    // Keep configuration contents (which can contain credentials) out of status.
    let settings = [
        "COMPUTERNAME",
        "USERPROFILE",
        "XDG_DATA_HOME",
        "XDG_CONFIG_HOME",
        "OPENCODE_CONFIG",
        "OPENCODE_CONFIG_DIR",
        "OPENCODE_CONFIG_CONTENT",
        "OPENCODE_DB",
    ]
    .map(|key| {
        launch
            .env
            .get(key)
            .cloned()
            .unwrap_or_else(|| json!(env::var(key).ok()))
    });
    let profile = serde_json::to_string(&(&launch.argv, settings))?;
    row["opencodeProfile"] = json!(super::super::messages::body_hash(&profile));
    row["opencodeRequest"] = json!({
        "id": session,
        "prefix": launch.argv.len(),
        "title": title,
        "questionProtocol": 1,
    });
    launch.argv.extend([
        "run".into(),
        "--standalone".into(),
        "--session".into(),
        session,
    ]);
    if let Some(model) = options.model {
        launch.argv.extend(["--model".into(), model.into()]);
    }
    if options.attach_task {
        let task = row["task"].as_str().context("missing task")?;
        launch.argv.extend(["--file".into(), task.into()]);
    }
    launch.argv.push(brief);
    Ok(())
}

// This is the only process allowed to start follow-up turns. The Job owns it
// and all its children. Retain the exact program, cwd, model, store and session.
pub(crate) fn run_turns(argv: &[std::ffi::OsString]) -> Result<i32> {
    let (program, args) = argv.split_first().context("missing OpenCode command")?;
    // Only the first turn includes the optional task attachment and opening brief.
    let prefix = match args {
        [prefix @ .., flag, _, _] if flag == "--file" => prefix,
        [prefix @ .., _] => prefix,
        [] => anyhow::bail!("missing OpenCode brief"),
    };
    let session = prefix
        .windows(2)
        .find(|pair| pair[0] == "--session")
        .and_then(|pair| pair[1].to_str())
        .context("missing OpenCode session")?;
    let mut worker = Command::new(program).args(args).spawn()?;
    loop {
        let code = worker.wait()?.code().context("missing OpenCode exit code")?;
        let Some(next) = super::super::messages::next_turn(session, code as u32, |text| {
            Command::new(program).args(prefix).arg(text).spawn()
        })?
        else {
            return Ok(code);
        };
        worker = next;
    }
}

// Called after the kernel has joined the Job. The existing kernel deadline and
// Job cleanup also cover a hung API command and its descendants.
pub(crate) fn create_session(request: &Value, argv: &[&str]) -> Result<()> {
    let binding = &request["opencodeRequest"];
    let n = binding["prefix"]
        .as_u64()
        .context("missing OpenCode prefix")? as usize;
    let cwd = Path::new(request["cwd"].as_str().context("missing cwd")?);
    let id = binding["id"].as_str().context("missing session ID")?;
    ensure!(
        n > 0 && n < argv.len() && argv[n..].starts_with(&["run", "--standalone", "--session", id]),
        "OpenCode session argument mismatch"
    );
    let body = json!({"id":id,"title":binding["title"]});
    let mut child = Command::new(argv[0])
        .args(&argv[1..n])
        .args(["api", "--standalone", "session.create", "--data"])
        .arg(body.to_string())
        .current_dir(cwd)
        .creation_flags(crate::windows_process::NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .context("missing API pipe")?
        .take(65537)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 65536 && child.wait()?.success(),
        "OpenCode session creation failed"
    );
    let response: Value = serde_json::from_slice(&bytes)?;
    let data = &response["data"];
    let directory = data["location"]["directory"]
        .as_str()
        .context("missing OpenCode directory")?;
    ensure!(
        data["id"] == id
            && data["title"] == binding["title"]
            && Path::new(directory).is_absolute()
            && Path::new(directory).canonicalize()? == cwd.canonicalize()?,
        SessionFailure::Mismatch
    );
    Ok(())
}
