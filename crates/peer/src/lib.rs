//! Transport-independent WFC peer protocol. All inputs must round-trip byte for byte.
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use crypto_box::SecretKey;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand::{rngs::OsRng, RngCore};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    time::{SystemTime, UNIX_EPOCH},
};
pub const MAX: usize = 512 * 1024;
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_secs() as i64
}
fn id() -> String {
    let mut b = [0; 16];
    OsRng.fill_bytes(&mut b);
    B64.encode(b)
}
fn hash(data: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(data))
}
fn encode(t: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(t)?)
}
fn decode<T: DeserializeOwned + Serialize>(b: &[u8]) -> Result<T> {
    ensure!(b.len() <= MAX, "oversize");
    let t: T = serde_json::from_slice(b).map_err(|_| anyhow::anyhow!("schema"))?;
    ensure!(encode(&t)?.as_bytes() == b, "noncanonical");
    Ok(t)
}
pub fn read_frame(mut r: impl Read) -> Result<Vec<u8>> {
    let mut n = [0; 4];
    r.read_exact(&mut n)?;
    let n = u32::from_be_bytes(n) as usize;
    ensure!((1..=MAX).contains(&n), "length");
    let mut b = vec![0; n];
    r.read_exact(&mut b)?;
    Ok(b)
}
pub fn write_frame(mut w: impl Write, b: &[u8]) -> Result<()> {
    ensure!((1..=MAX).contains(&b.len()), "length");
    w.write_all(&(b.len() as u32).to_be_bytes())?;
    w.write_all(b)?;
    w.flush()?;
    Ok(())
}
fn key(s: &str) -> Result<[u8; 32]> {
    B64.decode(s)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid_key"))
}
const HEADER: &[u8] = br#"{"alg":"EdDSA","typ":"wfc-v1+jws"}"#;
fn sign(k: &SigningKey, t: &impl Serialize) -> Result<String> {
    let input = format!("{}.{}", B64.encode(HEADER), B64.encode(encode(t)?));
    Ok(format!(
        "{input}.{}",
        B64.encode(k.sign(input.as_bytes()).to_bytes())
    ))
}
fn verify<T: DeserializeOwned + Serialize>(p: &Card, s: &str) -> Result<T> {
    ensure!(s.len() <= MAX, "oversize");
    let (input, sig) = s.rsplit_once('.').context("signature")?;
    let (h, b) = input.split_once('.').context("header")?;
    ensure!(h == B64.encode(HEADER), "version");
    VerifyingKey::from_bytes(&key(&p.sign)?)?
        .verify_strict(input.as_bytes(), &Signature::from_slice(&B64.decode(sig)?)?)?;
    decode(&B64.decode(b)?)
}
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
struct Card {
    node: String,
    epoch: u32,
    sign: String,
    seal: String,
}
#[derive(Serialize, Deserialize)]
struct Device {
    card: Card,
    secret: String,
    private: String,
}
impl Device {
    fn new(node: String, epoch: u32) -> Self {
        let k = SigningKey::generate(&mut OsRng);
        let sk = SecretKey::generate(&mut OsRng);
        Self {
            card: Card {
                node,
                epoch,
                sign: B64.encode(k.verifying_key()),
                seal: B64.encode(sk.public_key().as_bytes()),
            },
            secret: B64.encode(k.to_bytes()),
            private: B64.encode(sk.to_bytes()),
        }
    }
    fn signer(&self) -> Result<SigningKey> {
        Ok(SigningKey::from_bytes(&key(&self.secret)?))
    }
}
#[derive(Serialize, Deserialize, PartialEq, Clone)]
#[serde(untagged)]
enum MessageId {
    Number(u64),
    Text(String),
}
#[derive(Serialize, Deserialize, PartialEq, Clone)]
struct Scope {
    project: String,
    scope: String,
    seat: String,
    role: String,
    generation: u32,
}
#[derive(Serialize, Deserialize, PartialEq, Clone)]
struct Job {
    dispatch: String,
    round: u32,
    attempt: String,
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
enum Action {
    Dispatch {
        task: String,
        digest: String,
    },
    Accepted,
    Started,
    Status,
    State {
        exit: Option<i32>,
        signal: Option<i32>,
    },
    Ask {
        message: MessageId,
        question: String,
    },
    Reply {
        message: MessageId,
        answer: String,
    },
    Done {
        message: MessageId,
        report: String,
        digest: String,
        size: u32,
        exit: Option<i32>,
        signal: Option<i32>,
    },
    Fault {
        message: MessageId,
        exit: Option<i32>,
        signal: Option<i32>,
        code: String,
    },
    Ack {
        message: MessageId,
    },
    Processed {
        message: MessageId,
    },
    Close,
    Closed,
    Reconcile,
    Probe,
}
#[derive(Serialize, Deserialize, Clone)]
struct Event {
    version: u8,
    from: String,
    to: String,
    sender: u32,
    recipient: u32,
    event: String,
    request: String,
    binding: String,
    scope: Scope,
    job: Option<Job>,
    seq: u64,
    issued: i64,
    expires: i64,
    action: Action,
    extensions: std::collections::BTreeMap<String, String>,
}
fn label(s: &str) -> bool {
    (1..=96).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
impl Event {
    fn check(&self, p: &Card, me: &Card, t: i64) -> Result<()> {
        ensure!(
            self.version == 1
                && self.from == p.node
                && self.to == me.node
                && self.sender == p.epoch
                && self.recipient == me.epoch,
            "identity"
        );
        ensure!(
            self.issued <= t + 60
                && self.expires > t
                && self.expires > self.issued
                && self.issued >= t - 86400
                && self.expires - self.issued <= 86400,
            "expired"
        );
        let s = &self.scope;
        ensure!(
            self.seq > 0
                && s.generation > 0
                && [
                    &self.event,
                    &self.request,
                    &self.binding,
                    &s.project,
                    &s.scope,
                    &s.seat,
                    &s.role
                ]
                .into_iter()
                .all(|v| label(v)),
            "identifier"
        );
        if let Some(j) = &self.job {
            ensure!(
                label(&j.dispatch) && j.round > 0 && label(&j.attempt),
                "job"
            )
        }
        use Action::*;
        match &self.action {
            Dispatch { task, digest } => ensure!(
                self.job.is_none()
                    && !task.is_empty()
                    && task.len() <= 32768
                    && hash(task) == *digest,
                "task"
            ),
            Probe => ensure!(self.job.is_none(), "probe"),
            Fault {
                code, exit, signal, ..
            } => ensure!(
                self.job.is_some() && label(code) && (exit.is_none() || signal.is_none()),
                "fault"
            ),
            _ => ensure!(self.job.is_some(), "missing_job"),
        }
        match &self.action {
            Done {
                report,
                size,
                digest,
                exit,
                signal,
                ..
            } => ensure!(
                report.len() <= 32768
                    && report.len() == *size as usize
                    && hash(report) == *digest
                    && (exit.is_none() || signal.is_none()),
                "report"
            ),
            State { exit, signal } => ensure!(exit.is_none() || signal.is_none(), "ambiguous_exit"),
            Ask { question, .. } => ensure!(question.len() <= 4096, "question"),
            Reply { answer, .. } => ensure!(answer.len() <= 4096, "answer"),
            _ => (),
        }
        match &self.action {
            Done { message, .. }
            | Fault { message, .. }
            | Ask { message, .. }
            | Reply { message, .. }
            | Ack { message }
            | Processed { message } => ensure!(
                match message {
                    MessageId::Number(n) => *n > 0 && *n <= 9007199254740991,
                    MessageId::Text(s) => label(s),
                },
                "message"
            ),
            _ => (),
        }
        Ok(())
    }
}
mod ledger;
use ledger::*;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::run;
#[cfg(test)]
mod tests;
#[cfg(target_os = "linux")]
pub use linux::chat::bound_controller;
#[cfg(target_os = "linux")]
pub use linux::chat::watch;
#[cfg(target_os = "linux")]
pub use linux::chat::Chat;
