//! Windows process handles and private job ownership.
use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    io::{self, BufRead, BufReader, Read, Write},
    mem::{offset_of, size_of, zeroed},
    os::windows::io::{
        AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle,
    },
    process::{Child, Command},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, MutexGuard,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use winapi::{
    shared::{
        minwindef::{FALSE, FILETIME},
        winerror::{ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, WAIT_TIMEOUT},
    },
    um::{
        handleapi::INVALID_HANDLE_VALUE,
        ioapiset::{CreateIoCompletionPort, GetQueuedCompletionStatus},
        jobapi::IsProcessInJob,
        jobapi2::{
            AssignProcessToJobObject, CreateJobObjectW, QueryInformationJobObject,
            SetInformationJobObject, TerminateJobObject,
        },
        processthreadsapi::{
            GetCurrentProcess, GetExitCodeProcess, GetProcessId, GetProcessTimes, OpenProcess,
            TerminateProcess,
        },
        synchapi::WaitForSingleObject,
        winbase::{CREATE_NO_WINDOW, FILE_FLAG_OPEN_REPARSE_POINT, WAIT_OBJECT_0},
        wincon::{GetConsoleProcessList, GetConsoleWindow},
        winnt::{
            JobObjectAssociateCompletionPortInformation, JobObjectBasicAccountingInformation,
            JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
            JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_JOB_TIME, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_PROCESS_TIME, JOB_OBJECT_MSG_NEW_PROCESS,
            PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZE,
        },
    },
};

mod background_child;
use background_child::{spawn_background, BackgroundChild};

#[cfg(test)]
use std::{os::windows::process::CommandExt, process::Stdio};

pub(crate) const OPEN_REPARSE_POINT: u32 = FILE_FLAG_OPEN_REPARSE_POINT;
pub(crate) const NO_WINDOW: u32 = CREATE_NO_WINDOW;
pub(crate) const TICK: Duration = Duration::from_millis(25);
const JOB_STOP_LIMIT: Duration = Duration::from_secs(5);
const STAGING_LIMIT: Duration = Duration::from_secs(5);
const STAGING_QUERY: u8 = b'?';
const STAGING_FRAME_LIMIT: usize = 256;
const TERMINATING_JOB_LIMITS: u32 =
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_PROCESS_TIME | JOB_OBJECT_LIMIT_JOB_TIME;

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

#[derive(Debug)]
pub(crate) struct EnclosingJob(pub(crate) &'static str);

impl std::fmt::Display for EnclosingJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("enclosing Windows Job prevents detachment")
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StagingEvidence {
    pid: u32,
    creation: u64,
    console: bool,
    direct_job: Option<u32>,
}

fn staging_membership(process: RawHandle) -> anyhow::Result<bool> {
    in_job(process, null_mut())
        .context("verify Windows staging process Job membership (IsProcessInJob)")
}

fn current_direct_job() -> anyhow::Result<Option<u32>> {
    if !staging_membership(unsafe { GetCurrentProcess() }.cast())? {
        return Ok(None);
    }
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    check(unsafe {
        QueryInformationJobObject(
            null_mut(),
            JobObjectExtendedLimitInformation,
            (&raw mut limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            null_mut(),
        )
    })
    .context("query direct Windows staging Job limits (QueryInformationJobObject)")?;
    Ok(Some(limits.BasicLimitInformation.LimitFlags))
}

fn has_console() -> io::Result<bool> {
    if !unsafe { GetConsoleWindow() }.is_null() {
        return Ok(true);
    }
    // CREATE_NO_WINDOW can still give the process its own windowless console.
    // A shared console can also have no window, so distinguish them by the
    // real client list rather than by stdio redirection or the creation flag.
    let mut pid = 0;
    match unsafe { GetConsoleProcessList(&mut pid, 1) } {
        1 if pid == std::process::id() => Ok(false),
        1 => Err(io::Error::from(io::ErrorKind::InvalidData)),
        0 => {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_INVALID_HANDLE as i32) {
                Ok(false)
            } else {
                Err(error)
            }
        }
        _ => Ok(true),
    }
}

fn staging_evidence() -> anyhow::Result<StagingEvidence> {
    let current = unsafe { GetCurrentProcess() }.cast();
    Ok(StagingEvidence {
        pid: std::process::id(),
        creation: creation_time(current)
            .context("query Windows staging creation time (GetProcessTimes)")?,
        console: has_console()
            .context("query Windows staging console (GetConsoleWindow and GetConsoleProcessList)")?,
        direct_job: current_direct_job()?,
    })
}

pub(crate) fn observe_staging(input: &mut impl BufRead) -> anyhow::Result<()> {
    if input.fill_buf()?.first() == Some(&STAGING_QUERY) {
        input.consume(1);
        // Only a newly inherited pipe receives this reply. The challenge
        // carries no authority. The original request or grant still follows.
        let mut output = io::stdout().lock();
        serde_json::to_writer(&mut output, &staging_evidence()?)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
    Ok(())
}

fn read_staging(pipe: impl Read) -> io::Result<StagingEvidence> {
    let mut reader = BufReader::new(pipe.take(STAGING_FRAME_LIMIT as u64));
    let mut frame = Vec::new();
    reader.read_until(b'\n', &mut frame)?;
    if frame.len() == STAGING_FRAME_LIMIT
        || frame.pop() != Some(b'\n')
        || !reader.buffer().is_empty()
    {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    serde_json::from_slice(&frame).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))
}

fn receive_staging(
    pipe: impl Read + Send + 'static,
    deadline: Instant,
) -> anyhow::Result<StagingEvidence> {
    let (sender, receiver) = mpsc::sync_channel(1);
    // A synchronous pipe read may block. On a staging failure the caller
    // closes the grant and reaps the child, closing the pipe's only writer.
    thread::Builder::new()
        .spawn(move || {
            let _ = sender.send(read_staging(pipe));
        })
        .context("start Windows staging evidence reader")?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    match receiver.recv_timeout(remaining) {
        Ok(reply) if Instant::now() < deadline => reply.context("read Windows staging evidence"),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(io::Error::from(io::ErrorKind::BrokenPipe)).context("read Windows staging evidence")
        }
        _ => Err(io::Error::from(io::ErrorKind::TimedOut))
            .context("receive Windows staging evidence before deadline"),
    }
}

fn refuse_staging(reason: &'static str) -> anyhow::Error {
    anyhow::Error::from(io::Error::from(io::ErrorKind::PermissionDenied))
        .context(EnclosingJob(reason))
}

fn verify_launcher_job(job: Option<u32>) -> anyhow::Result<()> {
    let limits = job.ok_or_else(|| refuse_staging("launcher has no matching Job membership"))?;
    if limits & TERMINATING_JOB_LIMITS != 0 {
        return Err(refuse_staging(
            "launcher has a terminating direct Job limit",
        ));
    }
    Ok(())
}

fn verify_managed_staging(
    original: RawHandle,
    launcher: Option<u32>,
    evidence: StagingEvidence,
) -> anyhow::Result<()> {
    verify_launcher_job(launcher)?;
    let pid = unsafe { GetProcessId(original.cast()) };
    if pid == 0 {
        return Err(io::Error::last_os_error()).context("query Windows staging PID (GetProcessId)");
    }
    let creation =
        creation_time(original).context("query Windows staging creation time (GetProcessTimes)")?;
    let member = staging_membership(original)?;
    let running = exit_code(original)
        .context("check Windows staging process liveness")?
        .is_none();
    let Some(limits) = evidence
        .direct_job
        .filter(|_| pid == evidence.pid && creation == evidence.creation && member && running)
    else {
        return Err(io::Error::from(io::ErrorKind::InvalidData))
            .context("Windows staging evidence does not match the live original process");
    };
    if evidence.console {
        return Err(refuse_staging("staging process has a console"));
    }
    if limits & TERMINATING_JOB_LIMITS != 0 {
        return Err(refuse_staging(
            "staging process has a terminating direct Job limit",
        ));
    }
    // A member remains subject to the host's Jobs. Their unknown ancestors
    // and behavior at terminal exit are outside this staging decision.
    Ok(())
}

fn verify_staging_job(child: &mut BackgroundChild) -> anyhow::Result<()> {
    let original = child.as_raw_handle();
    if !staging_membership(original)? {
        return Ok(());
    }
    let direct = current_direct_job()?;
    verify_launcher_job(direct)?;
    let output = child
        .stdout
        .take()
        .context("missing Windows staging evidence pipe")?;
    let input = child
        .stdin
        .as_mut()
        .context("missing Windows staging gate")?;
    let deadline = Instant::now() + STAGING_LIMIT;
    input
        .write_all(&[STAGING_QUERY])
        .context("request Windows staging evidence")?;
    let evidence = receive_staging(output, deadline)?;
    let current = current_direct_job()?;
    verify_managed_staging(original, current, evidence)?;
    if current != direct {
        return Err(io::Error::from(io::ErrorKind::InvalidData))
            .context("launcher Job observation changed during Windows staging");
    }
    if Instant::now() >= deadline {
        return Err(io::Error::from(io::ErrorKind::TimedOut))
            .context("Windows staging evidence expired before authorization");
    }
    Ok(())
}

pub(crate) fn background(
    command: &Command,
    stderr_log: Option<&std::fs::File>,
) -> anyhow::Result<BackgroundChild> {
    let mut child = spawn_background(command, stderr_log)?;
    if let Err(error) = verify_staging_job(&mut child) {
        child.stop()?;
        return Err(error);
    }
    drop(child.stdout.take());
    Ok(child)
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
    drop(child.stdin.take());
    stop_process(child.as_raw_handle())
}

fn stop_process(process: RawHandle) -> anyhow::Result<()> {
    check(unsafe { TerminateProcess(process.cast(), 1) })
        .or_else(|error| exit_code(process)?.map(|_| ()).ok_or(error))
        .context(UnverifiedStageExit)?;
    let result = unsafe { WaitForSingleObject(process.cast(), 5000) };
    anyhow::ensure!(result == WAIT_OBJECT_0, UnverifiedStageExit);
    Ok(())
}

pub(crate) struct Job {
    handle: Arc<OwnedHandle>,
    watch: Option<JobWatch>,
}

pub(crate) type JobInfrastructure = HashMap<u32, OwnedHandle>;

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

    fn process_ids(&self, capacity: usize) -> io::Result<Option<Vec<u32>>> {
        // The variable-length Win32 structure aligns its PID array to ULONG_PTR.
        let header = offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
        let slots = capacity.max(1);
        let bytes = slots
            .checked_mul(size_of::<usize>())
            .and_then(|bytes| bytes.checked_add(header))
            .and_then(|bytes| u32::try_from(bytes).ok())
            .ok_or_else(unverified_members)?;
        let mut buffer = vec![0usize; bytes as usize / size_of::<usize>()];
        let result = check(unsafe {
            QueryInformationJobObject(
                self.handle.as_raw_handle().cast(),
                JobObjectBasicProcessIdList,
                buffer.as_mut_ptr().cast(),
                bytes,
                null_mut(),
            )
        });
        if let Err(error) = result {
            return if error.raw_os_error() == Some(ERROR_MORE_DATA as i32) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        let list = unsafe { &*buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
        if list.NumberOfAssignedProcesses != list.NumberOfProcessIdsInList {
            return Ok(None);
        }
        let count = list.NumberOfProcessIdsInList as usize;
        if count > slots {
            return Err(unverified_members());
        }
        buffer[header / size_of::<usize>()..][..count]
            .iter()
            .map(|&pid| u32::try_from(pid).map_err(|_| unverified_members()))
            .collect::<io::Result<_>>()
            .map(Some)
    }

    // Call only once ConPTY exists and before any worker launch is authorized.
    pub(crate) fn capture_infrastructure(&self) -> io::Result<JobInfrastructure> {
        let mut capacity = self.active()?.max(1) as usize;
        let pids = loop {
            if let Some(pids) = self.process_ids(capacity)? {
                break pids;
            }
            capacity = capacity.checked_mul(2).ok_or_else(unverified_members)?;
        };
        let mut infrastructure = JobInfrastructure::new();
        for pid in pids {
            if let Some(process) = open_pid(pid)? {
                if self.contains(process.as_raw_handle())? {
                    self.track(process.as_handle())?;
                    infrastructure.insert(pid, process);
                }
            }
        }
        Ok(infrastructure)
    }

    pub(crate) fn only_infrastructure(
        &self,
        infrastructure: &JobInfrastructure,
    ) -> io::Result<bool> {
        let Some(pids) = self.process_ids(infrastructure.len())? else {
            return Ok(false);
        };
        for pid in pids {
            let Some(process) = infrastructure.get(&pid) else {
                return Ok(false);
            };
            // Test the pinned object after the PID snapshot so an old object's
            // PID cannot stand in for a live member that reused it.
            if exit_code(process.as_raw_handle())?.is_some()
                || !self.contains(process.as_raw_handle())?
            {
                return Ok(false);
            }
        }
        Ok(true)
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
    match unsafe { WaitForSingleObject(process.cast(), timeout_ms) } {
        WAIT_OBJECT_0 => {
            let mut code = 0;
            check(unsafe { GetExitCodeProcess(process.cast(), &mut code) })?;
            Ok(Some(code))
        }
        WAIT_TIMEOUT => Ok(None),
        _ => Err(io::Error::last_os_error()),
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
mod background_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use anyhow::ensure;
    use winapi::um::{winbase::CREATE_NEW_CONSOLE, winnt::JOB_OBJECT_LIMIT_BREAKAWAY_OK};

    const FIXTURE: &str = "WFC_TEST_PRIVATE_JOB_MEMBER";

    #[test]
    fn staging_checks_real_console_and_direct_job_before_authorization() -> anyhow::Result<()> {
        // Supply the launcher's policy only at the shared decision. The host
        // may itself have a terminating parent Job. Every child observation
        // and original-handle check below uses real Windows queries.
        let launcher = Some(JOB_OBJECT_LIMIT_BREAKAWAY_OK);
        with_staging_child(0, CREATE_NO_WINDOW, |original, evidence| {
            ensure!(!evidence.console && evidence.direct_job == Some(0));
            verify_managed_staging(original, launcher, evidence)
        })?;
        with_staging_child(0, CREATE_NEW_CONSOLE, |original, evidence| {
            ensure!(evidence.console);
            check_policy_refusal(
                verify_managed_staging(original, launcher, evidence),
                "staging process has a console",
            )
        })?;
        if has_console()? {
            with_staging_child(0, 0, |original, evidence| {
                ensure!(evidence.console);
                check_policy_refusal(
                    verify_managed_staging(original, launcher, evidence),
                    "staging process has a console",
                )
            })?;
        }
        with_staging_child(
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            CREATE_NO_WINDOW,
            |original, evidence| {
                ensure!(evidence.direct_job == Some(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE));
                check_policy_refusal(
                    verify_managed_staging(original, launcher, evidence),
                    "staging process has a terminating direct Job limit",
                )
            },
        )?;
        with_staging_child(0, CREATE_NO_WINDOW, |original, evidence| {
            check_policy_refusal(
                verify_managed_staging(
                    original,
                    Some(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE),
                    evidence,
                ),
                "launcher has a terminating direct Job limit",
            )
        })
    }

    fn check_policy_refusal(result: anyhow::Result<()>, reason: &str) -> anyhow::Result<()> {
        let Err(error) = result else {
            anyhow::bail!("staging unexpectedly accepted")
        };
        ensure!(
            error
                .downcast_ref::<EnclosingJob>()
                .is_some_and(|job| job.0 == reason),
            "{error:#}"
        );
        ensure!(
            error.downcast_ref::<io::Error>().map(io::Error::kind)
                == Some(io::ErrorKind::PermissionDenied)
        );
        Ok(())
    }

    fn with_staging_child(
        job_flags: u32,
        creation_flags: u32,
        verify: impl FnOnce(RawHandle, StagingEvidence) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let raw = unsafe { CreateJobObjectW(null_mut(), null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let _job = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        limits.BasicLimitInformation.LimitFlags = job_flags;
        check(unsafe {
            SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                (&raw mut limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        })?;
        let mut child = fixture_command("stage")?
            .creation_flags(creation_flags)
            .stderr(Stdio::piped())
            .spawn()?;
        let original = child.as_raw_handle();
        let observed = (|| -> anyhow::Result<_> {
            check(unsafe { AssignProcessToJobObject(raw, original.cast()) })?;
            ensure!(!in_job(unsafe { GetCurrentProcess() }.cast(), raw)? && in_job(original, raw)?);
            child
                .stdin
                .as_mut()
                .context("missing fixture input")?
                .write_all(&[STAGING_QUERY])?;
            let output = child
                .stderr
                .take()
                .context("missing fixture evidence pipe")?;
            receive_staging(output, Instant::now() + STAGING_LIMIT)
        })();
        let verified = observed.and_then(|evidence| verify(original, evidence));
        stop_staged(&mut child)?;
        assert!(exit_code(original)?.is_some());
        verified
    }

    #[test]
    fn staging_rejects_mismatched_pid_creation_and_membership() -> anyhow::Result<()> {
        with_staging_child(0, CREATE_NO_WINDOW, |original, mut evidence| {
            let launcher = Some(0);
            let pid = evidence.pid;
            let creation = evidence.creation;
            evidence.pid = 0;
            let invalid = |result: anyhow::Result<()>| -> anyhow::Result<()> {
                let Err(error) = result else {
                    anyhow::bail!("staging unexpectedly accepted")
                };
                ensure!(
                    error.downcast_ref::<io::Error>().map(io::Error::kind)
                        == Some(io::ErrorKind::InvalidData)
                );
                Ok(())
            };
            invalid(verify_managed_staging(
                original,
                launcher,
                StagingEvidence { ..evidence },
            ))?;
            evidence.pid = pid;
            evidence.creation = creation - 1;
            invalid(verify_managed_staging(
                original,
                launcher,
                StagingEvidence { ..evidence },
            ))?;
            evidence.creation = creation;
            evidence.direct_job = None;
            invalid(verify_managed_staging(original, launcher, evidence))
        })
    }

    #[test]
    fn staging_receipt_is_bounded_and_rejects_invalid_frames() -> anyhow::Result<()> {
        let (read, mut write) = io::pipe()?;
        write.write_all(b"partial")?;
        let error = receive_staging(read, Instant::now() + Duration::from_millis(75)).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::TimedOut)
        );
        drop(write);
        let invalid = &b"partial\n{}\n"[..];
        let error = receive_staging(invalid, Instant::now() + STAGING_LIMIT).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::InvalidData)
        );
        let error = receive_staging(invalid, Instant::now()).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::TimedOut)
        );
        Ok(())
    }

    #[test]
    fn staging_keeps_job_free_launch() -> anyhow::Result<()> {
        if current_direct_job()?.is_some() {
            eprintln!("Job-free launch requires a Job-free test host");
            return Ok(());
        }
        let mut child = background(&fixture_command("leaf")?, None)?;
        let member = staging_membership(child.as_raw_handle());
        drop(child.stdin.take());
        let exited = wait_for_exit(child.as_raw_handle(), 5000);
        if !matches!(exited, Ok(Some(_))) {
            child.stop()?;
        }
        assert!(!member?);
        assert_eq!(exited?, Some(0));
        Ok(())
    }

    #[test]
    fn staging_reports_membership_query_failure_without_job_classification() {
        let error = staging_membership(null_mut()).unwrap_err();
        assert!(error.to_string().contains("IsProcessInJob"));
        assert!(!error.is::<EnclosingJob>());
        assert_eq!(
            error.downcast_ref::<io::Error>().and_then(io::Error::raw_os_error),
            Some(winapi::shared::winerror::ERROR_INVALID_HANDLE as i32)
        );
    }

    pub(crate) fn fixture(kind: &str) -> io::Result<Child> {
        fixture_command(kind)?.spawn()
    }

    fn fixture_command(kind: &str) -> io::Result<Command> {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["--exact", "windows_process::tests::job_member_fixture", "--nocapture"])
            .env(FIXTURE, kind)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        Ok(command)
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
            Ok("stage") => {
                // The harness writes only after assigning its own Job. Use
                // stderr for the reply so the test runner's stdout is separate.
                let mut query = [0];
                io::stdin().read_exact(&mut query)?;
                ensure!(query == [STAGING_QUERY]);
                let mut output = io::stderr().lock();
                serde_json::to_writer(&mut output, &staging_evidence()?)?;
                output.write_all(b"\n")?;
                drop(output);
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
