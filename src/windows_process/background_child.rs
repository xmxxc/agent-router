//! Spawn the relay and guardian with only their private standard handles.
use super::{check, exit_code, stop_process};
use std::{
    env,
    ffi::OsStr,
    fs::File,
    io::{self, PipeReader, PipeWriter},
    mem::{size_of, size_of_val, zeroed},
    os::windows::{
        ffi::OsStrExt,
        io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle},
    },
    path::{Component, Path, Prefix},
    process::Command,
    ptr::{null, null_mut},
};
use winapi::{
    shared::{
        minwindef::{MAX_PATH, TRUE},
        winerror::ERROR_ACCESS_DENIED,
    },
    um::{
        handleapi::DuplicateHandle,
        processthreadsapi::{
            CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess,
            InitializeProcThreadAttributeList, UpdateProcThreadAttribute,
            LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
        },
        stringapiset::CompareStringOrdinal,
        winbase::{
            CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT,
            EXTENDED_STARTUPINFO_PRESENT, STARTF_USESTDHANDLES, STARTUPINFOEXW,
        },
        winnt::{DUPLICATE_SAME_ACCESS, HANDLE},
    },
};

pub(crate) struct BackgroundChild {
    process: OwnedHandle,
    pid: u32,
    pub(crate) stdin: Option<PipeWriter>,
    pub(super) stdout: Option<PipeReader>,
}

impl BackgroundChild {
    pub(crate) fn id(&self) -> u32 {
        self.pid
    }

    pub(crate) fn try_wait(&self) -> io::Result<Option<u32>> {
        exit_code(self.as_raw_handle())
    }

    pub(crate) fn stop(&mut self) -> anyhow::Result<()> {
        drop(self.stdin.take());
        stop_process(self.as_raw_handle())
    }
}

impl AsRawHandle for BackgroundChild {
    fn as_raw_handle(&self) -> RawHandle {
        self.process.as_raw_handle()
    }
}

// The callers re-execute a known binary with ordinary arguments, environment
// overrides and the inherited working directory. They spawn from a CLI
// process with no concurrent launches using legacy broad inheritance.
pub(super) fn spawn_background(
    command: &Command,
    stderr_log: Option<&File>,
) -> io::Result<BackgroundChild> {
    let program = application_name(command.get_program())?;
    let command_line = command_line(command)?;
    let mut environment = environment(command)?;
    let env = environment
        .as_mut()
        .map_or(null_mut(), |block| block.as_mut_ptr().cast());

    let (child_input, input) = io::pipe()?;
    let (output, child_output) = io::pipe()?;
    let sink;
    let stderr = match stderr_log {
        Some(log) => log,
        None => {
            sink = File::options().write(true).open(r"\\.\NUL")?;
            &sink
        }
    };
    // Rust's Command::spawn enables broad inheritance even with redirected
    // stdio. Only the child ends and its stderr destination are inheritable
    // copies here. The parent pipe ends and the caller's handles are untouched.
    let child_input = inheritable(child_input.as_handle())?;
    let child_output = inheritable(child_output.as_handle())?;
    let child_error = inheritable(stderr.as_handle())?;
    let handles =
        [&child_input, &child_output, &child_error].map(|handle| handle.as_raw_handle().cast());
    let mut allowed = HandleList::new(&handles)?;
    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        startup.StartupInfo.hStdInput,
        startup.StartupInfo.hStdOutput,
        startup.StartupInfo.hStdError,
    ] = handles;
    startup.lpAttributeList = allowed.as_ptr();

    let mut create = |extra_flags| -> io::Result<PROCESS_INFORMATION> {
        // CreateProcessW may modify the command line even on failure.
        let mut line = command_line.clone();
        let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
        check(unsafe {
            CreateProcessW(
                program.as_ptr(),
                line.as_mut_ptr(),
                null_mut(),
                null_mut(),
                TRUE,
                CREATE_NO_WINDOW
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT
                    | extra_flags,
                env,
                null(),
                (&raw mut startup).cast(),
                &mut info,
            )
        })?;
        Ok(info)
    };
    let info = match create(CREATE_BREAKAWAY_FROM_JOB) {
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            // An enclosing Job can grant silent breakaway without granting
            // the explicit creation flag.
            create(0)
        }
        result => result,
    }?;
    let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess.cast()) };
    let _thread = unsafe { OwnedHandle::from_raw_handle(info.hThread.cast()) };
    Ok(BackgroundChild {
        process,
        pid: info.dwProcessId,
        stdin: Some(input),
        stdout: Some(output),
    })
}

fn inheritable(handle: BorrowedHandle<'_>) -> io::Result<OwnedHandle> {
    let mut copy = null_mut();
    unsafe {
        let process = GetCurrentProcess();
        check(DuplicateHandle(
            process,
            handle.as_raw_handle().cast(),
            process,
            &mut copy,
            0,
            TRUE,
            DUPLICATE_SAME_ACCESS,
        ))?;
        Ok(OwnedHandle::from_raw_handle(copy.cast()))
    }
}

struct HandleList<'a> {
    storage: Vec<usize>,
    // Windows borrows the array until DeleteProcThreadAttributeList.
    _handles: &'a [HANDLE],
}

impl<'a> HandleList<'a> {
    fn new(handles: &'a [HANDLE]) -> io::Result<Self> {
        // PROC_THREAD_ATTRIBUTE_HANDLE_LIST from the Windows SDK.
        const HANDLE_LIST: usize = 0x0002_0002;
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        check(unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &mut bytes)
        })?;
        let mut list = Self {
            storage,
            _handles: handles,
        };
        check(unsafe {
            UpdateProcThreadAttribute(
                list.as_ptr(),
                0,
                HANDLE_LIST,
                handles.as_ptr().cast_mut().cast(),
                size_of_val(handles),
                null_mut(),
                null_mut(),
            )
        })?;
        Ok(list)
    }

    fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage.as_mut_ptr().cast()
    }
}

impl Drop for HandleList<'_> {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let units: Vec<_> = value.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"));
    }
    Ok(units)
}

fn application_name(program: &OsStr) -> io::Result<Vec<u16>> {
    let mut units = wide(program)?;
    if units.len() >= MAX_PATH {
        // current_exe provides an absolute, normalized path. Keep long
        // DOS and UNC paths usable with legacy Win32 path handling.
        if let Some(Component::Prefix(prefix)) = Path::new(program).components().next() {
            match prefix.kind() {
                Prefix::Disk(_) => drop(units.splice(..0, r"\\?\".encode_utf16())),
                Prefix::UNC(..) => drop(units.splice(..2, r"\\?\UNC\".encode_utf16())),
                _ => (),
            }
        }
    }
    units.push(0);
    Ok(units)
}

fn command_line(command: &Command) -> io::Result<Vec<u16>> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    let mut line = vec![QUOTE];
    line.extend(wide(command.get_program())?);
    line.push(QUOTE);
    for arg in command.get_args() {
        line.extend([b' ' as u16, QUOTE]);
        let mut slashes = 0;
        for unit in wide(arg)? {
            if unit == SLASH {
                slashes += 1;
                continue;
            }
            // The Windows argv parser treats backslashes before quotes
            // specially. Double them and escape the quote itself.
            let escaped = if unit == QUOTE {
                2 * slashes + 1
            } else {
                slashes
            };
            line.extend(std::iter::repeat_n(SLASH, escaped));
            line.push(unit);
            slashes = 0;
        }
        line.extend(std::iter::repeat_n(SLASH, 2 * slashes));
        line.push(QUOTE);
    }
    line.push(0);
    Ok(line)
}

fn environment(command: &Command) -> io::Result<Option<Vec<u16>>> {
    let changes = command.get_envs();
    if changes.len() == 0 {
        return Ok(None);
    }
    // Use Windows' case-insensitive ordering for overrides and for the block.
    const CSTR_EQUAL: i32 = 2;
    let compare = |a: &[u16], b: &[u16]| unsafe {
        CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, TRUE)
            .cmp(&CSTR_EQUAL)
    };
    let mut entries: Vec<_> = env::vars_os()
        .map(|(key, value)| Ok((wide(&key)?, wide(&value)?)))
        .collect::<io::Result<_>>()?;
    for (key, value) in changes {
        let key = wide(key)?;
        entries.retain(|(existing, _)| !compare(existing, &key).is_eq());
        if let Some(value) = value {
            entries.push((key, wide(value)?));
        }
    }
    entries.sort_unstable_by(|(a, _), (b, _)| compare(a, b));
    let mut block = Vec::new();
    for (key, value) in entries {
        block.extend(key);
        block.push(b'=' as u16);
        block.extend(value);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(Some(block))
}
