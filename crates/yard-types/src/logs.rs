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
    pub sandbox: SandboxName,
    pub container: LogContainer,
    /// The pod's generation: the lines are from this start of it.
    pub generation: u64,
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
    pub at: Time,
    pub verdict: EgressVerdict,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_up: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_down: Option<u64>,
    /// How long the connection was open, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secs: Option<f64>,
}

/// `GET /v1/sandboxes/{name}/egress`: its last decisions, oldest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EgressList {
    pub sandbox: SandboxName,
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
