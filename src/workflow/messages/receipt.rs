//! Receipt transitions and operator evidence. The caller holds the inbox lock
//! from lookup until the updated receipt and its evidence are published.
use super::{options, Inbox, Message};
use crate::workflow::{controller, writable_state_dir};
use anyhow::{bail, ensure, Context, Result};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{ffi::OsString, path::PathBuf};

pub const ACK_USAGE: &str = "wfc ack MESSAGE [--body BODY] [--owner-token TOKEN]";
pub const RESOLVE_USAGE: &str =
    "wfc resolve MESSAGE --actor ACTOR [--source SOURCE] --reason REASON --evidence EVIDENCE --body-hash SHA256 [--outcome received | --outcome unsent --claim-version VERSION] [--owner-token TOKEN]";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum State {
    Unsent,
    Unknown,
    Received,
    Processed,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum RelayMode {
    Direct,
    Queue,
    OpenCode,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RelayDestination {
    pub mode: RelayMode,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_home: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    // Older claims use the non-elevated peer policy when this choice was absent.
    #[cfg(windows)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub socket_explicit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode_url: Option<String>,
}

impl RelayDestination {
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.target.is_empty(), "missing relay target");
        #[cfg(windows)]
        ensure!(
            !self.socket_explicit || self.mode == RelayMode::Direct,
            "explicit Codex socket requires a direct relay destination"
        );
        match self.mode {
            RelayMode::Direct | RelayMode::Queue => {
                ensure!(
                    self.codex_home
                        .as_ref()
                        .is_some_and(|path| path.is_absolute())
                        && self.rollout.as_ref().is_some_and(|path| path.is_absolute())
                        && self.socket.as_ref().is_some_and(|path| path.is_absolute())
                        && self.opencode_url.is_none(),
                    "incomplete or inconsistent Codex relay destination"
                );
            }
            RelayMode::OpenCode => {
                ensure!(
                    self.opencode_url
                        .as_ref()
                        .is_some_and(|url| !url.is_empty())
                        && self.codex_home.is_none()
                        && self.rollout.is_none()
                        && self.socket.is_none(),
                    "incomplete or inconsistent OpenCode relay destination"
                );
            }
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RelayClaim {
    pub destination: RelayDestination,
    pub scope: String,
    pub client_id: String,
    pub payload_hash: String,
    pub version: u64,
    // Queue capacity refusals keep their preexisting manual disposition.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refused: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(try_from = "StoredDelivery", rename_all = "camelCase")]
pub(super) struct Delivery {
    pub state: State,
    pub status_version: u64,
    // Only the boolean-only publisher predates both status versions and Git
    // snapshots. Versioned rows may also lack a hash after an inbox rewrite.
    #[serde(skip)]
    pub legacy_unclaimed: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredDelivery {
    state: Option<State>,
    status_version: Option<u64>,
    received: Option<bool>,
}

impl TryFrom<StoredDelivery> for Delivery {
    type Error = &'static str;

    fn try_from(stored: StoredDelivery) -> Result<Self, Self::Error> {
        let (state, version) = match (stored.state, stored.status_version, stored.received) {
            (Some(state), Some(version @ 1..), _) => (state, version),
            (None, None, Some(true)) => (State::Received, 2),
            (None, None, Some(false)) => (State::Unsent, 1),
            _ => return Err("invalid receipt state/version"),
        };
        Ok(Self {
            state,
            status_version: version,
            legacy_unclaimed: stored.state.is_none() && stored.received == Some(false),
        })
    }
}

impl Delivery {
    pub fn unsent() -> Self {
        Self {
            state: State::Unsent,
            status_version: 1,
            legacy_unclaimed: false,
        }
    }

    pub fn next_version(&self) -> Result<u64> {
        self.status_version
            .checked_add(1)
            .context("receipt version exhausted")
    }

    pub fn advance(&mut self, state: State) -> Result<()> {
        self.status_version = self.next_version()?;
        self.state = state;
        Ok(())
    }

    pub fn delivered(&self) -> bool {
        matches!(self.state, State::Received | State::Processed)
    }
}

pub(super) fn timestamp() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct Claim {
    actor: String,
    source: String,
    reason: String,
    evidence: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Resolution {
    #[serde(flatten)]
    claim: Claim,
    at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outcome: Option<State>,
    #[serde(
        rename = "claimVersion",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    claim_version: Option<u64>,
}

enum Confirmation<'a> {
    Ack {
        body: Option<&'a str>,
    },
    Resolve {
        claim: Claim,
        body_hash: &'a str,
        outcome: State,
        claim_version: Option<u64>,
    },
}

pub struct Confirm<'a> {
    id: &'a str,
    action: Confirmation<'a>,
    owner_token: Option<&'a str>,
}

impl<'a> Confirm<'a> {
    pub fn parse(command: &str, args: &'a [OsString]) -> Result<Self> {
        let mut id = None;
        let (action, owner_token) = if command == "ack" {
            let [body, owner_token] = options(
                args,
                ["--body", "--owner-token"],
                Some((&mut id, "message id")),
            )?;
            (Confirmation::Ack { body }, owner_token)
        } else {
            let [actor, source, reason, evidence, hash, outcome, claim_version, owner_token] =
                options(
                    args,
                    [
                        "--actor",
                        "--source",
                        "--reason",
                        "--evidence",
                        "--body-hash",
                        "--outcome",
                        "--claim-version",
                        "--owner-token",
                    ],
                    Some((&mut id, "message id")),
                )?;
            let required = |value: Option<&'a str>, name| -> Result<String> {
                Ok(value
                    .filter(|v| !v.trim().is_empty())
                    .context(name)?
                    .to_owned())
            };
            let (outcome, claim_version) = match (outcome.unwrap_or("received"), claim_version) {
                ("received", None) => (State::Received, None),
                ("received", Some(_)) => bail!("--claim-version requires --outcome unsent"),
                ("unsent", Some(version)) => {
                    let version = version.parse::<u64>().context("invalid --claim-version")?;
                    ensure!(version > 0, "--claim-version must be positive");
                    (State::Unsent, Some(version))
                }
                ("unsent", None) => bail!("--outcome unsent requires --claim-version"),
                _ => bail!("resolve outcome must be received or unsent"),
            };
            (
                Confirmation::Resolve {
                    claim: Claim {
                        actor: required(actor, "missing actor")?,
                        source: required(Some(source.unwrap_or("operator")), "missing source")?,
                        reason: required(reason, "missing reason")?,
                        evidence: required(evidence, "missing evidence")?,
                    },
                    body_hash: hash.context("missing --body-hash")?,
                    outcome,
                    claim_version,
                },
                owner_token,
            )
        };
        Ok(Self {
            id: id.context("missing message id")?,
            action,
            owner_token,
        })
    }

    pub fn run(self) -> Result<Value> {
        let state = writable_state_dir()?;
        let numeric = self.id.parse::<u64>().ok();
        let matches = |m: &Message| {
            m.is_controller_message() && (Some(m.id) == numeric || m.message_id == self.id)
        };
        let release = matches!(
            &self.action,
            Confirmation::Resolve {
                outcome: State::Unsent,
                ..
            }
        );
        #[cfg(any(target_os = "linux", windows))]
        let mut transport = None;
        if let Some(message) = Inbox::snapshot(&state)?.into_iter().find(&matches) {
            message.worker.require_message_access(&state)?;
            if release {
                #[cfg(any(target_os = "linux", windows))]
                {
                    transport = Some(super::relay::transport_lock(&state, Some(message.worker.scope()))?
                        .context("relay is active for this scope; retry the unsent resolution after it stops")?);
                }
            }
        }
        let mut inbox = Inbox::open(&state)?;
        let index = inbox
            .messages
            .iter()
            .position(matches)
            .with_context(|| format!("no controller message with id {}", self.id))?;
        let (earlier, tail) = inbox.messages.split_at_mut(index);
        let message = &mut tail[0];
        message.worker.require_message_access(&state)?;
        let operation = match &self.action {
            Confirmation::Ack { .. } => "ack",
            Confirmation::Resolve { .. } => "resolve",
        };
        let token = controller::token(self.owner_token);
        controller::Owners::read(&state)?.require(
            message.worker.scope(),
            token.as_deref(),
            operation,
        )?;
        if release {
            #[cfg(any(target_os = "linux", windows))]
            ensure!(
                transport.is_some(),
                "retry unsent resolution after acquiring the relay lock"
            );
            #[cfg(not(any(target_os = "linux", windows)))]
            bail!("unsent resolution requires a supported relay platform");
        }
        let duplicate = self.action.apply(message, earlier)?;
        let receipt = message.receipt(duplicate);
        if duplicate {
            // The previous rename can be visible even if syncing its directory
            // failed. Complete that durability step before acknowledging a retry.
            inbox
                .sync_directory()
                .context("sync controller confirmation")?;
        } else {
            inbox.save().context("save controller confirmation")?;
        }
        Ok(receipt)
    }
}

impl Confirmation<'_> {
    fn apply(self, message: &mut Message, earlier: &[Message]) -> Result<bool> {
        match self {
            Self::Ack { body } => {
                ensure!(
                    message.delivery.state != State::Unknown,
                    "ACK requires received; retry after relay readback or resolve with evidence"
                );
                ensure!(message.delivery.delivered(), "ACK requires received");
                if let Some(body) = body {
                    ensure!(
                        message.matches_ack_body(body, earlier),
                        "ACK conflicts with its body"
                    );
                }
                if message.delivery.state == State::Processed {
                    return Ok(true);
                }
                message.advance_delivery(State::Processed)?;
            }
            Self::Resolve {
                claim,
                body_hash,
                outcome,
                claim_version,
            } => {
                let matches_body = message.matches_hash(body_hash);
                let outcome_field = (outcome == State::Unsent).then_some(outcome);
                if matches_body
                    && (message.delivery.state == outcome
                        || outcome == State::Received && message.delivery.state == State::Processed)
                    && claim_version.is_none_or(|version| {
                        version.checked_add(1) == Some(message.delivery.status_version)
                    })
                    && message.resolution.as_ref().is_some_and(|r| {
                        r.claim == claim
                            && r.outcome == outcome_field
                            && r.claim_version == claim_version
                    })
                {
                    return Ok(true);
                }
                if message.delivery.delivered() {
                    bail!("message conflicts with its existing resolution");
                }
                ensure!(
                    message.delivery.state == State::Unknown,
                    "resolve requires unknown"
                );
                ensure!(matches_body, "body hash does not match the stored receipt");
                ensure!(
                    claim_version.is_none_or(|version| version == message.delivery.status_version),
                    "claim version changed; verify the current attempt before resolving"
                );
                message.advance_delivery(outcome)?;
                message.body_hash = Some(body_hash.to_owned());
                message.resolution = Some(Resolution {
                    claim,
                    at: timestamp(),
                    outcome: outcome_field,
                    claim_version,
                });
            }
        }
        Ok(false)
    }
}
