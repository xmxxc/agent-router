//! Windows process handles and private job ownership.
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    io,
    mem::{size_of, zeroed},
    os::windows::{
        io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle},
        process::CommandExt,
    },
    process::{Child, Command},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use winapi::{
    shared::{
        minwindef::{FALSE, FILETIME},
        winerror::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, WAIT_TIMEOUT},
    },
    um::{
        handleapi::INVALID_HANDLE_VALUE,
        ioapiset::{CreateIoCompletionPort, GetQueuedCompletionStatus},
        jobapi::IsProcessInJob,
        jobapi2::{
            AssignProcessToJobObject, CreateJobObjectW, QueryInformationJobObject,
            SetInformationJobObject, TerminateJobObject,
        },
        processthreadsapi::{GetCurrentProcess, GetExitCodeProcess, GetProcessId, GetProcessTimes, OpenProcess},
        synchapi::WaitForSingleObject,
        winbase::{
            CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, FILE_FLAG_OPEN_REPARSE_POINT, WAIT_FAILED,
            WAIT_OBJECT_0,
        },
        winnt::{
            JobObjectAssociateCompletionPortInformation, JobObjectBasicAccountingInformation,
            JobObjectExtendedLimitInformation, JOBOBJECT_ASSOCIATE_COMPLETION_PORT,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOB_OBJECT_MSG_NEW_PROCESS,
            PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZE,
        },
    },
};

pub(crate) const OPEN_REPARSE_POINT: u32 = FILE_FLAG_OPEN_REPARSE_POINT;
pub(crate) const NO_WINDOW: u32 = CREATE_NO_WINDOW;
pub(crate) const TICK: Duration = Duration::from_millis(25);
const JOB_STOP_LIMIT: Duration = Duration::from_secs(5);

// Keep only a caller-provided operation and a typed system error. Error
// chains from process libraries can contain launch arguments or paths.
pub(crate) fn diagnostic(operation: &str, error: Option<&io::Error>) -> String {
    match error {
        Some(error) => match error.raw_os_error() {
            Some(code) => format!("{operation}: {}", io::Error::from_raw_os_error(code)),
            None => format!("{operation}: {}", error.kind()),
        },
        None => operation.to_owned(),
    }
}

pub(crate) fn launch_category(error: Option<&io::Error>) -> &'static str {
    match error.map(io::Error::kind) {
        Some(io::ErrorKind::NotFound) => "executable_missing",
        Some(io::ErrorKind::PermissionDenied) => "permission_denied",
        _ => "spawn_failed",
    }
}

pub(crate) struct StageFailure(Value);

impl std::fmt::Display for StageFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl StageFailure {
    fn new(creation: Value, child: Value, cleanup: Value, parent: Value) -> Self {
        Self(json!({
            "creation": creation,
            "child": child,
            "cleanup": cleanup,
            "parent": parent,
            "ancestor_limits": "unknown",
            "post_launcher_exit_survival": "unobserved",
        }))
    }

    // The JSON suffix is also stored in published guardian diagnostics.
    pub(crate) fn validate_unconfirmed_cleanup_record(text: &str) -> Option<()> {
        let record: Value = serde_json::from_str(text).ok()?;
        let retry = record["creation"]
            .get("no_window_retry")
            .map(|_| ERROR_ACCESS_DENIED as i32);
        let creation = creation_observation(retry, None);
        let child = &record["child"];
        let membership = recorded_membership(&child["IsProcessInJob"])?;
        if membership == Ok(false) {
            return None;
        }
        let pid = recorded_result(&child["GetProcessId"], |value| {
            recorded_u32(value).filter(|pid| *pid != 0)
        })?;
        let created = recorded_result(&child["GetProcessTimes_creation_filetime"], |value| {
            value.as_str()?.parse().ok()
        })?;
        let child = child_observation(
            membership,
            pid.map_err(recorded_io_error),
            created.map_err(recorded_io_error),
        );
        let steps = StageCleanup::from_unconfirmed_record(&record["cleanup"]["steps"])?;
        let cleanup = json!({"result":"unconfirmed", "steps":steps.observation()});
        let parent = &record["parent"];
        let membership = recorded_membership(&parent["IsProcessInJob"])?;
        let limits = if membership == Ok(true) {
            if parent["direct_limits"] == "unknown" {
                recorded_result(&parent["QueryInformationJobObject"], |_| None)?
            } else {
                let flags = parent["direct_limits"]["flags"]
                    .as_str()?
                    .strip_prefix("0x")?;
                Ok(u32::from_str_radix(flags, 16).ok()?)
            }
        } else {
            Ok(0)
        };
        let parent = parent_observation(membership.map_err(recorded_io_error), || {
            limits.map_err(recorded_io_error)
        });
        let expected = Self::new(creation, child, cleanup, parent);
        (expected.to_string() == text).then_some(())
    }
}

pub(crate) fn background(
    command: &mut Command,
    evidence: &mut Option<StageFailure>,
) -> anyhow::Result<Child> {
    *evidence = None;
    let mut retry_error = None;
    let spawned = spawn_staged(
        |flags| command.creation_flags(flags).spawn(),
        &mut retry_error,
    );
    let create_error = spawned.as_ref().err().map(io::Error::raw_os_error);
    let (error, child, cleanup) = match spawned {
        Err(error) => (error.into(), json!("no_child"), json!("no_child")),
        Ok(mut child) => {
            let handle = child.as_raw_handle();
            let membership = in_job(handle, null_mut());
            let observed = membership
                .as_ref()
                .copied()
                .map_err(io::Error::raw_os_error);
            let mut steps = StageCleanup::default();
            let error = match verify_staged(membership, || {
                stop_staged_observed(&mut child, Some(&mut steps))
            }) {
                Ok(()) => return Ok(child),
                Err(error) => error,
            };
            let cleanup = cleanup_observation(&error, steps);
            let pid = unsafe { GetProcessId(handle.cast()) };
            let pid = if pid == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(pid)
            };
            let child = child_observation(observed, pid, creation_time(handle));
            (error, child, cleanup)
        }
    };
    let parent = unsafe { GetCurrentProcess() }.cast();
    *evidence = Some(StageFailure::new(
        creation_observation(retry_error, create_error),
        child,
        cleanup,
        parent_observation(in_job(parent, null_mut()), direct_job_limits),
    ));
    Err(error)
}

fn spawn_staged<T>(
    mut spawn: impl FnMut(u32) -> io::Result<T>,
    retry_error: &mut Option<i32>,
) -> io::Result<T> {
    match spawn(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB) {
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            // An enclosing Job can grant silent breakaway without granting
            // the explicit creation flag.
            *retry_error = e.raw_os_error();
            spawn(CREATE_NO_WINDOW)
        }
        result => result,
    }
}

fn verify_staged(
    membership: io::Result<bool>,
    stop: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    // Both callers gate their child on stdin. Verify detachment before
    // sending authority to launch a worker or deliver relay messages.
    match membership {
        Ok(false) => Ok(()),
        Ok(true) => {
            stop()?;
            Err(
                anyhow::Error::new(io::Error::from(io::ErrorKind::PermissionDenied))
                    .context("enclosing Windows Job prevents detachment"),
            )
        }
        Err(error) => {
            stop()?;
            Err(anyhow::Error::new(error).context("verify Windows staging process Job membership"))
        }
    }
}

fn observed_error(code: Option<i32>) -> Value {
    json!({"result":"error", "os_error":code})
}

fn observed<T>(result: io::Result<T>, success: impl FnOnce(T) -> Value) -> Value {
    match result {
        Ok(value) => success(value),
        Err(error) => observed_error(error.raw_os_error()),
    }
}

fn recorded_result<T>(
    value: &Value,
    success: impl FnOnce(&Value) -> Option<T>,
) -> Option<Result<T, Option<i32>>> {
    if let Some(value) = success(value) {
        return Some(Ok(value));
    }
    if value["result"] != "error" {
        return None;
    }
    let code = value.get("os_error")?;
    let code = if code.is_null() {
        None
    } else {
        Some(i32::try_from(code.as_i64()?).ok()?)
    };
    Some(Err(code))
}

fn recorded_io_error(code: Option<i32>) -> io::Error {
    code.map_or_else(
        || io::Error::other("recorded Windows API error"),
        io::Error::from_raw_os_error,
    )
}

fn recorded_u32(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok()
}

fn recorded_membership(value: &Value) -> Option<Result<bool, Option<i32>>> {
    recorded_result(value, |value| match value.as_str()? {
        "in" => Some(true),
        "out" => Some(false),
        _ => None,
    })
}

fn creation_observation(retry_error: Option<i32>, error: Option<Option<i32>>) -> Value {
    let result = error.map(observed_error).unwrap_or_else(|| json!("ok"));
    if retry_error.is_some() {
        json!({"breakaway":observed_error(retry_error), "no_window_retry":result})
    } else {
        json!({"breakaway":result})
    }
}

fn membership_observation(result: Result<bool, Option<i32>>) -> Value {
    match result {
        Ok(true) => json!("in"),
        Ok(false) => json!("out"),
        Err(code) => observed_error(code),
    }
}

fn child_observation(
    membership: Result<bool, Option<i32>>,
    pid: io::Result<u32>,
    creation: io::Result<u64>,
) -> Value {
    json!({
        "membership_phase":"before_staging_grant",
        "IsProcessInJob":membership_observation(membership),
        "identity_phase":"after_staging_cleanup_attempt",
        "GetProcessId":observed(pid, |pid| json!(pid)),
        "GetProcessTimes_creation_filetime":observed(creation, |time| json!(time.to_string())),
        "direct_limits":"unknown",
    })
}

fn parent_observation(
    membership: io::Result<bool>,
    direct_limits: impl FnOnce() -> io::Result<u32>,
) -> Value {
    let mut observation = json!({"phase":"after_staging_failure",
        "IsProcessInJob":membership_observation(membership.as_ref().copied().map_err(io::Error::raw_os_error)),
        "direct_limits":match membership {
            Ok(false) => json!("not_applicable"),
            _ => json!("unknown"),
        },
    });
    if matches!(membership, Ok(true)) {
        match direct_limits() {
            Ok(flags) => {
                observation["direct_limits"] = json!({
                    "flags": format!("0x{flags:08x}"),
                    "kill_on_job_close": flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0,
                    "breakaway_ok": flags & JOB_OBJECT_LIMIT_BREAKAWAY_OK != 0,
                    "silent_breakaway_ok": flags & JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK != 0,
                })
            }
            Err(error) => {
                observation["QueryInformationJobObject"] = observed_error(error.raw_os_error())
            }
        }
    }
    observation
}

fn direct_job_limits() -> io::Result<u32> {
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    // A null handle selects only the calling parent's immediate Job.
    check(unsafe {
        QueryInformationJobObject(
            null_mut(),
            JobObjectExtendedLimitInformation,
            (&raw mut limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            null_mut(),
        )
    })?;
    Ok(limits.BasicLimitInformation.LimitFlags)
}

#[derive(Debug)]
pub(crate) struct UnverifiedStageExit;

impl std::fmt::Display for UnverifiedStageExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("could not verify exit of the Windows staging process")
    }
}

impl std::error::Error for UnverifiedStageExit {}

pub(crate) fn stop_staged(child: &mut Child) -> anyhow::Result<()> {
    stop_staged_observed(child, None)
}

#[derive(Default)]
struct StageCleanup {
    kill: Option<Result<(), Option<i32>>>,
    poll_exit: Option<Result<u32, Option<i32>>>,
    exit_code: Option<Result<u32, Option<i32>>>,
    wait: Option<Result<u32, Option<i32>>>,
}

impl StageCleanup {
    fn from_unconfirmed_record(steps: &Value) -> Option<Self> {
        let kill = recorded_result(&steps["kill"], |value| (value == "ok").then_some(()))?;
        let mut cleanup = Self {
            kill: Some(kill),
            ..Self::default()
        };
        if kill.is_err() {
            let poll = recorded_result(&steps["WaitForSingleObject_poll"], |value| {
                match value.as_str()? {
                    "signaled" => Some(WAIT_OBJECT_0),
                    "timeout" => Some(WAIT_TIMEOUT),
                    _ => None,
                }
            })?;
            cleanup.poll_exit = Some(poll);
            if poll == Ok(WAIT_OBJECT_0) {
                cleanup.exit_code =
                    Some(recorded_result(
                        &steps["GetExitCodeProcess"],
                        |value| match value["result"].as_str() {
                            Some("ok") => recorded_u32(&value["exit_code"]),
                            _ => None,
                        },
                    )?);
            }
        }
        if kill.is_ok() || cleanup.exit_code.is_some_and(|exit| exit.is_ok()) {
            cleanup.wait = Some(recorded_result(&steps["WaitForSingleObject"], |value| {
                if value == "timeout" {
                    Some(WAIT_TIMEOUT)
                } else if value["result"] == "unexpected" {
                    recorded_u32(&value["wait_status"])
                        .filter(|status| *status != WAIT_FAILED && *status != WAIT_OBJECT_0)
                } else {
                    None
                }
            })?);
        }
        Some(cleanup)
    }

    fn observation(self) -> Value {
        let mut steps = serde_json::Map::new();
        if let Some(kill) = self.kill {
            steps.insert(
                "kill".into(),
                kill.map_or_else(observed_error, |()| json!("ok")),
            );
        }
        if let Some(poll) = self.poll_exit {
            steps.insert("WaitForSingleObject_poll".into(), wait_observation(poll));
        }
        if let Some(exit) = self.exit_code {
            steps.insert(
                "GetExitCodeProcess".into(),
                exit.map_or_else(
                    observed_error,
                    |code| json!({"result":"ok", "exit_code":code}),
                ),
            );
        }
        if let Some(wait) = self.wait {
            steps.insert("WaitForSingleObject".into(), wait_observation(wait));
        }
        Value::Object(steps)
    }
}

fn wait_observation(result: Result<u32, Option<i32>>) -> Value {
    result.map_or_else(observed_error, |status| match status {
        WAIT_OBJECT_0 => json!("signaled"),
        WAIT_TIMEOUT => json!("timeout"),
        status => json!({"result":"unexpected", "wait_status":status}),
    })
}

fn cleanup_observation(error: &anyhow::Error, steps: StageCleanup) -> Value {
    json!({
        "result": if error.is::<UnverifiedStageExit>() { "unconfirmed" } else { "confirmed" },
        "steps": steps.observation(),
    })
}

fn stop_staged_observed(
    child: &mut Child,
    mut steps: Option<&mut StageCleanup>,
) -> anyhow::Result<()> {
    use anyhow::Context;
    drop(child.stdin.take());
    let killed = child.kill();
    if let Some(steps) = steps.as_deref_mut() {
        steps.kill = Some(killed.as_ref().copied().map_err(io::Error::raw_os_error));
    }
    killed
        .or_else(|error| {
            wait_for_exit_observed(child.as_raw_handle(), 0, steps.as_deref_mut())?
                .map(|_| ())
                .ok_or(error)
        })
        .context(UnverifiedStageExit)?;
    let result = unsafe { WaitForSingleObject(child.as_raw_handle().cast(), 5000) };
    if let Some(steps) = steps {
        steps.wait = Some(if result == WAIT_FAILED {
            Err(io::Error::last_os_error().raw_os_error())
        } else {
            Ok(result)
        });
    }
    anyhow::ensure!(result == WAIT_OBJECT_0, UnverifiedStageExit);
    Ok(())
}

pub(crate) struct Job {
    handle: Arc<OwnedHandle>,
    watch: Option<JobWatch>,
}

struct JobWatch {
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    members: Arc<Mutex<JobMembers>>,
}

#[derive(Default)]
struct JobMembers {
    waiting: HashMap<(u32, u64), OwnedHandle>,
    exited: HashSet<(u32, u64)>,
}

impl JobMembers {
    fn record(&mut self, pid: u32, process: OwnedHandle) -> io::Result<()> {
        let identity = (pid, creation_time(process.as_raw_handle())?);
        if !self.exited.contains(&identity) {
            self.waiting.entry(identity).or_insert(process);
        }
        Ok(())
    }

    fn reap(&mut self) {
        self.waiting.retain(|identity, process| {
            if matches!(exit_code(process.as_raw_handle()), Ok(Some(_))) {
                self.exited.insert(*identity);
                false
            } else {
                true
            }
        });
    }
}

impl JobWatch {
    fn new(job: Arc<OwnedHandle>) -> io::Result<Self> {
        let port = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, null_mut(), 0, 1) };
        if port.is_null() {
            return Err(io::Error::last_os_error());
        }
        let port = unsafe { OwnedHandle::from_raw_handle(port.cast()) };
        let mut association = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
            CompletionKey: 1usize as *mut _,
            CompletionPort: port.as_raw_handle().cast(),
        };
        check(unsafe {
            SetInformationJobObject(
                job.as_raw_handle().cast(),
                JobObjectAssociateCompletionPortInformation,
                (&raw mut association).cast(),
                size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>() as u32,
            )
        })?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let members = Arc::new(Mutex::new(JobMembers::default()));
        let observed = members.clone();
        let reader = thread::Builder::new().spawn(move || {
            let mut next_reap = Instant::now();
            while !stopped.load(Ordering::Relaxed) {
                if Instant::now() >= next_reap {
                    let Ok(mut observed) = observed.lock() else { break };
                    observed.reap();
                    next_reap = Instant::now() + Duration::from_millis(250);
                }
                let (mut message, mut key, mut value) = (0, 0, null_mut());
                let ok = unsafe {
                    GetQueuedCompletionStatus(port.as_raw_handle().cast(), &mut message,
                        &mut key, &mut value, TICK.as_millis() as u32)
                };
                if ok == FALSE {
                    if io::Error::last_os_error().raw_os_error() != Some(WAIT_TIMEOUT as i32) {
                        break;
                    }
                    continue;
                }
                if key == 1 && message == JOB_OBJECT_MSG_NEW_PROCESS {
                    if let Ok(pid) = u32::try_from(value as usize) {
                        if let Ok(Some(process)) = open_pid(pid) {
                            if matches!(in_job(process.as_raw_handle(), job.as_raw_handle().cast()), Ok(true)) {
                                // Retain the original object even after its PID leaves the Job list.
                                let Ok(mut observed) = observed.lock() else { break };
                                let _ = observed.record(pid, process);
                            }
                        }
                    }
                }
            }
        })?;
        Ok(Self { stop, reader: Some(reader), members })
    }

    fn members(&self) -> io::Result<MutexGuard<'_, JobMembers>> {
        self.members.lock().map_err(|_| unverified_members())
    }

    fn wait_for_members(&self, total: u32, deadline: Instant) -> io::Result<()> {
        loop {
            {
                let mut members = self.members()?;
                members.reap();
                if members.exited.len() == total as usize && members.waiting.is_empty() {
                    return Ok(());
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(unverified_members());
            }
            thread::sleep(TICK.min(remaining));
        }
    }
}

impl Drop for JobWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Job {
    pub(crate) fn new() -> io::Result<Self> {
        // A null SECURITY_ATTRIBUTES gives the owner a non-inheritable handle.
        let raw = unsafe { CreateJobObjectW(null_mut(), null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Self {
            handle: Arc::new(unsafe { OwnedHandle::from_raw_handle(raw.cast()) }),
            watch: None,
        };
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        check(unsafe {
            SetInformationJobObject(
                job.handle.as_raw_handle().cast(),
                JobObjectExtendedLimitInformation,
                (&raw mut limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        })?;
        Ok(job)
    }

    pub(crate) fn new_tracked() -> io::Result<Self> {
        let mut job = Self::new()?;
        // Associate while the Job is still empty. Notifications discover PIDs,
        // while the final lifetime count detects a missed process.
        job.watch = Some(JobWatch::new(job.handle.clone())?);
        Ok(job)
    }

    // The child is waiting on an inherited pipe and cannot spawn descendants
    // before the caller sends its first instruction.
    pub(crate) fn assign(&self, child: &Child) -> io::Result<()> {
        check(unsafe {
            AssignProcessToJobObject(self.handle.as_raw_handle().cast(), child.as_raw_handle().cast())
        })?;
        self.track(child.as_handle())
    }

    pub(crate) fn track(&self, original: BorrowedHandle<'_>) -> io::Result<()> {
        if let Some(watch) = &self.watch {
            if !self.contains(original.as_raw_handle())? {
                return Ok(());
            }
            let pid = unsafe { GetProcessId(original.as_raw_handle().cast()) };
            if pid == 0 {
                return Err(io::Error::last_os_error());
            }
            let process = original.try_clone_to_owned()?;
            watch.members()?.record(pid, process)?;
        }
        Ok(())
    }

    pub(crate) fn contains(&self, process: RawHandle) -> io::Result<bool> {
        in_job(process, self.handle.as_raw_handle().cast())
    }

    pub(crate) fn active(&self) -> io::Result<u32> {
        Ok(self.accounting()?.ActiveProcesses)
    }

    fn accounting(&self) -> io::Result<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION> {
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { zeroed() };
        check(unsafe {
            QueryInformationJobObject(
                self.handle.as_raw_handle().cast(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                null_mut(),
            )
        })?;
        Ok(info)
    }

    pub(crate) fn stop_and_verify(&self) -> io::Result<()> {
        let deadline = Instant::now() + JOB_STOP_LIMIT;
        self.stop_until(deadline)?;
        self.confirm_stopped(deadline)
    }

    fn confirm_stopped(&self, deadline: Instant) -> io::Result<()> {
        let watch = self.watch.as_ref().ok_or_else(unverified_members)?;
        let total = self.accounting()?.TotalProcesses;
        watch.wait_for_members(total, deadline)?;
        let after = self.accounting()?;
        if after.ActiveProcesses != 0 || after.TotalProcesses != total {
            return Err(unverified_members());
        }
        Ok(())
    }

    pub(crate) fn stop(&self) -> io::Result<()> {
        self.stop_until(Instant::now() + JOB_STOP_LIMIT)
    }

    fn stop_until(&self, deadline: Instant) -> io::Result<()> {
        if self.active()? != 0 {
            let terminate = check(unsafe { TerminateJobObject(self.handle.as_raw_handle().cast(), 1) });
            if terminate.is_err() && self.active()? != 0 {
                terminate?;
            }
        }
        while self.active()? != 0 {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Windows job has active processes",
                ));
            }
            std::thread::sleep(TICK);
        }
        Ok(())
    }
}

fn unverified_members() -> io::Error {
    io::Error::other("could not confirm membership of all Windows Job processes")
}

fn in_job(process: RawHandle, job: winapi::um::winnt::HANDLE) -> io::Result<bool> {
    let mut member = FALSE;
    check(unsafe { IsProcessInJob(process.cast(), job, &mut member) })?;
    Ok(member != FALSE)
}

fn creation_time(process: RawHandle) -> io::Result<u64> {
    let (mut created, mut exited, mut kernel, mut user): (FILETIME, FILETIME, FILETIME, FILETIME) =
        unsafe { zeroed() };
    check(unsafe {
        GetProcessTimes(
            process.cast(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    })?;
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

pub(crate) fn identity(pid: u32, process: RawHandle) -> io::Result<Value> {
    Ok(json!({"pid":pid,"creation":creation_time(process)?.to_string()}))
}

pub(crate) fn current_identity() -> io::Result<Value> {
    identity(std::process::id(), unsafe { GetCurrentProcess() }.cast())
}

pub(crate) fn open(expected: &Value) -> io::Result<Option<OwnedHandle>> {
    let pid = expected["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid != 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing process identity"))?;
    let Some(process) = open_pid(pid)? else {
        return Ok(None);
    };
    Ok((identity(pid, process.as_raw_handle())? == *expected).then_some(process))
}

fn open_pid(pid: u32) -> io::Result<Option<OwnedHandle>> {
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, pid) };
    if raw.is_null() {
        let e = io::Error::last_os_error();
        return if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            Ok(None)
        } else {
            Err(e)
        };
    }
    Ok(Some(unsafe { OwnedHandle::from_raw_handle(raw.cast()) }))
}

pub(crate) fn exit_code(process: RawHandle) -> io::Result<Option<u32>> {
    wait_for_exit(process, 0)
}

pub(crate) fn wait_for_exit(process: RawHandle, timeout_ms: u32) -> io::Result<Option<u32>> {
    wait_for_exit_observed(process, timeout_ms, None)
}

fn wait_for_exit_observed(
    process: RawHandle,
    timeout_ms: u32,
    mut steps: Option<&mut StageCleanup>,
) -> io::Result<Option<u32>> {
    let status = unsafe { WaitForSingleObject(process.cast(), timeout_ms) };
    let waited = match status {
        WAIT_OBJECT_0 | WAIT_TIMEOUT => Ok(status),
        _ => Err(io::Error::last_os_error()),
    };
    if let Some(steps) = steps.as_deref_mut() {
        steps.poll_exit = Some(waited.as_ref().copied().map_err(io::Error::raw_os_error));
    }
    match waited? {
        WAIT_OBJECT_0 => {
            let mut code = 0;
            let result = check(unsafe { GetExitCodeProcess(process.cast(), &mut code) });
            if let Some(steps) = steps {
                steps.exit_code = Some(
                    result
                        .as_ref()
                        .map(|_| code)
                        .map_err(io::Error::raw_os_error),
                );
            }
            result?;
            Ok(Some(code))
        }
        _ => Ok(None),
    }
}

fn check(result: i32) -> io::Result<()> {
    if result == FALSE {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        process::Stdio,
        sync::mpsc,
        thread,
    };

    const FIXTURE: &str = "WFC_TEST_PRIVATE_JOB_MEMBER";

    pub(crate) fn rejected_staging(
        membership: io::Result<bool>,
        confirmed: bool,
    ) -> (anyhow::Error, StageFailure) {
        let observed = membership
            .as_ref()
            .copied()
            .map_err(io::Error::raw_os_error);
        let error = verify_staged(membership, || {
            anyhow::ensure!(confirmed, UnverifiedStageExit);
            Ok(())
        })
        .unwrap_err();
        let steps = StageCleanup {
            kill: Some(Ok(())),
            wait: Some(Ok(if confirmed {
                WAIT_OBJECT_0
            } else {
                WAIT_TIMEOUT
            })),
            ..StageCleanup::default()
        };
        let evidence = StageFailure::new(
            creation_observation(None, None),
            child_observation(observed, Ok(712), Ok(134455667788990000)),
            cleanup_observation(&error, steps),
            parent_observation(Ok(true), || Ok(0x1800)),
        );
        (error, evidence)
    }

    #[test]
    fn staging_creation_only_retries_access_denied() {
        for (first, retry, expected, observation) in [
            (Ok(19), Ok(23), Ok(19), json!({"breakaway":"ok"})),
            (
                Err(5),
                Ok(23),
                Ok(23),
                json!({"breakaway":{"result":"error","os_error":5},"no_window_retry":"ok"}),
            ),
            (
                Err(5),
                Err(2),
                Err(2),
                json!({"breakaway":{"result":"error","os_error":5},"no_window_retry":{"result":"error","os_error":2}}),
            ),
            (
                Err(2),
                Ok(23),
                Err(2),
                json!({"breakaway":{"result":"error","os_error":2}}),
            ),
        ] {
            let mut retry_error = None;
            let mut calls = Vec::new();
            let result = spawn_staged(
                |flags| {
                    calls.push(flags);
                    if calls.len() == 1 { first } else { retry }
                        .map_err(io::Error::from_raw_os_error)
                },
                &mut retry_error,
            );
            assert_eq!(calls[0], CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
            assert_eq!(
                &calls[1..],
                if first == Err(5) {
                    &[CREATE_NO_WINDOW][..]
                } else {
                    &[]
                }
            );
            assert_eq!(
                creation_observation(
                    retry_error,
                    result.as_ref().err().map(io::Error::raw_os_error)
                ),
                observation
            );
            assert_eq!(result.map_err(|e| e.raw_os_error().unwrap()), expected);
        }
    }

    #[test]
    fn staging_evidence_distinguishes_direct_flags_from_unknown() {
        for (mask, flags, [kill, explicit, silent]) in [
            (0x2800, "0x00002800", [true, true, false]),
            (0x1800, "0x00001800", [false, true, true]),
            (0, "0x00000000", [false, false, false]),
        ] {
            let parent = parent_observation(Ok(true), || Ok(mask));
            assert_eq!(parent["IsProcessInJob"], "in");
            assert_eq!(
                parent["direct_limits"],
                json!({"flags":flags, "kill_on_job_close":kill,
                "breakaway_ok":explicit, "silent_breakaway_ok":silent})
            );
        }
        for (membership, state, flags, query_error) in [
            (Ok(true), json!("in"), "unknown", Some(5)),
            (Ok(false), json!("out"), "not_applicable", None),
            (
                Err(6),
                json!({"result":"error","os_error":6}),
                "unknown",
                None,
            ),
        ] {
            let mut queried = false;
            let parent =
                parent_observation(membership.map_err(io::Error::from_raw_os_error), || {
                    queried = true;
                    Err(io::Error::from_raw_os_error(5))
                });
            assert_eq!(queried, membership == Ok(true));
            assert_eq!(parent["IsProcessInJob"], state);
            assert_eq!(parent["direct_limits"], flags);
            assert_eq!(
                parent["QueryInformationJobObject"]["os_error"],
                json!(query_error)
            );
        }
    }

    #[test]
    fn staging_cleanup_reports_only_attempted_steps() {
        let polling_failed = StageCleanup {
            kill: Some(Err(Some(5))),
            poll_exit: Some(Err(Some(6))),
            ..StageCleanup::default()
        };
        assert_eq!(
            polling_failed.observation(),
            json!({
                "kill":{"result":"error","os_error":5},
                "WaitForSingleObject_poll":{"result":"error","os_error":6},
            })
        );
        let exit_code_failed = StageCleanup {
            kill: Some(Err(Some(5))),
            poll_exit: Some(Ok(WAIT_OBJECT_0)),
            exit_code: Some(Err(Some(6))),
            ..StageCleanup::default()
        };
        assert_eq!(
            exit_code_failed.observation(),
            json!({
                "kill":{"result":"error","os_error":5},
                "WaitForSingleObject_poll":"signaled",
                "GetExitCodeProcess":{"result":"error","os_error":6},
            })
        );
    }

    #[test]
    fn staging_cleanup_readback_accepts_each_unconfirmed_path() {
        let (error, mut failure) = rejected_staging(Ok(true), false);
        let kill = Some(Err(Some(5)));
        for steps in [
            StageCleanup {
                kill,
                poll_exit: Some(Err(Some(6))),
                ..StageCleanup::default()
            },
            StageCleanup {
                kill,
                poll_exit: Some(Ok(WAIT_TIMEOUT)),
                ..StageCleanup::default()
            },
            StageCleanup {
                kill,
                poll_exit: Some(Ok(WAIT_OBJECT_0)),
                exit_code: Some(Err(None)),
                ..StageCleanup::default()
            },
            StageCleanup {
                kill,
                poll_exit: Some(Ok(WAIT_OBJECT_0)),
                exit_code: Some(Ok(37)),
                wait: Some(Err(Some(6))),
            },
            StageCleanup {
                kill: Some(Ok(())),
                wait: Some(Ok(42)),
                ..StageCleanup::default()
            },
        ] {
            failure.0["cleanup"] = cleanup_observation(&error, steps);
            assert!(
                StageFailure::validate_unconfirmed_cleanup_record(&failure.to_string()).is_some(),
                "{failure}"
            );
        }
    }

    #[test]
    fn staging_evidence_keeps_child_identity_and_native_errors_separate() {
        for (membership, time, expected) in [
            (Ok(true), Ok(134455667788990000), json!("in")),
            (Ok(false), Ok(134455667788990000), json!("out")),
            (Err(Some(6)), Err(5), json!({"result":"error","os_error":6})),
            (Err(None), Err(5), json!({"result":"error","os_error":null})),
        ] {
            let child = child_observation(
                membership,
                Ok(712),
                time.map_err(io::Error::from_raw_os_error),
            );
            assert_eq!(child["IsProcessInJob"], expected);
            assert_eq!(child["GetProcessId"], 712);
            assert_eq!(
                child["GetProcessTimes_creation_filetime"],
                if time.is_ok() {
                    json!("134455667788990000")
                } else {
                    json!({"result":"error","os_error":5})
                }
            );
            assert_eq!(child["direct_limits"], "unknown");
        }
        let failure = StageFailure::new(
            creation_observation(None, Some(Some(2))),
            json!("no_child"),
            json!("no_child"),
            parent_observation(Ok(false), || unreachable!()),
        );
        assert_eq!(failure.0["child"], "no_child");
        assert_eq!(failure.0["cleanup"], "no_child");
        assert_eq!(failure.0["ancestor_limits"], "unknown");
        assert_eq!(failure.0["post_launcher_exit_survival"], "unobserved");
    }

    #[test]
    fn staging_membership_preserves_authorization_and_error_precedence() {
        let in_job = Some("enclosing Windows Job prevents detachment");
        for (mask, membership, confirmed, expected) in [
            (0x2800, Ok(false), false, None),
            (0x2800, Ok(true), true, in_job),
            (0x1800, Ok(true), true, in_job),
            (0, Ok(true), true, in_job),
            (
                0x2800,
                Err(6),
                true,
                Some("verify Windows staging process Job membership"),
            ),
            (
                0x2800,
                Ok(true),
                false,
                Some("could not verify exit of the Windows staging process"),
            ),
            (
                0x2800,
                Err(6),
                false,
                Some("could not verify exit of the Windows staging process"),
            ),
        ] {
            let parent = parent_observation(Ok(true), || Ok(mask));
            assert_eq!(parent["direct_limits"]["flags"], format!("0x{mask:08x}"));
            let mut stopped = false;
            let result = verify_staged(membership.map_err(io::Error::from_raw_os_error), || {
                stopped = true;
                anyhow::ensure!(confirmed, UnverifiedStageExit);
                Ok(())
            });
            assert_eq!(stopped, expected.is_some());
            match expected {
                None => assert!(result.is_ok()),
                Some(expected) => {
                    let error = result.unwrap_err();
                    assert_eq!(error.to_string(), expected);
                    assert_eq!(error.is::<UnverifiedStageExit>(), !confirmed);
                    if confirmed && membership == Err(6) {
                        assert_eq!(
                            error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
                            Some(6)
                        );
                    }
                }
            }
        }
    }

    pub(crate) fn fixture(kind: &str) -> io::Result<Child> {
        Command::new(std::env::current_exe()?)
            .args(["--exact", "windows_process::tests::job_member_fixture", "--nocapture"])
            .env(FIXTURE, kind)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
    }

    #[test]
    fn job_member_fixture() -> anyhow::Result<()> {
        match std::env::var(FIXTURE).as_deref() {
            Ok("parent") => {
                let mut children = Vec::new();
                let nested = Job::new()?;
                let mut command = [0];
                while io::stdin().read_exact(&mut command).is_ok() {
                    if command == *b"s" {
                        nested.stop()?;
                        println!("\nmember stopped");
                        continue;
                    }
                    let child = fixture("leaf")?;
                    if command == *b"n" {
                        nested.assign(&child)?;
                    }
                    let process = identity(child.id(), child.as_raw_handle())?;
                    println!("\nmember {process}");
                    children.push(child);
                }
                for mut child in children {
                    drop(child.stdin.take());
                    child.wait()?;
                }
            }
            Ok("leaf") => {
                // The inherited pipe stays open and the leaf blocks in a read.
                let _ = io::stdin().read_exact(&mut [0]);
            }
            Ok("exit") => {
                let _ = io::stdin().read_exact(&mut [0]);
                std::process::exit(37);
            }
            _ => (),
        }
        Ok(())
    }

    #[test]
    fn job_confirms_original_descendant_handles_including_nested_exits() -> anyhow::Result<()> {
        use anyhow::Context;
        for nested_exit in [false, true] {
            let job = Job::new_tracked()?;
            let mut parent = fixture("parent")?;
            job.assign(&parent)?;
            let stdout = parent.stdout.take().context("missing fixture output")?;
            let (send, receive) = mpsc::channel();
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Some(value) = line.strip_prefix("member ") {
                        if send.send(value.to_owned()).is_err() {
                            break;
                        }
                    }
                }
            });
            let mut leaf = |command: &[u8]| -> anyhow::Result<OwnedHandle> {
                parent.stdin.as_mut().context("missing fixture input")?.write_all(command)?;
                let json = receive.recv_timeout(Duration::from_secs(5))?;
                let leaf = open(&serde_json::from_str(&json)?)?.context("missing fixture leaf")?;
                assert!(job.contains(leaf.as_raw_handle())?);
                assert!(exit_code(leaf.as_raw_handle())?.is_none());
                Ok(leaf)
            };
            let original = leaf(if nested_exit { b"n" } else { b"1" })?;
            if nested_exit {
                let watch = job.watch.as_ref().unwrap();
                // Let the Job watcher pin the leaf before removing it from
                // the outer Job's active accounting via the nested Job.
                let deadline = Instant::now() + JOB_STOP_LIMIT;
                while watch.members()?.waiting.len() < 2 {
                    assert!(Instant::now() < deadline, "nested leaf was not pinned");
                    thread::sleep(TICK);
                }
            }
            let late = leaf(b"1")?;
            if nested_exit {
                parent.stdin.as_mut().unwrap().write_all(b"s")?;
                assert_eq!(receive.recv_timeout(JOB_STOP_LIMIT)?, "stopped");
                let deadline = Instant::now() + JOB_STOP_LIMIT;
                while job.active()? != 2 {
                    assert!(Instant::now() < deadline, "nested leaf still active");
                    thread::sleep(TICK);
                }
            }
            job.stop_and_verify()?;
            assert!(exit_code(original.as_raw_handle())?.is_some());
            assert!(exit_code(late.as_raw_handle())?.is_some());
            assert!(parent.try_wait()?.is_some());
        }
        Ok(())
    }

    #[test]
    fn job_zero_without_all_original_handles_is_unconfirmed() -> anyhow::Result<()> {
        // Simulate a missed notification by attaching the watcher only after
        // the real Job member has left the active list.
        let mut job = Job::new()?;
        let mut leaf = fixture("leaf")?;
        job.assign(&leaf)?;
        job.stop()?;
        leaf.wait()?;
        assert_eq!(job.active()?, 0);
        assert_eq!(job.accounting()?.TotalProcesses, 1);
        job.watch = Some(JobWatch::new(job.handle.clone())?);
        assert!(job.confirm_stopped(Instant::now()).is_err());
        Ok(())
    }
}
