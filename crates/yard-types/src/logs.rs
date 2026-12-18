//! A sandbox's container logs and its egress decisions: `GET /v1/sandboxes/{name}/logs` and
//! `/egress`, for the `yard` CLI. They're outside the conformance suite.

use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{SandboxName, Time, ValidationError};

/// How many lines or decisions one call answers when `tail` isn't given.
pub const DEFAULT_TAIL: u32 = 200;
/// The most one call answers: a larger `tail` is taken as this.
pub const MAX_TAIL: u32 = 5000;
/// The most bytes of log one call answers, whatever `tail` says.
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// `tail=`: a count, at most [`MAX_TAIL`] (more is taken as that).
pub fn parse_tail(s: &str) -> Result<u32, ValidationError> {
    let n: u32 = s.parse().map_err(|_| ValidationError::new("tail", "must be a whole number"))?;
    Ok(n.min(MAX_TAIL))
}

/// Which of a sandbox's containers to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LogContainer {
    /// The Rex server.
    Rex,
    /// The supervisor beside it.
    Deckhand,
}

impl LogContainer {
    /// Its name in `?container=`: `rex` or `deckhand`.
    pub fn as_str(self) -> &'static str {
        match self {
            LogContainer::Rex => "rex",
            LogContainer::Deckhand => "deckhand",
        }
    }
}

impl FromStr for LogContainer {
    type Err = ValidationError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "rex" => Ok(LogContainer::Rex),
            "deckhand" => Ok(LogContainer::Deckhand),
            _ => Err(ValidationError::new("container", "must be rex or deckhand")),
        }
    }
}

/// `GET /v1/sandboxes/{name}/logs`: the last lines of one container in its pod, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LogLines {
    /// The sandbox whose pod they're from.
    pub sandbox: SandboxName,
    /// The container they're from.
    pub container: LogContainer,
    /// The pod's generation: the lines are from this start of it.
    pub generation: u64,
    /// The lines, oldest first: at most `tail` of them, and 1 MiB in all.
    pub lines: Vec<String>,
}

/// What yard-egress did with one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EgressVerdict {
    /// Let through: one of its template's hosts. `bytes_up` and `bytes_down` say how much went.
    Allowed,
    /// Refused: `reason` says why.
    Denied,
    /// Allowed, but the host couldn't be reached.
    Failed,
}

/// One connection out of a sandbox, as yard-egress decided it. Only the host and port are kept:
/// never a path or a query, which could carry a secret.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EgressDecision {
    /// When yard-egress logged it.
    pub at: Time,
    /// What it did.
    pub verdict: EgressVerdict,
    /// The host asked for, as the sandbox named it.
    pub host: String,
    /// The port asked for, when the request named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// For `denied` and `failed`: why, in yard-egress's words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// For `allowed`: bytes from the sandbox to the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_up: Option<u64>,
    /// For `allowed`: bytes from the host to the sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_down: Option<u64>,
    /// How long the connection was open, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secs: Option<f64>,
}

/// `GET /v1/sandboxes/{name}/egress`: its last decisions, oldest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EgressList {
    /// The sandbox they're about.
    pub sandbox: SandboxName,
    /// Its decisions, oldest first: at most `tail`, and only as far back as yard-egress's log
    /// still holds.
    pub decisions: Vec<EgressDecision>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_is_capped_and_containers_are_named() {
        assert_eq!(parse_tail("10").unwrap(), 10);
        assert_eq!(parse_tail("999999").unwrap(), MAX_TAIL);
        assert!(parse_tail("-1").is_err());
        assert_eq!("deckhand".parse::<LogContainer>().unwrap(), LogContainer::Deckhand);
        assert!("egress".parse::<LogContainer>().is_err());
        assert_eq!(serde_json::to_value(LogContainer::Rex).unwrap(), "rex");
    }
}
