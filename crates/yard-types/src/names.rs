//! Names, keys and other strings with rules of their own. Each type checks its rule when it's
//! made or read, so a value of one of these types is always valid.

use std::{borrow::Cow, fmt, str::FromStr};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::ValidationError;

macro_rules! string_type {
    ($(#[$meta:meta])* $name:ident, $what:literal, $check:path, $schema:expr) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            /// Checks the rule and wraps the string.
            pub fn new(s: impl Into<String>) -> Result<Self, ValidationError> {
                let s = s.into();
                $check(&s).map_err(|m| ValidationError::new($what, m))?;
                Ok(Self(s))
            }

            /// The string, as it was given.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = ValidationError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::new(s)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = ValidationError;
            fn try_from(s: &str) -> Result<Self, Self::Error> {
                Self::new(s)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl std::borrow::Borrow<str> for $name {
            fn borrow(&self) -> &str {
                &self.0
            }
        }

        impl From<$name> for String {
            fn from(n: $name) -> String {
                n.0
            }
        }

        impl PartialEq<str> for $name {
            fn eq(&self, other: &str) -> bool {
                self.0 == other
            }
        }

        impl PartialEq<&str> for $name {
            fn eq(&self, other: &&str) -> bool {
                self.0 == *other
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                Self::new(s).map_err(de::Error::custom)
            }
        }

        impl JsonSchema for $name {
            fn schema_name() -> Cow<'static, str> {
                stringify!($name).into()
            }
            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                $schema
            }
        }
    };
}

/// A DNS label as Kubernetes checks it (RFC 1123): lowercase letters, digits and `-`, starting
/// and ending with a letter or digit. With `letter_first`, it must start with a letter (RFC 1035),
/// as a Service's name must.
fn dns_label(s: &str, letter_first: bool) -> Result<(), String> {
    if s.is_empty() {
        return Err("is empty".into());
    }
    if s.len() > 63 {
        return Err(format!("is {} characters long; the most is 63", s.len()));
    }
    if !s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
        return Err("may hold only lowercase letters, digits and '-'".into());
    }
    let first = s.as_bytes()[0];
    if letter_first && !first.is_ascii_lowercase() {
        return Err("must start with a lowercase letter".into());
    }
    if first == b'-' || s.ends_with('-') {
        return Err("must start and end with a letter or digit".into());
    }
    Ok(())
}

fn sandbox_name(s: &str) -> Result<(), String> {
    dns_label(s, true)
}

fn template_name(s: &str) -> Result<(), String> {
    dns_label(s, false)
}

fn repo_name(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 64 {
        return Err("must be 1 to 64 characters long".into());
    }
    // It becomes a directory (`~/work/<name>`) and an argument to git: nothing that climbs out
    // of ~/work, and nothing git could take for an option.
    if s.starts_with('.') || s.starts_with('-') {
        return Err("must not start with '.' or '-'".into());
    }
    if s.contains("..") {
        return Err("must not hold '..'".into());
    }
    if !s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err("may hold only letters, digits, '.', '_' and '-'".into());
    }
    Ok(())
}

/// Letters, digits, `-`, `_` and `.`, starting and ending with a letter or digit: the name part
/// of a Kubernetes label key, and a label's value when it isn't empty.
fn label_word(s: &str, max: usize) -> Result<(), String> {
    if s.len() > max {
        return Err(format!("is {} characters long; the most is {max}", s.len()));
    }
    if !s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return Err("may hold only letters, digits, '-', '_' and '.'".into());
    }
    let (first, last) = (s.chars().next(), s.chars().last());
    if !first.is_some_and(|c| c.is_ascii_alphanumeric()) || !last.is_some_and(|c| c.is_ascii_alphanumeric()) {
        return Err("must start and end with a letter or digit".into());
    }
    Ok(())
}

fn dns_subdomain(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 253 {
        return Err("prefix must be 1 to 253 characters long".into());
    }
    for part in s.split('.') {
        dns_label(part, false).map_err(|m| format!("prefix part {part:?} {m}"))?;
    }
    Ok(())
}

fn qualified_name(s: &str) -> Result<(), String> {
    match s.split_once('/') {
        Some((prefix, name)) => {
            dns_subdomain(prefix)?;
            if name.is_empty() {
                return Err("has nothing after '/'".into());
            }
            label_word(name, 63)
        }
        None if s.is_empty() => Err("is empty".into()),
        None => label_word(s, 63),
    }
}

fn label_value(s: &str) -> Result<(), String> {
    if s.is_empty() { Ok(()) } else { label_word(s, 63) }
}

fn file_key(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 63 {
        return Err("must be 1 to 63 characters long".into());
    }
    if !s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')) {
        return Err("may hold only lowercase letters, digits, '-', '_' and '.'".into());
    }
    let (first, last) = (s.as_bytes()[0], s.as_bytes()[s.len() - 1]);
    if !first.is_ascii_alphanumeric() || !last.is_ascii_alphanumeric() {
        return Err("must start and end with a letter or digit".into());
    }
    Ok(())
}

fn env_name(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 128 {
        return Err("must be 1 to 128 characters long".into());
    }
    let mut chars = s.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') {
        return Err("must start with a letter or '_'".into());
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err("may hold only letters, digits and '_'".into());
    }
    Ok(())
}

fn agent_name(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 32 {
        return Err("must be 1 to 32 characters long".into());
    }
    if !s.as_bytes()[0].is_ascii_lowercase() || !s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
        return Err("must be lowercase letters, digits and '-', starting with a letter".into());
    }
    Ok(())
}

/// A branch name, from a set that can't climb out of a directory or read as an option: letters,
/// digits, `.`, `_`, `-` and `/`, in parts split by `/`, none empty, none starting with `.` or
/// `-` or ending with `.lock`, and no `..` anywhere.
fn git_ref(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 255 {
        return Err("must be 1 to 255 characters long".into());
    }
    if !s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')) {
        return Err("may hold only letters, digits, '.', '_', '-' and '/'".into());
    }
    if s.contains("..") {
        return Err("may not hold '..'".into());
    }
    if s.split('/').any(|p| p.is_empty() || p.starts_with(['.', '-']) || p.ends_with(".lock")) {
        return Err("no part may be empty, start with '.' or '-', or end with '.lock'".into());
    }
    Ok(())
}

fn opaque(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > 256 {
        return Err("must be 1 to 256 characters long".into());
    }
    if !s.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("may hold only printable ASCII".into());
    }
    Ok(())
}

string_type!(
    /// A sandbox's name, chosen by its client. A Kubernetes Service is named after it, so it's a
    /// DNS label that starts with a letter: lowercase letters, digits and `-`, at most 63.
    SandboxName,
    "sandbox name",
    sandbox_name,
    json_schema!({"type": "string", "pattern": "^[a-z]([-a-z0-9]{0,61}[a-z0-9])?$", "maxLength": 63})
);

string_type!(
    /// A task's ID, chosen by its client, with the same rules as a sandbox's name.
    TaskId,
    "task ID",
    sandbox_name,
    json_schema!({"type": "string", "pattern": "^[a-z]([-a-z0-9]{0,61}[a-z0-9])?$", "maxLength": 63})
);

string_type!(
    /// A template's name: a DNS label, at most 63 characters.
    TemplateName,
    "template name",
    template_name,
    json_schema!({"type": "string", "pattern": "^[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?$", "maxLength": 63})
);

string_type!(
    /// A repository's name inside a sandbox (`~/work/<name>`): letters, digits, `.`, `_` and `-`,
    /// not starting with `.` or `-`, without `..`, at most 64.
    RepoName,
    "repository name",
    repo_name,
    json_schema!({"type": "string", "pattern": "^(?!.*\\.\\.)[A-Za-z0-9_][A-Za-z0-9._-]{0,63}$", "maxLength": 64})
);

string_type!(
    /// A label or annotation key, as Kubernetes has them: an optional DNS-subdomain prefix and
    /// `/`, then a name of at most 63 letters, digits, `-`, `_` and `.`. Keys under `yard.dev/`
    /// (or a subdomain of it) are Yard's own, and a client can't set them.
    QualifiedName,
    "key",
    qualified_name,
    json_schema!({"type": "string", "maxLength": 317})
);

string_type!(
    /// A label's value: empty, or at most 63 letters, digits, `-`, `_` and `.`, starting and
    /// ending with a letter or digit.
    LabelValue,
    "label value",
    label_value,
    json_schema!({"type": "string", "pattern": "^(([A-Za-z0-9][-A-Za-z0-9_.]*)?[A-Za-z0-9])?$", "maxLength": 63})
);

string_type!(
    /// A file's key, one of its template's slots: lowercase letters, digits, `-`, `_` and `.`,
    /// at most 63. The file is mounted at `/run/yard/files/<key>`.
    FileKey,
    "file key",
    file_key,
    json_schema!({"type": "string", "pattern": "^[a-z0-9]([-a-z0-9_.]{0,61}[a-z0-9])?$", "maxLength": 63})
);

string_type!(
    /// An environment variable's name.
    EnvName,
    "environment variable name",
    env_name,
    json_schema!({"type": "string", "pattern": "^[A-Za-z_][A-Za-z0-9_]{0,127}$", "maxLength": 128})
);

string_type!(
    /// An agent's name, as a template's capabilities list them (`claude`).
    AgentName,
    "agent name",
    agent_name,
    json_schema!({"type": "string", "pattern": "^[a-z][-a-z0-9]{0,31}$", "maxLength": 32})
);

string_type!(
    /// A git branch name: letters, digits, `.`, `_`, `-` and `/`, in parts split by `/`, none
    /// empty, none starting with `.` or `-` or ending with `.lock`, and no `..`.
    GitRef,
    "ref",
    git_ref,
    json_schema!({"type": "string", "pattern": "^(?!.*\\.\\.)(?!.*\\.lock(/|$))[A-Za-z0-9_][A-Za-z0-9._-]*(/[A-Za-z0-9_][A-Za-z0-9._-]*)*$", "maxLength": 255})
);

string_type!(
    /// A sandbox's revision. Opaque: compare it for equality, and give it back in `If-Match`.
    Revision,
    "revision",
    opaque,
    json_schema!({"type": "string", "maxLength": 256})
);

string_type!(
    /// Where an event stream stands. Opaque: give it back as `cursor` to read what came after.
    Cursor,
    "cursor",
    opaque,
    json_schema!({"type": "string", "maxLength": 256})
);

impl QualifiedName {
    /// Whether the key is Yard's own: under `yard.dev/`, or a subdomain of `yard.dev`.
    pub fn is_reserved(&self) -> bool {
        match self.0.split_once('/') {
            Some((prefix, _)) => prefix == "yard.dev" || prefix.ends_with(".yard.dev"),
            None => false,
        }
    }
}

/// A label key.
pub type LabelKey = QualifiedName;
/// An annotation key.
pub type AnnotationKey = QualifiedName;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_names() {
        for ok in ["a", "sb1", "wh-0123456789abcdef", &"a".repeat(63)] {
            assert!(SandboxName::new(ok).is_ok(), "{ok}");
        }
        for bad in ["", "1abc", "-a", "a-", "A", "a_b", "a.b", &"a".repeat(64)] {
            assert!(SandboxName::new(bad).is_err(), "{bad}");
        }
        assert!(TemplateName::new("1abc").is_ok());
    }

    #[test]
    fn keys_and_values() {
        for ok in ["a", "app", "example.com/role", "a.b-c_d", "x.y/z9"] {
            assert!(QualifiedName::new(ok).is_ok(), "{ok}");
        }
        for bad in ["", "/a", "a/", "-a", "Ex ample/a", "a/b/c", &"a".repeat(64)] {
            assert!(QualifiedName::new(bad).is_err(), "{bad}");
        }
        assert!(QualifiedName::new("yard.dev/x").unwrap().is_reserved());
        assert!(QualifiedName::new("sub.yard.dev/x").unwrap().is_reserved());
        assert!(!QualifiedName::new("notyard.dev/x").unwrap().is_reserved());
        assert!(!QualifiedName::new("yard.dev").unwrap().is_reserved());
        assert!(LabelValue::new("").is_ok());
        assert!(LabelValue::new("a1b2c3d4e5f60718").is_ok());
        assert!(LabelValue::new("a".repeat(64)).is_err());
    }

    #[test]
    fn others() {
        assert!(RepoName::new("rex-rs").is_ok());
        assert!(RepoName::new("yard_2.0").is_ok());
        assert!(RepoName::new(".git").is_err());
        for bad in ["a/b", "-x", "--upload-pack=x", "a..b", "..", "", "a b", "a\\b"] {
            assert!(RepoName::new(bad).is_err(), "{bad}");
        }
        assert!(GitRef::new("main").is_ok());
        assert!(GitRef::new("feat/x-1").is_ok());
        assert!(GitRef::new("release/1.2_x").is_ok());
        for bad in ["", "a..b", "a b", "/a", "a/", "a.lock", "a.lock/b", "-a", "a/-b", "a:b", "a//b", ".a", "a/.b", "@{u}", "a~1", "--orphan", "a\\b", "ü"] {
            assert!(GitRef::new(bad).is_err(), "{bad}");
        }
        assert!(EnvName::new("HOME_DIR").is_ok());
        assert!(EnvName::new("9A").is_err());
        assert!(FileKey::new("receipt-seed").is_ok());
        assert!(FileKey::new("Receipt").is_err());
        assert!(AgentName::new("claude").is_ok());
        assert!(serde_json::from_str::<SandboxName>("\"Bad\"").is_err());
    }
}
