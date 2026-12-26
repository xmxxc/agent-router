//! Extracted PTY kernel. Private stdio protocol; lifecycle containment belongs to WFC runtime.
use anyhow::{bail, ensure, Context, Result};
use ghostty_vt::Terminal;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtyPair, PtySize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use uuid::Uuid;

enum Event {
    Command(String),
    Output(String, String, Vec<u8>),
    End(String, String, Option<String>),
    WriteComplete(Option<Value>, bool),
    Disconnect,
}

// 64 output events hold at most 512 KiB of copied PTY bytes. Backpressure
// reaches the PTY reader instead of growing an unbounded output backlog.
const EVENT_CAPACITY: usize = 64;
const WRITE_CAPACITY: usize = 32;
const INPUT_LIMIT: usize = 2 * 1024 * 1024;
pub(crate) const MAX_VIEWPORT_DIMENSION: u16 = 1000;

struct WriteRequest {
    bytes: Vec<u8>,
    response: Option<Value>,
    viewport: Option<ViewportRevision>,
}

#[derive(Clone, Copy, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
struct ViewportRevision {
    output: u64,
    resize: u64,
}

#[derive(Clone)]
struct Writer {
    tx: mpsc::SyncSender<WriteRequest>,
    overflow: Arc<AtomicBool>,
    viewport: Arc<Mutex<ViewportRevision>>,
}

impl Writer {
    fn enqueue(
        &self,
        bytes: Vec<u8>,
        response: Option<Value>,
        viewport: Option<ViewportRevision>,
    ) -> Result<()> {
        self.tx
            .try_send(WriteRequest {
                bytes,
                response,
                viewport,
            })
            .map_err(|_| anyhow::anyhow!("pty_writer_queue_full_or_closed"))
    }
}

struct Unit {
    nonce: String,
    child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    writer: Writer,
    terminal: Terminal,
    cols: u16,
    rows: u16,
    rendered_output: u64,
    exit: Option<portable_pty::ExitStatus>,
    eof: bool,
    read_error: Option<String>,
}

impl Unit {
    fn poll(&mut self) -> Result<()> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait()?;
        }
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.poll()?;
        if self.exit.is_none() {
            terminate(&mut *self.child)?;
            self.exit = Some(self.child.wait()?);
        }
        Ok(())
    }
}

impl Drop for Unit {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

// portable-pty starts the Unix command with setsid(). Constrain the signal to
// our still-live, verified group leader. Escaped groups are explicitly unsupported.
#[cfg(unix)]
fn terminate(child: &mut dyn Child) -> Result<()> {
    let pid = i32::try_from(child.process_id().context("missing child PID")?)?;
    ensure!(pid > 1, "invalid child PID");
    let group = unsafe { libc::getpgid(pid) };
    if group == pid {
        if unsafe { libc::kill(-group, libc::SIGKILL) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
    } else {
        child.kill()?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn terminate(child: &mut dyn Child) -> Result<()> {
    // No extracted Windows Job Object ownership: direct child termination only.
    child.kill()?;
    Ok(())
}

fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .with_context(|| format!("missing string {key}"))
}

fn size(v: &Value) -> Result<(u16, u16)> {
    let cols = u16::try_from(v["cols"].as_u64().context("missing cols")?)?;
    let rows = u16::try_from(v["rows"].as_u64().context("missing rows")?)?;
    ensure!(
        (1..=MAX_VIEWPORT_DIMENSION).contains(&cols)
            && (1..=MAX_VIEWPORT_DIMENSION).contains(&rows),
        "invalid size"
    );
    Ok((cols, rows))
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        cols,
        rows,
        pixel_width: 0,
        pixel_height: 0,
    }
}

#[cfg(target_os = "linux")]
fn pty_events(fd: RawFd, events: libc::c_short, timeout: libc::c_int) -> io::Result<libc::c_short> {
    let mut descriptor = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        if unsafe { libc::poll(&mut descriptor, 1, timeout) } >= 0 {
            return Ok(descriptor.revents);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(target_os = "linux")]
fn set_nonblocking_pty(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn write_pty(writer: &mut dyn Write, fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match writer.write(bytes) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let events = pty_events(fd, libc::POLLOUT, -1)?;
                if events & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn write_guarded_input(
    fd: RawFd,
    viewport: &Mutex<ViewportRevision>,
    expected: ViewportRevision,
    bytes: &[u8],
    writer: &mut dyn Write,
) -> io::Result<bool> {
    let revision = viewport.lock().unwrap();
    loop {
        // The application may have emitted a redraw while the reader waits
        // for this lock, including during an interrupted write.
        if *revision != expected
            || pty_events(fd, libc::POLLIN | libc::POLLOUT, 0).ok() != Some(libc::POLLOUT)
        {
            return Ok(false);
        }
        match writer.write(bytes) {
            Ok(written) if written == bytes.len() => return Ok(true),
            // A partial frame can occupy the draft. Never report it as a
            // viewport refusal, which promises that zero bytes were written.
            Ok(_) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => return Err(error),
        }
    }
}

fn spawn(v: &Value, tx: mpsc::SyncSender<Event>, prepared: Option<PtyPair>) -> Result<Unit> {
    let (cols, rows) = size(v)?;
    let argv = v["argv"].as_array().context("missing argv")?;
    ensure!(!argv.is_empty(), "empty argv");
    let mut args = Vec::new();
    for arg in argv {
        args.push(arg.as_str().context("argv must contain strings")?);
    }
    let mut cmd = CommandBuilder::new(args[0]);
    #[cfg(windows)]
    {
        if !v["opencodeRequest"].is_null() {
            // Keep one Job-owned worker alive between OpenCode CLI turns.
            cmd = CommandBuilder::new(std::env::current_exe()?);
            cmd.arg("--windows-opencode-turns");
            cmd.arg(args[0]);
            // Use the API child's exact environment, without registry fallbacks.
            cmd.env_clear();
            use crate::workflow::host::windows_opencode::{create_session, SessionFailure};
            create_session(v, &args).map_err(|e| {
                if e.is::<SessionFailure>() { e } else { e.context(SessionFailure::Create) }
            })?;
        }
        // The kernel already inherits the launch configuration. Portable PTY
        // supplements its base environment from the registry on Windows.
        for (key, value) in std::env::vars_os() {
            cmd.env(key, value);
        }
        if v["exactProgram"] == true {
            cmd.require_exact_program();
        }
    }
    cmd.args(&args[1..]);
    cmd.env("TERM", ghostty_vt::TERM);
    if let Some(cwd) = v["cwd"].as_str() {
        cmd.cwd(cwd);
    }
    let pair = match prepared {
        Some(pair) => pair,
        None => native_pty_system().openpty(pty_size(cols, rows))?,
    };
    let mut reader = pair.master.try_clone_reader()?;
    let mut pty_writer = pair.master.take_writer()?;
    #[cfg(target_os = "linux")]
    let readiness = {
        let fd = pair
            .master
            .as_raw_fd()
            .context("PTY master descriptor unavailable")?;
        set_nonblocking_pty(fd)?;
        // The master is still owned by `pair`. Each thread keeps the duplicate
        // alive even when the unit is being removed from the event loop.
        Arc::new(unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?)
    };
    let (write_tx, write_rx) = mpsc::sync_channel::<WriteRequest>(WRITE_CAPACITY);
    let writer = Writer {
        tx: write_tx,
        overflow: Arc::new(AtomicBool::new(false)),
        viewport: Arc::new(Mutex::new(ViewportRevision::default())),
    };
    let write_events = tx.clone();
    #[cfg(target_os = "linux")]
    let write_viewport = writer.viewport.clone();
    #[cfg(target_os = "linux")]
    let write_readiness = readiness.clone();
    thread::spawn(move || {
        while let Ok(request) = write_rx.recv() {
            // Only this thread writes the PTY. Each input/paste and terminal
            // query response is one FIFO item; their bytes cannot interleave.
            let written = match request.viewport {
                #[cfg(target_os = "linux")]
                Some(expected) => write_guarded_input(
                    write_readiness.as_raw_fd(),
                    &write_viewport,
                    expected,
                    &request.bytes,
                    &mut *pty_writer,
                ),
                #[cfg(not(target_os = "linux"))]
                Some(_) => Ok(false),
                #[cfg(target_os = "linux")]
                None => write_pty(
                    &mut *pty_writer,
                    write_readiness.as_raw_fd(),
                    &request.bytes,
                )
                .map(|()| true),
                #[cfg(not(target_os = "linux"))]
                None => pty_writer.write_all(&request.bytes).map(|()| true),
            }
            .and_then(|written| {
                if written {
                    pty_writer.flush().map(|()| true)
                } else {
                    Ok(false)
                }
            });
            let changed = written.as_ref().is_ok_and(|written| !written);
            let success = written.is_ok();
            let response = request.response.map(|mut response| {
                response["ok"] = json!(success);
                if changed {
                    response["result"] = json!({"written":false,"viewport_changed":true});
                } else if success {
                    response["result"] = json!({"written": true});
                    if let Some(revision) = request.viewport {
                        response["result"]["viewportRevision"] = json!(revision);
                    }
                } else {
                    response["error"] = json!("pty_write_failed");
                }
                response
            });
            if write_events
                .send(Event::WriteComplete(response, success))
                .is_err()
                || !success
            {
                break;
            }
        }
    });
    let mut terminal = Terminal::new(cols, rows, 1000)?;
    let reply_writer = writer.clone();
    terminal.set_write_pty_callback(move |bytes| {
        // Parsing never waits for PTY input capacity. Saturation is an explicit
        // kernel failure, observed/contained by the owning runtime.
        if reply_writer.enqueue(bytes.to_vec(), None, None).is_err() {
            reply_writer.overflow.store(true, Ordering::Release);
        }
    })?;
    let child = pair.slave.spawn_command(cmd)?;
    drop(pair.slave);
    let nonce = Uuid::new_v4().to_string();
    let unit = string(v, "unit")?.to_string();
    let output_nonce = nonce.clone();
    let read_viewport = writer.viewport.clone();
    thread::spawn(move || {
        let mut buffer = [0; 8192];
        let error = loop {
            #[cfg(target_os = "linux")]
            let result = {
                let fd = readiness.as_raw_fd();
                pty_events(fd, libc::POLLIN, -1).and_then(|events| {
                    let mut revision = read_viewport.lock().unwrap();
                    let result = match reader.read(&mut buffer) {
                        Err(error)
                            if error.kind() == io::ErrorKind::WouldBlock
                                && events & libc::POLLHUP != 0 =>
                        {
                            Ok(0)
                        }
                        result => result,
                    };
                    if !result
                        .as_ref()
                        .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
                    {
                        // Invalidate before publishing the bytes to the event loop.
                        revision.output += 1;
                    }
                    result
                })
            };
            #[cfg(not(target_os = "linux"))]
            let result = reader.read(&mut buffer);
            match result {
                Ok(0) => break None,
                Ok(n) => {
                    #[cfg(not(target_os = "linux"))]
                    {
                        read_viewport.lock().unwrap().output += 1;
                    }
                    if tx
                        .send(Event::Output(
                            unit.clone(),
                            output_nonce.clone(),
                            buffer[..n].to_vec(),
                        ))
                        .is_err()
                    {
                        return;
                    }
                }
                // Linux PTY EIO after slave closure is EOF, not lost terminal data.
                #[cfg(target_os = "linux")]
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break None,
                #[cfg(target_os = "linux")]
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => break Some(e.to_string()),
            }
        };
        read_viewport.lock().unwrap().output += 1;
        let _ = tx.send(Event::End(unit, output_nonce, error));
    });
    Ok(Unit {
        nonce,
        child,
        master: pair.master,
        writer,
        terminal,
        cols,
        rows,
        rendered_output: 0,
        exit: None,
        eof: false,
        read_error: None,
    })
}

fn handle(
    v: &Value,
    generation: &str,
    units: &mut HashMap<String, Unit>,
    prepared: &mut Option<(String, PtySize, PtyPair)>,
    tx: &mpsc::SyncSender<Event>,
) -> Result<Option<Value>> {
    ensure!(string(v, "generation")? == generation, "stale_generation");
    let name = string(v, "unit")?;
    let op = string(v, "op")?;
    if cfg!(windows) && op == "prepare-spawn" {
        ensure!(
            prepared.is_none() && !units.contains_key(name),
            "unit_exists"
        );
        let (cols, rows) = size(v)?;
        let dimensions = pty_size(cols, rows);
        let pair = native_pty_system().openpty(dimensions)?;
        *prepared = Some((name.to_owned(), dimensions, pair));
        return Ok(Some(json!({})));
    }
    if op == "spawn" {
        ensure!(!units.contains_key(name), "unit_exists");
        let pair = if let Some((unit, dimensions, _)) = prepared.as_ref() {
            let (cols, rows) = size(v)?;
            ensure!(
                unit == name && *dimensions == pty_size(cols, rows),
                "wrong prepared unit"
            );
            prepared.take().map(|(_, _, pair)| pair)
        } else {
            None
        };
        let unit = spawn(v, tx.clone(), pair)?;
        let result = json!({"nonce": unit.nonce, "pid": unit.child.process_id()});
        #[cfg(windows)]
        let result = if v["processIdentity"] == true {
            // Read creation time on the original ConPTY process handle.
            let identity = unit
                .child
                .process_id()
                .zip(unit.child.as_raw_handle())
                .and_then(|(pid, handle)| crate::windows_process::identity(pid, handle).ok());
            json!({"nonce": unit.nonce, "pid": unit.child.process_id(), "identity": identity})
        } else {
            result
        };
        units.insert(name.to_string(), unit);
        return Ok(Some(result));
    }
    let unit = units.get_mut(name).context("unknown_unit")?;
    ensure!(string(v, "nonce")? == unit.nonce, "wrong_nonce");
    unit.poll()?;
    match op {
        "read" => {
            let end = (unit.cols - 1, u32::from(unit.rows - 1));
            let mut snapshot = json!({
                "text": unit.terminal.read_text_viewport((0, 0), end, false)?,
                "screen": format!("{:?}", unit.terminal.active_screen()?),
                "cols": unit.cols, "rows": unit.rows, "eof": unit.eof, "read_error": unit.read_error,
                "exit": unit.exit.as_ref().map(|s| json!({"code": s.exit_code(), "signal": s.signal()}))
            });
            if v["styled"] == true {
                snapshot["styled"] = json!(unit.terminal.read_styled_viewport(end)?);
                snapshot["viewportRevision"] = json!(ViewportRevision {
                    output: unit.rendered_output,
                    resize: unit.writer.viewport.lock().unwrap().resize,
                });
                snapshot["guardedPaste"] = json!(cfg!(target_os = "linux"));
            }
            Ok(Some(snapshot))
        }
        "input" => {
            ensure!(unit.exit.is_none(), "unit_exited");
            let text = string(v, "text")?;
            ensure!(text.len() <= INPUT_LIMIT, "input_too_large");
            let viewport = if v["ifViewport"].is_null() {
                None
            } else {
                let paste = text.strip_prefix("\x1b[200~")
                    .and_then(|body| body.strip_suffix("\x1b[201~"))
                    .is_some_and(|body| {
                        !body.is_empty() && body.len() <= 4000 && !body.chars().any(char::is_control)
                    });
                ensure!(cfg!(target_os = "linux") && (text == "\r" || paste),
                    "guarded_input_requires_linux_enter_or_paste");
                ensure!(!unit.eof && unit.read_error.is_none(), "viewport_closed");
                Some(serde_json::from_value(v["ifViewport"].clone())?)
            };
            unit.writer.enqueue(
                text.as_bytes().to_vec(),
                Some(json!({
                    "id": v["id"], "generation": generation
                })),
                viewport,
            )?;
            // Completion arrives as an event. The parser keeps consuming output
            // while input is blocked, so bounded output backpressure cannot deadlock it.
            Ok(None)
        }

        "resize" => {
            ensure!(unit.exit.is_none(), "unit_exited");
            let (cols, rows) = size(v)?;
            let mut viewport = unit.writer.viewport.lock().unwrap();
            viewport.resize += 1;
            unit.master.resize(pty_size(cols, rows))?;
            unit.terminal.resize(cols, rows, 1, 1)?;
            unit.cols = cols;
            unit.rows = rows;
            Ok(Some(json!({"cols": cols, "rows": rows})))
        }
        "close" => {
            unit.close()?;
            units.remove(name);
            Ok(Some(json!({"closed": true})))
        }
        _ => bail!("unknown_op"),
    }
}

fn emit(value: Value) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &value)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

pub(super) fn run() -> Result<()> {
    let generation = Uuid::new_v4().to_string();
    emit(
        json!({"event": "hello", "generation": generation, "recovery": "lost", "transport": "private-stdio-ndjson", "protocol": 1, "output_queue_chunks": EVENT_CAPACITY, "output_chunk_bytes": 8192, "write_queue_items": WRITE_CAPACITY}),
    )?;
    let (tx, rx) = mpsc::sync_channel(EVENT_CAPACITY);
    let stdin_tx = tx.clone();
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            match line {
                Ok(line) => {
                    if stdin_tx.send(Event::Command(line)).is_err() {
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = stdin_tx.send(Event::Disconnect);
    });
    let mut units: HashMap<String, Unit> = HashMap::new();
    let mut prepared = None;
    while let Ok(event) = rx.recv() {
        match event {
            Event::Disconnect => break,
            Event::WriteComplete(response, success) => {
                if let Some(response) = response {
                    emit(response)?;
                }
                ensure!(success, "PTY writer failed");
            }
            Event::Output(name, nonce, bytes) => {
                if let Some(unit) = units.get_mut(&name).filter(|u| u.nonce == nonce) {
                    unit.terminal.write(&bytes);
                    unit.rendered_output += 1;
                    ensure!(
                        !unit.writer.overflow.load(Ordering::Acquire),
                        "PTY query reply queue saturated"
                    );
                }
            }
            Event::End(name, nonce, error) => {
                if let Some(unit) = units.get_mut(&name).filter(|u| u.nonce == nonce) {
                    unit.eof = true;
                    unit.read_error = error;
                }
            }
            Event::Command(line) => {
                let request = serde_json::from_str::<Value>(&line);
                let id = request.as_ref().ok().map(|v| v["id"].clone());
                #[cfg(windows)]
                let launch_operation = request.as_ref().ok().and_then(|v| match v["op"].as_str() {
                    Some("prepare-spawn") => Some("prepare Windows pseudoconsole"),
                    Some("spawn") => Some("start ConPTY worker"),
                    _ => None,
                });
                let result = request
                    .map_err(anyhow::Error::from)
                    .and_then(|v| handle(&v, &generation, &mut units, &mut prepared, &tx));
                let response = match result {
                    Ok(None) => continue,
                    Ok(Some(result)) => {
                        json!({"id": id, "generation": generation, "ok": true, "result": result})
                    }
                    #[cfg(windows)]
                    Err(error) if launch_operation.is_some() => {
                        use crate::windows_process as process;
                        let system = error.downcast_ref::<io::Error>();
                        use crate::workflow::host::windows_opencode::SessionFailure;
                        let category = match error.downcast_ref::<SessionFailure>() {
                            Some(SessionFailure::Mismatch) => "opencode_session_mismatch",
                            Some(SessionFailure::Create) => "opencode_session_failed",
                            None => process::launch_category(system),
                        };
                        json!({"id":id,"generation":generation,"ok":false,
                            "errorCategory":category,
                            "osError":system.and_then(io::Error::raw_os_error),
                            "error":process::diagnostic(launch_operation.unwrap(), system)})
                    }
                    Err(error) => {
                        json!({"id": id, "generation": generation, "ok": false, "error": error.to_string()})
                    }
                };
                emit(response)?;
            }
        }
    }
    // Dropping units closes only processes launched by this server instance.
    drop(units);
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::fd::{FromRawFd, OwnedFd};

    fn test_pty() -> Result<(File, File)> {
        let (mut master, mut slave) = (-1, -1);
        let status = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        ensure!(status == 0, "open test PTY: {}", io::Error::last_os_error());
        let master = File::from(unsafe { OwnedFd::from_raw_fd(master) });
        let slave = File::from(unsafe { OwnedFd::from_raw_fd(slave) });
        set_nonblocking_pty(master.as_raw_fd())?;
        Ok((master, slave))
    }

    #[test]
    fn guarded_writer_refuses_queued_and_unread_redraws() -> Result<()> {
        // Keep the slave open and write an application redraw without running
        // the kernel reader, so pending output cannot be hidden by scheduling.
        let (mut master, mut slave) = test_pty()?;
        let original = ViewportRevision::default();
        let revision = Mutex::new(original);
        assert!(write_guarded_input(
            master.as_raw_fd(),
            &revision,
            original,
            b"x",
            &mut io::sink(),
        )?);
        let mut short = &mut [0][..];
        assert_eq!(
            write_guarded_input(master.as_raw_fd(), &revision, original, b"xy", &mut short)
                .unwrap_err().kind(),
            io::ErrorKind::WriteZero,
        );
        slave.write_all(b"new draft")?;
        pty_events(master.as_raw_fd(), libc::POLLIN, 1000)?;
        assert!(!write_guarded_input(
            master.as_raw_fd(),
            &revision,
            original,
            b"x",
            &mut short,
        )?);
        // Once the reader takes the bytes off the master, its new revision
        // continues to fence an Enter that had already been queued.
        let mut redraw = [0; 9];
        master.read_exact(&mut redraw)?;
        assert_eq!(&redraw, b"new draft");
        revision.lock().unwrap().output += 1;
        assert!(!write_guarded_input(
            master.as_raw_fd(),
            &revision,
            original,
            b"x",
            &mut short,
        )?);
        Ok(())
    }

    #[test]
    fn guarded_writer_checks_for_a_redraw_after_interruption() -> Result<()> {
        struct InterruptedByRedraw<'a> {
            slave: Option<&'a mut File>,
            master: RawFd,
        }

        impl Write for InterruptedByRedraw<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if let Some(slave) = self.slave.take() {
                    slave.write_all(b"redraw")?;
                    assert_ne!(pty_events(self.master, libc::POLLIN, 1000)? & libc::POLLIN, 0);
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (master, mut slave) = test_pty()?;
        let original = ViewportRevision::default();
        let viewport = Mutex::new(original);
        let mut redraw = InterruptedByRedraw { slave: Some(&mut slave), master: master.as_raw_fd() };
        assert!(!write_guarded_input(
            master.as_raw_fd(),
            &viewport,
            original,
            b"x",
            &mut redraw,
        )?);
        Ok(())
    }

    #[test]
    fn blocked_pty_writer_stops_after_hangup() -> Result<()> {
        struct FullWriter;

        impl Write for FullWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (master, slave) = test_pty()?;
        drop(slave);
        let error = write_pty(&mut FullWriter, master.as_raw_fd(), b"input").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        Ok(())
    }
}
