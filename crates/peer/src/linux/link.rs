use super::*;
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
};
use std::{
    io::BufReader,
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    sync::Arc,
};
use tungstenite::{protocol::WebSocketConfig, Message, WebSocket};
mod mailbox;
#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "mode")]
enum Route {
    Ssh {
        target: String,
        port: u16,
        identity: String,
        known: String,
    },
    Wss {
        tls: Tls,
    },
    Mailbox {
        tls: Tls,
    },
    Hub {
        tls: Tls,
        second: String,
    },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tls {
    addr: SocketAddr,
    server: String,
    ca: String,
    cert: String,
    key: String,
    pin: String,
}
fn route(name: &str) -> Result<Route> {
    ensure!(label(name), "alias");
    Ok(serde_json::from_str(&file(
        root()?.join(format!("{name}.json")),
    )?)?)
}
trait Wire {
    fn send(&mut self, b: &[u8]) -> Result<()>;
    fn recv(&mut self) -> Result<Vec<u8>>;
}
struct Pipe<R, W>(R, W);
impl<R: Read, W: Write> Wire for Pipe<R, W> {
    fn send(&mut self, b: &[u8]) -> Result<()> {
        write_frame(&mut self.1, b)
    }
    fn recv(&mut self) -> Result<Vec<u8>> {
        read_frame(&mut self.0)
    }
}
impl<S: Read + Write> Wire for WebSocket<S> {
    fn send(&mut self, b: &[u8]) -> Result<()> {
        ensure!(b.len() <= MAX, "oversize");
        WebSocket::send(self, Message::binary(b.to_vec()))?;
        Ok(())
    }
    fn recv(&mut self) -> Result<Vec<u8>> {
        match self.read()? {
            Message::Binary(b) if !b.is_empty() && b.len() <= MAX => Ok(b.to_vec()),
            _ => bail!("expected_binary"),
        }
    }
}
fn ws() -> Option<WebSocketConfig> {
    Some(
        WebSocketConfig::default()
            .max_frame_size(Some(MAX))
            .max_message_size(Some(MAX)),
    )
}
fn timeout(s: &TcpStream) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    Ok(())
}
impl Tls {
    fn material(
        &self,
    ) -> Result<(
        RootCertStore,
        Vec<rustls::pki_types::CertificateDer<'static>>,
        rustls::pki_types::PrivateKeyDer<'static>,
    )> {
        let certs = |path: &str| -> Result<Vec<_>> {
            Ok(
                rustls_pemfile::certs(&mut BufReader::new(fs::File::open(path)?))
                    .collect::<std::io::Result<Vec<_>>>()?,
            )
        };
        let mut ca = RootCertStore::empty();
        for c in certs(&self.ca)? {
            ca.add(c)?
        }
        let key = rustls_pemfile::private_key(&mut BufReader::new(fs::File::open(&self.key)?))?
            .context("tls_key")?;
        Ok((ca, certs(&self.cert)?, key))
    }
    fn dial(&self) -> Result<impl Wire> {
        let (ca, cert, key) = self.material()?;
        let cfg =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(ca)
                .with_client_auth_cert(cert, key)?;
        let mut stream = TcpStream::connect_timeout(&self.addr, Duration::from_secs(6))
            .context("unreachable")?;
        timeout(&stream)?;
        let mut tls = ClientConnection::new(Arc::new(cfg), self.server.clone().try_into()?)?;
        while tls.is_handshaking() {
            tls.complete_io(&mut stream)?;
        }
        ensure!(
            hash(&tls.peer_certificates().context("tls_identity")?[0]) == self.pin,
            "certificate_pin"
        );
        let (socket, _) = tungstenite::client::client_with_config(
            format!("wss://{}/wfc", self.server),
            StreamOwned::new(tls, stream),
            ws(),
        )?;
        Ok(socket)
    }
    fn accept(&self, mut stream: TcpStream, second: Option<&str>) -> Result<(impl Wire, bool)> {
        timeout(&stream)?;
        let (ca, cert, key) = self.material()?;
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(ca),
            Arc::new(rustls::crypto::ring::default_provider()),
        )
        .build()?;
        let cfg =
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_client_cert_verifier(verifier)
                .with_single_cert(cert, key)?;
        let mut tls = ServerConnection::new(Arc::new(cfg))?;
        while tls.is_handshaking() {
            tls.complete_io(&mut stream)?;
        }
        let pin = hash(&tls.peer_certificates().context("tls_identity")?[0]);
        ensure!(
            pin == self.pin || Some(pin.as_str()) == second,
            "client_pin"
        );
        Ok((
            tungstenite::accept_with_config(StreamOwned::new(tls, stream), ws())
                .map_err(|_| anyhow::anyhow!("upgrade"))?,
            pin != self.pin,
        ))
    }
}
#[derive(Serialize, Deserialize, PartialEq)]
struct Proof {
    version: u8,
    mode: String,
    from: Card,
    to: Card,
    dial: bool,
    challenge: String,
    response: String,
    capability: String,
}
#[derive(Serialize, Deserialize)]
struct Turn {
    session: String,
    index: u64,
    data: Option<String>,
    receipt: Option<String>,
}
fn exchange(w: &mut dyn Wire, dial: bool, data: &str) -> Result<Vec<u8>> {
    if dial {
        w.send(data.as_bytes())?;
        w.recv()
    } else {
        let b = w.recv()?;
        w.send(data.as_bytes())?;
        Ok(b)
    }
}
fn leased(db: &Connection, name: &str, lease: &str) -> Result<()> {
    ensure!(
        db.execute(
            "update peers set last_seen=?,error=null where alias=? and lease=? and revoked=0",
            params![now(), name, lease]
        )? == 1,
        "disconnected"
    );
    Ok(())
}
fn claim(db: &Connection, name: &str) -> Result<String> {
    let lease = id();
    ensure!(db.execute("update peers set lease=?,last_seen=? where alias=? and revoked=0 and (lease is null or last_seen<?)",params![lease,now(),name,now()-30])?==1,"busy_or_revoked");
    Ok(lease)
}
fn direct(
    db: &mut Connection,
    name: &str,
    w: &mut dyn Wire,
    dial: bool,
    mode: &str,
    existing: Option<&str>,
) -> Result<()> {
    let me = device(db)?;
    let p = peer(db, name)?;
    let nonce = id();
    let other = String::from_utf8(exchange(w, dial, &nonce)?)?;
    ensure!(
        other.len() == 22 && label(&other) && nonce != other,
        "challenge"
    );
    let proof = |ours: bool| Proof {
        version: 1,
        mode: mode.into(),
        from: if ours { me.card.clone() } else { p.clone() },
        to: if ours { p.clone() } else { me.card.clone() },
        dial: dial == ours,
        challenge: if ours { other.clone() } else { nonce.clone() },
        response: if ours { nonce.clone() } else { other.clone() },
        capability: "wfc-ledger-1".into(),
    };
    let k = me.signer()?;
    let b = exchange(w, dial, &sign(&k, &proof(true))?)?;
    ensure!(
        verify::<Proof>(&p, std::str::from_utf8(&b)?)? == proof(false),
        "handshake"
    );
    let session = hash(encode(&proof(dial))?);
    let lease = match existing {
        Some(v) => v.to_owned(),
        None => claim(db, name)?,
    };
    let result = (|| {
        let mut receipt = None;
        for index in 0..u64::MAX {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            leased(&tx, name, &lease)?;
            ensure!(
                device(&tx)?.card == me.card && peer(&tx, name)? == p,
                "rotated"
            );
            let data = pending(&tx, name)?;
            tx.commit()?;
            let turn = Turn {
                session: session.clone(),
                index,
                data,
                receipt,
            };
            let b = exchange(w, dial, &sign(&k, &turn)?)?;
            let got: Turn = verify(&p, std::str::from_utf8(&b)?)?;
            ensure!(got.index == index && got.session == session, "replay");
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            leased(&tx, name, &lease)?;
            if let Some(r) = got.receipt {
                confirm(&tx, name, &r)?
            }
            receipt = got.data.map(|s| receive(&tx, name, &s)).transpose()?;
            tx.commit()?;
            if dial {
                thread::sleep(Duration::from_millis(300))
            }
        }
        Ok(())
    })();
    if existing.is_none() {
        release(db, name, &lease)?
    }
    result
}
fn release(db: &Connection, name: &str, lease: &str) -> Result<()> {
    db.execute(
        "update peers set lease=null where alias=? and lease=?",
        params![name, lease],
    )?;
    Ok(())
}
fn dial(db: &mut Connection, name: &str, lease: &str, r: Route) -> Result<()> {
    match r {
        Route::Ssh {
            target,
            port,
            identity,
            known,
        } => {
            ensure!(
                !target.starts_with('-')
                    && !target.is_empty()
                    && target
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"@.-_".contains(&c))
                    && Path::new(&known).is_absolute()
                    && !known.contains(['%', '\n', '"', '$'])
                    && Path::new(&identity).is_absolute()
                    && !identity.contains(['%', '$']),
                "ssh_config"
            );
            let mut child = Command::new("/usr/bin/ssh")
                .args([
                    "-F",
                    "/dev/null",
                    "-T",
                    "-a",
                    "-x",
                    "-oBatchMode=yes",
                    "-oIdentitiesOnly=yes",
                    "-oIdentityAgent=none",
                    "-oClearAllForwardings=yes",
                    "-oStrictHostKeyChecking=yes",
                    "-oGlobalKnownHostsFile=/dev/null",
                    "-oConnectTimeout=8",
                    "-oServerAliveInterval=5",
                    "-oServerAliveCountMax=2",
                    "-oUpdateHostKeys=no",
                    "-oPreferredAuthentications=publickey",
                    "-p",
                    &port.to_string(),
                    "-i",
                    &identity,
                    "-o",
                    &format!("UserKnownHostsFile=\"{known}\""),
                    "--",
                    &target,
                    "wfc peer serve --stdio",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            let stderr = child.stderr.take().unwrap();
            let log = thread::spawn(move || {
                let mut b = Vec::new();
                let _ = stderr.take(8192).read_to_end(&mut b);
                b
            });
            let mut pipe = Pipe(child.stdout.take().unwrap(), child.stdin.take().unwrap());
            let res = direct(db, name, &mut pipe, true, "ssh", Some(lease));
            drop(pipe);
            let _ = child.kill();
            child.wait()?;
            let b = log.join().unwrap_or_default();
            let msg = String::from_utf8_lossy(&b);
            if msg.contains("Host key verification failed")
                || msg.contains("HOST IDENTIFICATION HAS CHANGED")
            {
                bail!("host_key")
            }
            if msg.contains("Connection refused") || msg.contains("Connection timed out") {
                bail!("unreachable")
            }
            if msg.contains("Permission denied") {
                bail!("ssh_auth")
            }
            res
        }
        Route::Wss { tls } => direct(db, name, &mut tls.dial()?, true, "wss", Some(lease)),
        Route::Mailbox { tls } => mailbox::client(db, name, lease, &mut tls.dial()?),
        _ => bail!("route"),
    }
}
pub(super) fn run(db: &mut Connection, a: &[&str]) -> Result<()> {
    match a {
        ["doctor", name] => {
            peer(db, name)?;
            let mode = match route(name)? {
                Route::Ssh {
                    identity, known, ..
                } => {
                    fs::File::open(identity)?;
                    fs::File::open(known)?;
                    "ssh"
                }
                Route::Wss { tls } | Route::Mailbox { tls } => {
                    tls.material()?;
                    "tls"
                }
                _ => bail!("route"),
            };
            println!(
                "{}",
                json!({"mode":mode,"localOnly":true,"procChildren":Path::new("/proc/thread-self/children").exists(),"userBus":env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()})
            );
            Ok(())
        }
        ["connect", name, "--detach"] => {
            peer(db, name)?;
            route(name)?;
            let child = Command::new(env::current_exe()?)
                .args(["peer", "connect", name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()?;
            println!("{}", json!({"pid":child.id()}));
            Ok(())
        }
        ["connect", name] => {
            peer(db, name)?;
            let lease = claim(db, name)?;
            let result = (|| {
                let mut delay = 1;
                loop {
                    leased(db, name, &lease)?;
                    let r = dial(db, name, &lease, route(name)?);
                    let Err(err) = r else { return Ok(()) };
                    let stage = match err.to_string().as_str() {
                        "unreachable" => "unreachable",
                        "host_key" => "host_key",
                        "ssh_auth" => "ssh_auth",
                        _ => "session_rejected",
                    };
                    db.execute(
                        "update peers set error=? where alias=? and lease=?",
                        params![stage, name, lease],
                    )?;
                    if stage != "unreachable" {
                        bail!("{stage}")
                    }
                    thread::sleep(Duration::from_millis(
                        delay * 1000 + rand::random::<u64>() % 500,
                    ));
                    delay = (delay * 2).min(16);
                }
            })();
            release(db, name, &lease)?;
            result
        }
        ["serve", "--stdio"] => {
            ensure!(
                env::var("SSH_ORIGINAL_COMMAND").as_deref() == Ok("wfc peer serve --stdio")
                    && env::var_os("SSH_TTY").is_none(),
                "forced_command"
            );
            let name = env::var("WFC_PEER_ALIAS")?;
            direct(
                db,
                &name,
                &mut Pipe(std::io::stdin(), std::io::stdout()),
                false,
                "ssh",
                None,
            )
        }
        ["listen", name] | ["relay", name] => {
            let (tls, other) = match route(name)? {
                Route::Wss { tls } if a[0] == "listen" => {
                    peer(db, name)?;
                    (tls, None)
                }
                Route::Hub { tls, second } if a[0] == "relay" => {
                    ensure!(
                        tls.pin != second
                            && db.query_row("select count(*) from device", [], |r| r
                                .get::<_, i64>(0))?
                                == 0,
                        "dedicated_hub"
                    );
                    (tls, Some(second))
                }
                _ => bail!("route"),
            };
            tls.material()?;
            let listener = TcpListener::bind(tls.addr)?;
            let tls = Arc::new(tls);
            for incoming in listener.incoming() {
                let stream = incoming?;
                if Arc::strong_count(&tls) > 8 {
                    continue;
                }
                let tls = tls.clone();
                let name = name.to_string();
                let other = other.clone();
                thread::spawn(move || {
                    let serve = || -> Result<()> {
                        let (mut w, side) = tls.accept(stream, other.as_deref())?;
                        let mut db = open()?;
                        if other.is_some() {
                            mailbox::serve(&mut db, &mut w, side)
                        } else {
                            direct(&mut db, &name, &mut w, false, "wss", None)
                        }
                    };
                    if serve().is_err() {
                        eprintln!("peer session ended")
                    }
                });
            }
            Ok(())
        }
        _ => bail!("usage"),
    }
}
