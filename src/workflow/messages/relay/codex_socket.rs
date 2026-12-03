//! The Codex local control endpoint uses WebSocket framing over AF_UNIX.
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use socket2::{Domain, SockAddr, Socket, Type};
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
    time::{Duration, Instant},
};
use tungstenite::{client::client_with_config, protocol::WebSocketConfig, Message, WebSocket};

const MAX_MESSAGE: usize = 8 * 1024 * 1024;

pub(super) struct Connection(WebSocket<BoundedSocket>);

impl Connection {
    pub(super) fn connect(path: &Path, deadline: Instant) -> Result<Self> {
        let file = fs::symlink_metadata(path)
            .with_context(|| format!("open Codex control socket {}", path.display()))?;
        ensure!(
            !file.file_type().is_symlink(),
            "Codex control socket is a symlink"
        );
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            ensure!(
                file.file_type().is_socket() && file.uid() == unsafe { libc::geteuid() },
                "Codex control socket must belong to the current user"
            );
        }
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket
            .connect_timeout(&SockAddr::unix(path)?, time_left(deadline)?)
            .with_context(|| format!("connect Codex control socket {}", path.display()))?;
        #[cfg(target_os = "linux")]
        verify_peer(&socket)?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE))
            .max_write_buffer_size(MAX_MESSAGE);
        let socket = BoundedSocket { socket, deadline };
        let (websocket, _) = client_with_config("ws://localhost/", socket, Some(config))
            .map_err(|error| match error {
                tungstenite::HandshakeError::Failure(error) => transport_error(error),
                _ => anyhow::anyhow!("Codex control socket handshake incomplete"),
            })
            .context("upgrade Codex control socket to WebSocket")?;
        Ok(Self(websocket))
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
