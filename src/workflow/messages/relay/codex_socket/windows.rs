//! Match Codex 0.172's Windows private directory and socket peer checks.
//!
//! Adapted from codex-rs/uds/src/windows_socket_validation.rs and windows_peer.rs
//! in OpenAI Codex commit 3d86e43b075adeba2193ec5c22ac92f55afd82e6.
//! Copyright 2025 OpenAI. The adapted portions are licensed under Apache-2.0.
//! WFC uses synchronous Winsock, validates the endpoint tag, and checks tokens
//! for explicit endpoints too. See licenses/codex/LICENSE and NOTICE.
use super::WindowsPeer;
use anyhow::{ensure, Context, Result};
use socket2::Socket;
use std::{
    fs, io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, AsRawSocket, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{self, null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{LocalFree, HANDLE, INVALID_HANDLE_VALUE},
    Networking::WinSock::{WSAGetLastError, WSAIoctl, SIO_AF_UNIX_GETPEERPID, SOCKET_ERROR},
    Security::{
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
        EqualSid, GetAce, GetSecurityDescriptorControl, GetTokenInformation, TokenElevation,
        TokenUser, ACCESS_ALLOWED_ACE, ACE_HEADER, CONTAINER_INHERIT_ACE,
        DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION, PSID,
        SE_DACL_PROTECTED, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::{
        CreateFileW, FindClose, FindFirstFileW, GetFileInformationByHandle,
        BY_HANDLE_FILE_INFORMATION, FILE_ALL_ACCESS, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING, READ_CONTROL, WIN32_FIND_DATAW,
    },
    System::{
        SystemServices::{ACCESS_ALLOWED_ACE_TYPE, IO_REPARSE_TAG_AF_UNIX},
        Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
};

pub(super) fn validate_path(path: &Path) -> Result<(PathBuf, OwnedHandle)> {
    ensure!(
        !path.as_os_str().encode_wide().any(|unit| unit == 0),
        "invalid NUL in Windows Codex socket path"
    );
    let name = path.file_name().context("missing Codex socket name")?;
    ensure!(
        name.to_str()
            .is_some_and(|name| !name.contains(['*', '?', ':'])),
        "invalid Windows Codex socket name"
    );
    let directory = path.parent().context("missing Codex socket directory")?;
    let base = fs::canonicalize(
        directory
            .parent()
            .context("missing parent of Codex socket directory")?,
    )
    .context("resolve parent of Codex socket directory")?;
    let directory_name = directory
        .file_name()
        .context("missing Codex socket directory name")?;
    let directory = base.join(directory_name);
    let guard = open_directory(&directory)?;
    let token = process_token(unsafe { GetCurrentProcess() })?;
    let user = TokenUserBuffer::read(&token)?;
    ensure!(
        private_to(guard.as_raw_handle(), user.sid())?,
        "Codex socket directory must have a protected, current-user-only ACL"
    );

    let endpoint = directory.join(name);
    let mut entry = WIN32_FIND_DATAW::default();
    let lookup = unsafe { FindFirstFileW(wide(&endpoint).as_ptr(), &mut entry) };
    ensure!(
        lookup != INVALID_HANDLE_VALUE,
        "inspect Windows Codex socket: {}",
        io::Error::last_os_error()
    );
    unsafe { FindClose(lookup) };
    ensure!(
        entry.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && entry.dwReserved0 == IO_REPARSE_TAG_AF_UNIX,
        "Codex control path is not a native Windows AF_UNIX socket"
    );
    Ok((endpoint, guard))
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn open_directory(path: &Path) -> Result<OwnedHandle> {
    // Omitting delete sharing pins the directory through the connection.
    let handle = unsafe {
        CreateFileW(
            wide(path).as_ptr(),
            READ_CONTROL | FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    ensure!(
        handle != INVALID_HANDLE_VALUE,
        "open Windows Codex socket directory: {}",
        io::Error::last_os_error()
    );
    let guard = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    ensure!(
        unsafe { GetFileInformationByHandle(handle, &mut info) } != 0,
        "inspect Windows Codex socket directory: {}",
        io::Error::last_os_error()
    );
    ensure!(
        info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
            == FILE_ATTRIBUTE_DIRECTORY,
        "Codex socket directory must be a real directory"
    );
    Ok(guard)
}

fn private_to(directory: HANDLE, user: PSID) -> Result<bool> {
    let mut owner = null_mut();
    let mut acl = null_mut();
    let mut descriptor = null_mut();
    let status = unsafe {
        GetSecurityInfo(
            directory,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32))
            .context("read Windows Codex socket directory owner and ACL");
    }

    // All pointers into the security descriptor are valid until LocalFree.
    let trusted = unsafe {
        let mut control = 0;
        let mut revision = 0;
        let mut rule = null_mut();
        !descriptor.is_null()
            && !owner.is_null()
            && EqualSid(owner, user) != 0
            && GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) != 0
            && control & SE_DACL_PROTECTED != 0
            && !acl.is_null()
            && (*acl).AceCount == 1
            && GetAce(acl, 0, &mut rule) != 0
            && !rule.is_null()
            && (*rule.cast::<ACE_HEADER>()).AceType == ACCESS_ALLOWED_ACE_TYPE as u8
            && (*rule.cast::<ACE_HEADER>()).AceFlags
                == (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE) as u8
            && (*rule.cast::<ACCESS_ALLOWED_ACE>()).Mask == FILE_ALL_ACCESS
            && EqualSid(
                ptr::addr_of_mut!((*rule.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast(),
                user,
            ) != 0
    };
    unsafe { LocalFree(descriptor) };
    Ok(trusted)
}

pub(super) fn peer_identity(socket: &Socket) -> Result<WindowsPeer> {
    let mut pid = 0u32;
    let mut returned = 0;
    let size = size_of::<u32>() as u32;
    let result = unsafe {
        WSAIoctl(
            socket.as_raw_socket() as _,
            SIO_AF_UNIX_GETPEERPID,
            null(),
            0,
            ptr::addr_of_mut!(pid).cast(),
            size,
            &mut returned,
            null_mut(),
            None,
        )
    };
    if result == SOCKET_ERROR {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }))
            .context("authenticate Windows Codex socket peer via SIO_AF_UNIX_GETPEERPID");
    }
    // Older Windows versions can report a PID with a zero byte count.
    ensure!(
        pid != 0 && (returned == 0 || returned == size),
        "Windows Codex socket peer PID unavailable"
    );

    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    ensure!(
        !process.is_null(),
        "open Windows Codex socket peer process: {}",
        io::Error::last_os_error()
    );
    let peer_process = unsafe { OwnedHandle::from_raw_handle(process) };
    let peer = process_token(peer_process.as_raw_handle())?;
    let current = process_token(unsafe { GetCurrentProcess() })?;
    let peer_user = TokenUserBuffer::read(&peer)?;
    let current_user = TokenUserBuffer::read(&current)?;
    Ok(WindowsPeer {
        same_user: unsafe { EqualSid(peer_user.sid(), current_user.sid()) } != 0,
        current_elevated: elevated(&current)?,
        peer_elevated: elevated(&peer)?,
    })
}

fn process_token(process: HANDLE) -> Result<OwnedHandle> {
    let mut token = null_mut();
    ensure!(
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } != 0,
        "open Windows Codex socket identity token: {}",
        io::Error::last_os_error()
    );
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

fn elevated(token: &OwnedHandle) -> Result<bool> {
    let mut result = TOKEN_ELEVATION::default();
    let mut actual = 0;
    let size = size_of::<TOKEN_ELEVATION>() as u32;
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            ptr::addr_of_mut!(result).cast(),
            size,
            &mut actual,
        )
    };
    ensure!(
        ok != 0,
        "read Windows Codex socket elevation: {}",
        io::Error::last_os_error()
    );
    ensure!(actual == size, "incomplete Windows Codex socket elevation");
    Ok(result.TokenIsElevated != 0)
}

// TOKEN_USER contains a pointer into the same allocation.
struct TokenUserBuffer(Vec<usize>);

impl TokenUserBuffer {
    fn read(token: &OwnedHandle) -> Result<Self> {
        let mut size = 0;
        unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size) };
        ensure!(
            size as usize >= size_of::<TOKEN_USER>(),
            "size Windows Codex socket user identity: {}",
            io::Error::last_os_error()
        );
        let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        let mut actual = 0;
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size,
                &mut actual,
            )
        };
        ensure!(
            ok != 0,
            "read Windows Codex socket user identity: {}",
            io::Error::last_os_error()
        );
        ensure!(
            actual >= size_of::<TOKEN_USER>() as u32,
            "incomplete Windows Codex socket user identity"
        );
        let user = Self(buffer);
        ensure!(
            !user.sid().is_null(),
            "missing Windows Codex socket user SID"
        );
        Ok(user)
    }

    fn sid(&self) -> PSID {
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }
}
