//! The Codex local control endpoint uses WebSocket framing over AF_UNIX.
#[cfg(any(target_os = "linux", windows, test))]
use anyhow::ensure;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use socket2::{Domain, SockAddr, Socket, Type};
#[cfg(target_os = "linux")]
use std::{fs, path::PathBuf};
use std::{
    io::{self, Read, Write},
    path::Path,
    time::{Duration, Instant},
};
use tungstenite::{client::client_with_config, protocol::WebSocketConfig, Message, WebSocket};

#[cfg(windows)]
mod windows;

const MAX_MESSAGE: usize = 8 * 1024 * 1024;

pub(super) struct Connection(WebSocket<BoundedSocket>);

impl Connection {
    pub(super) fn connect(
        path: &Path,
        deadline: Instant,
        #[cfg(windows)] socket_explicit: bool,
    ) -> Result<Self> {
        #[cfg(target_os = "linux")]
        let endpoint = linux_socket_path(path, || {
            let temporary_root = fs::canonicalize("/tmp")?;
            let uid = unsafe { libc::geteuid() };
            Ok(temporary_root.join(format!("codex-daemon-{uid}")))
        })?;
        #[cfg(windows)]
        let (endpoint, _directory) = windows::validate_path(path)?;
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)
            .context("open native AF_UNIX socket for Codex")?;
        socket
            .connect_timeout(&SockAddr::unix(endpoint)?, time_left(deadline)?)
            .with_context(|| format!("connect Codex control socket {}", path.display()))?;
        let socket = BoundedSocket { socket, deadline };
        authenticate_and_upgrade(socket, |io| {
            #[cfg(target_os = "linux")]
            return verify_peer(&io.socket);
            #[cfg(windows)]
            return windows::peer_identity(&io.socket)?.verify(socket_explicit);
        })
        .map(Self)
    }

    pub(super) fn deadline(&mut self, deadline: Instant) {
        self.0.get_mut().deadline = deadline;
    }

    pub(super) fn write(&mut self, packet: &Value) -> Result<()> {
        self.0
            .send(Message::text(serde_json::to_string(packet)?))
            .map_err(transport_error)
    }

    pub(super) fn read(&mut self) -> Result<Value> {
        loop {
            time_left(self.0.get_ref().deadline)?;
            match self.0.read().map_err(transport_error)? {
                Message::Text(text) => {
                    return serde_json::from_str(text.as_str())
                        .map_err(|_| anyhow::anyhow!("invalid JSON from Codex control socket"));
                }
                Message::Close(_) => bail!("Codex control socket closed"),
                Message::Ping(_) => self.0.flush().map_err(transport_error)?,
                Message::Pong(_) => (),
                _ => bail!("unexpected WebSocket frame from Codex control socket"),
            }
        }
    }
}

pub(super) fn authenticate_and_upgrade<S: Read + Write>(
    io: S,
    authenticate: impl FnOnce(&S) -> Result<()>,
) -> Result<WebSocket<S>> {
    // The HTTP upgrade is the first write to the peer.
    authenticate(&io)?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
        .max_write_buffer_size(MAX_MESSAGE);
    let (websocket, _) = client_with_config("ws://localhost/", io, Some(config))
        .map_err(|error| match error {
            tungstenite::HandshakeError::Failure(error) => transport_error(error),
            _ => anyhow::anyhow!("Codex control socket handshake incomplete"),
        })
        .context("upgrade Codex control socket to WebSocket")?;
    Ok(websocket)
}

#[cfg(any(windows, test))]
pub(super) struct WindowsPeer {
    pub same_user: bool,
    pub current_elevated: bool,
    pub peer_elevated: bool,
}

#[cfg(any(windows, test))]
impl WindowsPeer {
    pub(super) fn verify(self, socket_explicit: bool) -> Result<()> {
        ensure!(
            self.same_user,
            "Windows Codex socket peer belongs to another user"
        );
        ensure!(
            self.current_elevated == self.peer_elevated,
            "Windows Codex socket peer has a different elevation level"
        );
        ensure!(
            socket_explicit || !self.peer_elevated,
            "the default Windows Codex socket requires a non-elevated current-user peer"
        );
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn linux_socket_path(
    path: &Path,
    daemon_directory: impl FnOnce() -> Result<PathBuf>,
) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt},
    };

    let entry = fs::symlink_metadata(path)
        .with_context(|| format!("open Codex control socket {}", path.display()))?;
    let uid = unsafe { libc::geteuid() };
    ensure!(
        entry.uid() == uid,
        "Codex control socket path belongs to another user"
    );

    if !entry.file_type().is_symlink() {
        ensure!(
            entry.file_type().is_socket(),
            "Codex control path must be a socket"
        );
        return Ok(path.to_owned());
    }

    // Match Codex 0.172's rendezvous path derivation. Connect by the verified
    // physical path to avoid following the alias again and to support long names.
    let directory = daemon_directory()?;
    let parent = fs::canonicalize(path.parent().context("Codex control path has no parent")?)?;
    let name = path
        .file_name()
        .context("Codex control path has no file name")?;
    let parent_meta = fs::metadata(&parent)?;
    ensure!(
        parent_meta.is_dir()
            && (parent_meta.uid() == uid || parent_meta.uid() == 0)
            && (parent_meta.mode() & 0o022 == 0 || parent_meta.mode() & 0o1000 != 0),
        "Codex socket alias has an unsafe parent directory"
    );
    let hash = Sha256::digest(parent.join(name).as_os_str().as_bytes());
    let endpoint = directory.join(format!("{hash:x}"));
    ensure!(
        fs::read_link(path)? == endpoint,
        "Codex socket link is not its native rendezvous alias"
    );
    let private_dir =
        fs::symlink_metadata(&directory).context("open Codex private socket directory")?;
    ensure!(
        private_dir.is_dir() && private_dir.uid() == uid && private_dir.mode() & 0o777 == 0o700,
        "Codex socket alias requires a current-user private directory"
    );
    let socket = fs::symlink_metadata(&endpoint).context("open Codex rendezvous socket")?;
    ensure!(
        socket.file_type().is_socket() && socket.uid() == uid && socket.mode() & 0o777 == 0o600,
        "Codex socket alias must point to a current-user private socket"
    );
    Ok(endpoint)
}

#[cfg(target_os = "linux")]
fn verify_peer(socket: &Socket) -> Result<()> {
    use std::{mem, os::fd::AsRawFd};

    let mut peer = mem::MaybeUninit::<libc::ucred>::uninit();
    let mut size = mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the socket is connected, and getsockopt can write at most size bytes.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            peer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error()).context("read Codex socket peer credentials");
    }
    ensure!(
        size as usize == mem::size_of::<libc::ucred>(),
        "invalid Codex peer credentials"
    );
    // SAFETY: the successful query returned a complete ucred.
    let peer = unsafe { peer.assume_init() };
    ensure!(
        peer.uid == unsafe { libc::geteuid() },
        "Codex socket peer belongs to another user"
    );
    Ok(())
}

fn transport_error(error: tungstenite::Error) -> anyhow::Error {
    match error {
        tungstenite::Error::Io(error) => error.into(),
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => {
            anyhow::anyhow!("Codex control socket closed")
        }
        // Responses and protocol error details may contain receipt content.
        _ => anyhow::anyhow!("Codex control socket WebSocket protocol error"),
    }
}

struct BoundedSocket {
    socket: Socket,
    deadline: Instant,
}

impl Read for BoundedSocket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.socket
            .set_read_timeout(Some(time_left(self.deadline)?))?;
        self.socket.read(buffer)
    }
}

impl Write for BoundedSocket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.socket
            .set_write_timeout(Some(time_left(self.deadline)?))?;
        self.socket.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn time_left(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Codex request deadline expired",
        ));
    }
    // Winsock converts durations to whole milliseconds.
    Ok(left.max(Duration::from_millis(1)))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{symlink, DirBuilderExt, PermissionsExt},
    };

    #[test]
    fn rejects_non_native_aliases_and_non_socket_targets() -> Result<()> {
        let root = std::env::temp_dir().join(format!("wfc-codex-socket-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = (|| -> Result<()> {
            let alias = root.join("control.sock");
            let private = root.join("codex-daemon-private");
            fs::DirBuilder::new().mode(0o700).create(&private)?;
            let resolve = || {
                linux_socket_path(&alias, || Ok(private.clone()))
                    .unwrap_err()
                    .to_string()
            };

            fs::write(&alias, "not a socket")?;
            assert!(resolve().contains("path must be a socket"));
            fs::remove_file(&alias)?;
            symlink(private.join("arbitrary"), &alias)?;
            assert!(resolve().contains("not its native rendezvous alias"));

            let rendezvous = fs::canonicalize(&root)?.join("control.sock");
            let endpoint = private.join(format!(
                "{:x}",
                Sha256::digest(rendezvous.as_os_str().as_bytes())
            ));
            fs::remove_file(&alias)?;
            symlink(&endpoint, &alias)?;
            fs::set_permissions(&private, fs::Permissions::from_mode(0o755))?;
            assert!(resolve().contains("current-user private directory"));
            fs::set_permissions(&private, fs::Permissions::from_mode(0o700))?;
            assert!(resolve().contains("open Codex rendezvous socket"));
            fs::write(&endpoint, "not a socket")?;
            fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600))?;
            assert!(resolve().contains("private socket"));
            fs::remove_file(&endpoint)?;
            symlink(private.join("next-link"), &endpoint)?;
            assert!(resolve().contains("private socket"));
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }
}
