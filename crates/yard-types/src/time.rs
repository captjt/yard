//! Durations (`90s`, `15m`, `2h`, `7d`) and times (RFC 3339, UTC).

use std::{borrow::Cow, fmt, str::FromStr};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::ValidationError;

/// The longest duration the API takes: a year.
pub const MAX_DURATION_SECS: u64 = 365 * 86_400;

/// A length of time, written as a whole number and one unit: `90s`, `15m`, `2h`, `7d`. At least
/// a second, at most a year. It's written back in the largest unit that divides it exactly, so
/// `120s` reads back as `2m`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Duration {
    secs: u64,
}

impl Duration {
    /// This many seconds; refused outside 1s to 365d.
    pub fn from_secs(secs: u64) -> Result<Self, ValidationError> {
        if secs == 0 || secs > MAX_DURATION_SECS {
            return Err(ValidationError::new("duration", "must be at least 1s and at most 365d"));
        }
        Ok(Self { secs })
    }

    /// For constants: `None` outside 1s to 365d.
    pub const fn from_secs_const(secs: u64) -> Option<Duration> {
        if secs == 0 || secs > MAX_DURATION_SECS { None } else { Some(Duration { secs }) }
    }

    /// Its length in seconds.
    pub const fn secs(self) -> u64 {
        self.secs
    }

    /// The same length, as the standard library's duration.
    pub fn std(self) -> std::time::Duration {
        std::time::Duration::from_secs(self.secs)
    }
}

impl FromStr for Duration {
    type Err = ValidationError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || ValidationError::new("duration", format!("{s:?} isn't a whole number and one of s, m, h, d (as in 90s, 15m, 2h, 7d)"));
        let unit = s.chars().last().ok_or_else(bad)?;
        let digits = &s[..s.len() - unit.len_utf8()];
        if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        let n: u64 = digits.parse().map_err(|_| bad())?;
        let per = match unit {
            's' => 1,
            'm' => 60,
            'h' => 3_600,
            'd' => 86_400,
            _ => return Err(bad()),
        };
        Self::from_secs(n * per)
    }
}

impl fmt::Display for Duration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.secs;
        if s.is_multiple_of(86_400) {
            write!(f, "{}d", s / 86_400)
        } else if s.is_multiple_of(3_600) {
            write!(f, "{}h", s / 3_600)
        } else if s.is_multiple_of(60) {
            write!(f, "{}m", s / 60)
        } else {
            write!(f, "{s}s")
        }
    }
}

impl Serialize for Duration {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Duration {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(de::Error::custom)
    }
}

impl JsonSchema for Duration {
    fn schema_name() -> Cow<'static, str> {
        "Duration".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[0-9]{1,9}[smhd]$",
            "description": "A whole number and one unit: 90s, 15m, 2h, 7d. At least 1s, at most 365d.",
        })
    }
}

/// A duration, or `never`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Limit {
    /// After this long.
    After(Duration),
    /// Never: the rule doesn't apply.
    Never,
}

impl Limit {
    /// The duration, or `None` for `never`.
    pub fn duration(self) -> Option<Duration> {
        match self {
            Limit::After(d) => Some(d),
            Limit::Never => None,
        }
    }
}

impl From<Duration> for Limit {
    fn from(d: Duration) -> Self {
        Limit::After(d)
    }
}

impl FromStr for Limit {
    type Err = ValidationError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s == "never" { Ok(Limit::Never) } else { s.parse().map(Limit::After) }
    }
}

impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Limit::After(d) => d.fmt(f),
            Limit::Never => f.write_str("never"),
        }
    }
}

impl Serialize for Limit {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Limit {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(de::Error::custom)
    }
}

impl JsonSchema for Limit {
    fn schema_name() -> Cow<'static, str> {
        "Limit".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^([0-9]{1,9}[smhd]|never)$",
            "description": "A duration (90s, 15m, 2h, 7d), or never.",
        })
    }
}

/// A moment, written as RFC 3339 in UTC (`2026-12-17T16:31:52Z`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Time(pub jiff::Timestamp);

impl Time {
    /// This moment, `d` later.
    pub fn plus(self, d: Duration) -> Time {
        Time(self.0 + jiff::SignedDuration::from_secs(d.secs() as i64))
    }

    /// Seconds from `self` to `later`, 0 if `later` isn't later.
    pub fn secs_until(self, later: Time) -> u64 {
        let d = later.0.duration_since(self.0);
        if d.is_negative() { 0 } else { d.as_secs() as u64 }
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for Time {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Time {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map(Time).map_err(de::Error::custom)
    }
}

impl JsonSchema for Time {
    fn schema_name() -> Cow<'static, str> {
        "Time".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "string", "format": "date-time"})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!("90s".parse::<Duration>().unwrap().secs(), 90);
        assert_eq!("15m".parse::<Duration>().unwrap().secs(), 900);
        assert_eq!("2h".parse::<Duration>().unwrap().secs(), 7_200);
        assert_eq!("7d".parse::<Duration>().unwrap().secs(), 604_800);
        assert_eq!("120s".parse::<Duration>().unwrap().to_string(), "2m");
        assert_eq!("90s".parse::<Duration>().unwrap().to_string(), "90s");
        assert_eq!("48h".parse::<Duration>().unwrap().to_string(), "2d");
        for bad in ["", "s", "0s", "1", "1w", "1h30m", "-1s", " 1s", "1.5h", "366d", "1S"] {
            assert!(bad.parse::<Duration>().is_err(), "{bad}");
        }
        assert_eq!("never".parse::<Limit>().unwrap(), Limit::Never);
        assert_eq!(serde_json::to_string(&Limit::After("24h".parse().unwrap())).unwrap(), "\"1d\"");
        assert!(serde_json::from_str::<Limit>("\"nope\"").is_err());
    }

    #[test]
    fn times() {
        let t: Time = serde_json::from_str("\"2026-12-17T16:31:52Z\"").unwrap();
        assert_eq!(serde_json::to_string(&t).unwrap(), "\"2026-12-17T16:31:52Z\"");
        let later = t.plus("1m".parse().unwrap());
        assert_eq!(t.secs_until(later), 60);
        assert_eq!(later.secs_until(t), 0);
    }
}
