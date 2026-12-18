//! Labels, annotations, environment and files: the collections a sandbox carries, their limits,
//! and the checks a client and a server both make on them.

use std::{borrow::Cow, collections::BTreeMap, fmt, str::FromStr};

use base64::Engine as _;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::{AnnotationKey, EnvName, FileKey, LabelKey, LabelValue, ValidationError};

/// The most labels a sandbox or task carries.
pub const MAX_LABELS: usize = 64;
/// The most bytes in one annotation's value.
pub const MAX_ANNOTATION_BYTES: usize = 4 * 1024;
/// The most bytes in all of a sandbox's annotations, keys and values together.
pub const MAX_ANNOTATIONS_TOTAL_BYTES: usize = 64 * 1024;
/// The most environment variables a sandbox's spec sets.
pub const MAX_ENV: usize = 64;
/// The most bytes in one environment variable's value.
pub const MAX_ENV_VALUE_BYTES: usize = 4 * 1024;
/// The most bytes in all of a sandbox's environment, names and values together.
pub const MAX_ENV_TOTAL_BYTES: usize = 32 * 1024;
/// The most bytes in all of a sandbox's files together (they share one Secret).
pub const MAX_FILES_TOTAL_BYTES: usize = 512 * 1024;
/// The most bytes in a task's prompt.
pub const MAX_PROMPT_BYTES: usize = 64 * 1024;

/// Labels: for finding things. Set when a sandbox or task is made, and fixed after.
pub type Labels = BTreeMap<LabelKey, LabelValue>;
/// Annotations: what a client needs to remember about a sandbox. Yard never reads them.
pub type Annotations = BTreeMap<AnnotationKey, String>;
/// Environment variables for the sandbox's containers. Not for secrets: those are files.
pub type Env = BTreeMap<EnvName, String>;
/// A sandbox's files, by the template's slot each fills.
pub type Files = BTreeMap<FileKey, FileContent>;

/// A file's contents, written as standard base64 in JSON.
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub struct FileContent(pub Vec<u8>);

impl fmt::Debug for FileContent {
    // A file is usually a secret: its contents never go in a log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FileContent({} bytes)", self.0.len())
    }
}

impl Serialize for FileContent {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for FileContent {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD.decode(s.as_bytes()).map(FileContent).map_err(|_| de::Error::custom("a file's contents must be standard base64"))
    }
}

impl JsonSchema for FileContent {
    fn schema_name() -> Cow<'static, str> {
        "FileContent".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "string", "contentEncoding": "base64", "description": "The file's bytes, as standard base64."})
    }
}

/// One `label=k=v` filter: the label `k` must be there with the value `v`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelSelector {
    /// The label's key.
    pub key: LabelKey,
    /// The value it must have.
    pub value: LabelValue,
}

impl LabelSelector {
    /// Whether `labels` has this label with this value.
    pub fn matches(&self, labels: &Labels) -> bool {
        labels.get(&self.key) == Some(&self.value)
    }

    /// Whether every one of `selectors` matches.
    pub fn all_match(selectors: &[LabelSelector], labels: &Labels) -> bool {
        selectors.iter().all(|s| s.matches(labels))
    }
}

impl FromStr for LabelSelector {
    type Err = ValidationError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (k, v) = s.split_once('=').ok_or_else(|| ValidationError::new("label", format!("{s:?} isn't key=value")))?;
        Ok(LabelSelector { key: k.parse()?, value: v.parse()? })
    }
}

impl fmt::Display for LabelSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}", self.key, self.value)
    }
}

impl Serialize for LabelSelector {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for LabelSelector {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(de::Error::custom)
    }
}

impl JsonSchema for LabelSelector {
    fn schema_name() -> Cow<'static, str> {
        "LabelSelector".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "string", "description": "`key=value`: the label `key` must be there with the value `value`."})
    }
}

/// Labels a client sets: at most [`MAX_LABELS`], and none of Yard's own keys.
pub fn validate_labels(labels: &Labels) -> Result<(), ValidationError> {
    if labels.len() > MAX_LABELS {
        return Err(ValidationError::new("labels", format!("{} labels; the most is {MAX_LABELS}", labels.len())));
    }
    if let Some(k) = labels.keys().find(|k| k.is_reserved()) {
        return Err(ValidationError::new("labels", format!("{k} is under yard.dev/, which is Yard's own")));
    }
    Ok(())
}

/// Annotations a client sets: each value at most 4 KiB, all of them at most 64 KiB (413 past
/// either), and none of Yard's own keys.
pub fn validate_annotations(annotations: &Annotations) -> Result<(), ValidationError> {
    let mut total = 0;
    for (k, v) in annotations {
        if k.is_reserved() {
            return Err(ValidationError::new("annotations", format!("{k} is under yard.dev/, which is Yard's own")));
        }
        if v.len() > MAX_ANNOTATION_BYTES {
            return Err(ValidationError::too_large("annotations", format!("{k} is {} bytes; the most is {MAX_ANNOTATION_BYTES}", v.len())));
        }
        total += k.as_str().len() + v.len();
    }
    if total > MAX_ANNOTATIONS_TOTAL_BYTES {
        return Err(ValidationError::too_large("annotations", format!("{total} bytes in all; the most is {MAX_ANNOTATIONS_TOTAL_BYTES}")));
    }
    Ok(())
}

/// Whether an environment variable is out of a client's reach: `YARD_*` and the proxy settings
/// that keep a sandbox's traffic going through its egress proxy (Yard's), and `REX_*`, which say
/// how Rex runs in the sandbox (its session limit, its config and resume trust rules, its
/// listener): the operator's, through the template.
pub fn is_reserved_env(name: &EnvName) -> bool {
    let upper = name.as_str().to_ascii_uppercase();
    upper.starts_with("YARD_") || upper.starts_with("REX_") || matches!(upper.as_str(), "HTTP_PROXY" | "HTTPS_PROXY" | "NO_PROXY" | "ALL_PROXY")
}

/// A sandbox's environment: at most [`MAX_ENV`] variables, values at most 4 KiB, 32 KiB in all
/// (413 past either), and none of Yard's own or Rex's ([`is_reserved_env`]).
pub fn validate_env(env: &Env) -> Result<(), ValidationError> {
    if env.len() > MAX_ENV {
        return Err(ValidationError::new("env", format!("{} variables; the most is {MAX_ENV}", env.len())));
    }
    let mut total = 0;
    for (k, v) in env {
        if is_reserved_env(k) {
            let whose = if k.as_str().to_ascii_uppercase().starts_with("REX_") { "the template's" } else { "Yard's" };
            return Err(ValidationError::new("env", format!("{k} is {whose} to set")));
        }
        if v.len() > MAX_ENV_VALUE_BYTES {
            return Err(ValidationError::too_large("env", format!("{k} is {} bytes; the most is {MAX_ENV_VALUE_BYTES}", v.len())));
        }
        if v.contains('\0') {
            return Err(ValidationError::new("env", format!("{k} holds a NUL byte")));
        }
        total += k.as_str().len() + v.len();
    }
    if total > MAX_ENV_TOTAL_BYTES {
        return Err(ValidationError::too_large("env", format!("{total} bytes in all; the most is {MAX_ENV_TOTAL_BYTES}")));
    }
    Ok(())
}

/// The bytes in all of `files`.
pub fn files_total_bytes<'a>(files: impl IntoIterator<Item = &'a FileContent>) -> usize {
    files.into_iter().map(|f| f.0.len()).sum()
}

/// A sandbox's files: at most 512 KiB together. (Which keys a sandbox may have is its
/// template's to say: see [`crate::SandboxSpec::validate_for`].)
pub fn validate_files_size(total: usize) -> Result<(), ValidationError> {
    if total > MAX_FILES_TOTAL_BYTES {
        return Err(ValidationError::too_large("files", format!("{total} bytes in all; the most is {MAX_FILES_TOTAL_BYTES}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(s: &str) -> LabelKey {
        s.parse().unwrap()
    }

    #[test]
    fn selectors() {
        let s: LabelSelector = "example.com/role=builder".parse().unwrap();
        let mut labels = Labels::new();
        assert!(!s.matches(&labels));
        labels.insert(key("example.com/role"), "builder".parse().unwrap());
        assert!(s.matches(&labels));
        assert!("a=".parse::<LabelSelector>().is_ok());
        assert!("a".parse::<LabelSelector>().is_err());
        assert!("=b".parse::<LabelSelector>().is_err());
    }

    #[test]
    fn limits() {
        let mut a = Annotations::new();
        a.insert(key("k"), "x".repeat(MAX_ANNOTATION_BYTES));
        assert!(validate_annotations(&a).is_ok());
        a.insert(key("k"), "x".repeat(MAX_ANNOTATION_BYTES + 1));
        assert!(validate_annotations(&a).unwrap_err().too_large);
        let a: Annotations = (0..17).map(|i| (key(&format!("k{i:02}")), "x".repeat(4000))).collect();
        assert!(validate_annotations(&a).is_err());
        let mut l = Labels::new();
        l.insert(key("yard.dev/x"), "".parse().unwrap());
        assert!(validate_labels(&l).is_err());
        let mut e = Env::new();
        e.insert("https_proxy".parse().unwrap(), "x".into());
        assert!(validate_env(&e).is_err());
        // How Rex runs is the template's: a client's REX_* is refused, saying whose it is.
        let e: Env = [("REX_MAX_SESSIONS".parse().unwrap(), "30".to_string())].into_iter().collect();
        assert!(validate_env(&e).unwrap_err().to_string().contains("the template's"));
        let e: Env = [("REXX".parse().unwrap(), "x".to_string())].into_iter().collect();
        assert!(validate_env(&e).is_ok(), "only REX_ is Rex's");
        assert!(validate_files_size(MAX_FILES_TOTAL_BYTES).is_ok());
        assert!(validate_files_size(MAX_FILES_TOTAL_BYTES + 1).unwrap_err().too_large);
    }

    #[test]
    fn files_are_base64_and_never_logged() {
        let f: FileContent = serde_json::from_str("\"aGVsbG8=\"").unwrap();
        assert_eq!(f.0, b"hello");
        assert_eq!(format!("{f:?}"), "FileContent(5 bytes)");
        assert!(serde_json::from_str::<FileContent>("\"not base64!\"").is_err());
    }
}
