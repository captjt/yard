//! Where the API is, and the token to reach it with: a flag, then the environment, then a
//! context in `~/.config/yard/config.toml` (or under `$XDG_CONFIG_HOME`).
//!
//! A token is never taken from an argument, and never printed, logged or put in an address. A
//! token file that others can read is refused, as ssh refuses such a key, and a token is never
//! sent over plain HTTP to anything but this machine unless `--insecure-http` says so.

use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    net::IpAddr,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};

use crate::fail::{Fail, R};

/// The most a token file may hold: a token is about 100 bytes.
const TOKEN_FILE_LIMIT: u64 = 4096;

/// A bearer token. Its `Debug` shows nothing of it, and nothing here displays it.
pub struct Token(String);

impl Token {
    /// One token, from text read from `from` (a file, or the environment).
    pub fn parse(raw: &str, from: &str) -> R<Token> {
        let t = raw.trim();
        if t.is_empty() {
            return Err(Fail::new(format!("{from} holds no token")));
        }
        if t.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(Fail::new(format!("{from} holds more than a token: it should be one line, the token alone")));
        }
        Ok(Token(t.to_string()))
    }

    /// `Authorization: Bearer …`, marked sensitive so nothing that logs headers shows it.
    pub fn header(&self) -> R<HeaderValue> {
        let mut v = HeaderValue::from_str(&format!("Bearer {}", self.0)).map_err(|_| Fail::new("the token holds characters a header can't carry"))?;
        v.set_sensitive(true);
        Ok(v)
    }

    fn secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(…)")
    }
}

/// Reads a token file, refusing one that anyone but its owner can read or write.
pub fn read_token_file(path: &Path) -> R<Token> {
    let shown = path.display();
    let meta = fs::metadata(path).map_err(|e| Fail::new(format!("can't read the token file {shown}: {e}")))?;
    if !meta.is_file() {
        return Err(Fail::new(format!("the token file {shown} isn't a file")));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(Fail::new(format!("the token file {shown} can be read by others (mode {mode:03o}): a token must be the owner's alone. Run: chmod 600 {shown}")));
    }
    if meta.len() > TOKEN_FILE_LIMIT {
        return Err(Fail::new(format!("the token file {shown} is {} bytes: that's not a token", meta.len())));
    }
    let mut s = String::new();
    File::open(path).and_then(|f| f.take(TOKEN_FILE_LIMIT).read_to_string(&mut s)).map_err(|e| Fail::new(format!("can't read the token file {shown}: {e}")))?;
    Token::parse(&s, &format!("the token file {shown}"))
}

/// The flags that say where to connect.
#[derive(Debug, Default, Clone)]
pub struct ConnArgs {
    pub api: Option<String>,
    pub token_file: Option<PathBuf>,
    pub context: Option<String>,
    pub insecure_http: bool,
}

/// The config file: the contexts, and which is current.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    #[serde(default)]
    pub contexts: BTreeMap<String, Context>,
}

/// A Yard to talk to. Its token is in `tokens/<name>` beside the config, mode 0600.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Context {
    pub api: String,
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// `$XDG_CONFIG_HOME/yard`, or `~/.config/yard`.
pub fn config_dir() -> R<PathBuf> {
    if let Some(x) = env("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
        return Ok(x.join("yard"));
    }
    let home = env("HOME").ok_or_else(|| Fail::new("HOME isn't set, so there's no config directory: set XDG_CONFIG_HOME"))?;
    Ok(PathBuf::from(home).join(".config/yard"))
}

/// A context's name: letters, digits, `-`, `_` and `.`, not starting with `.`, at most 64.
pub fn check_context_name(name: &str) -> R<()> {
    let ok = !name.is_empty() && name.len() <= 64 && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok { Ok(()) } else { Err(Fail::new(format!("{name:?} can't name a context: use letters, digits, '-', '_' and '.'"))) }
}

impl Config {
    pub fn path(dir: &Path) -> PathBuf {
        dir.join("config.toml")
    }

    pub fn token_path(dir: &Path, name: &str) -> PathBuf {
        dir.join("tokens").join(name)
    }

    pub fn load(dir: &Path) -> R<Config> {
        let path = Self::path(dir);
        match fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s).map_err(|e| Fail::new(format!("{} isn't a config yard can read: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(Fail::new(format!("can't read {}: {e}", path.display()))),
        }
    }

    pub fn save(&self, dir: &Path) -> R<()> {
        make_private_dir(dir)?;
        let text = toml::to_string(self).map_err(|e| Fail::new(format!("can't write the config: {e}")))?;
        write_private(&Self::path(dir), text.as_bytes())
    }
}

fn make_private_dir(dir: &Path) -> R<()> {
    fs::create_dir_all(dir).map_err(|e| Fail::new(format!("can't make {}: {e}", dir.display())))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| Fail::new(format!("can't make {} private: {e}", dir.display())))
}

/// Writes a file only its owner can read, by a rename, so no one ever sees it half written or
/// readable by others.
fn write_private(path: &Path, bytes: &[u8]) -> R<()> {
    let dir = path.parent().expect("a file in a directory");
    let tmp = dir.join(format!(".{}.{}", path.file_name().and_then(|n| n.to_str()).unwrap_or("file"), std::process::id()));
    let _ = fs::remove_file(&tmp);
    let written = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).and_then(|mut f| f.write_all(bytes).and_then(|_| f.sync_all()));
    if let Err(e) = written.and_then(|_| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(Fail::new(format!("can't write {}: {e}", path.display())));
    }
    Ok(())
}

/// Stores a context's token in its own file, mode 0600.
pub fn store_token(dir: &Path, name: &str, token: &Token) -> R<PathBuf> {
    let tokens = dir.join("tokens");
    make_private_dir(dir)?;
    make_private_dir(&tokens)?;
    let path = Config::token_path(dir, name);
    write_private(&path, format!("{}\n", token.secret()).as_bytes())?;
    Ok(path)
}

/// Where to connect, and with what.
pub struct Target {
    pub api: String,
    pub token: Token,
    /// Where the token came from, for a 401: never the token itself.
    pub from: String,
}

/// The API's address and the token, from the flags, then the environment, then the context.
///
/// A context's token goes only to that context's own address: with `--api` or `YARD_API`
/// naming another, the token has to come from a flag or the environment too.
pub fn resolve(args: &ConnArgs) -> R<Target> {
    let dir = config_dir()?;
    let config = Config::load(&dir)?;
    let named = args.context.clone().or_else(|| env("YARD_CONTEXT"));
    let context = match named.or_else(|| config.current.clone()) {
        Some(name) => match config.contexts.get(&name) {
            Some(c) => Some((name, c.clone())),
            None => return Err(Fail::new(format!("there's no context {name:?}: see yard context ls"))),
        },
        None => None,
    };
    let (api, api_from_context) = match args.api.clone().or_else(|| env("YARD_API")) {
        Some(a) => (a, false),
        None => match &context {
            Some((_, c)) => (c.api.clone(), true),
            None => return Err(Fail::new("no API address: give --api URL, set YARD_API, or add a context (yard context add NAME --api URL)")),
        },
    };
    let api = check_api(&api, args.insecure_http)?;
    let (token, from) = if let Some(p) = &args.token_file {
        (read_token_file(p)?, format!("--token-file {}", p.display()))
    } else if let Some(p) = env("YARD_TOKEN_FILE") {
        (read_token_file(Path::new(&p))?, format!("YARD_TOKEN_FILE ({p})"))
    } else if let Some(t) = env("YARD_TOKEN") {
        (Token::parse(&t, "YARD_TOKEN")?, "YARD_TOKEN".to_string())
    } else if let Some((name, c)) = &context {
        if !api_from_context && check_api(&c.api, true)? != api {
            return Err(Fail::new(format!("context {name}'s token is for {}, not {api}: give --token-file for {api}", c.api)));
        }
        let path = Config::token_path(&dir, name);
        (read_token_file(&path)?, format!("context {name} ({})", path.display()))
    } else {
        return Err(Fail::new("no token: give --token-file PATH, set YARD_TOKEN_FILE (or YARD_TOKEN), or add a context (yard context add NAME --api URL)"));
    };
    Ok(Target { api, token, from })
}

/// The API's base URL, checked: `http` or `https`, nothing in it that could carry a secret, and
/// plain HTTP only to this machine unless `insecure_http`. Answers it without a trailing `/`.
pub fn check_api(raw: &str, insecure_http: bool) -> R<String> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|e| Fail::new(format!("{raw:?} isn't an address: {e} (give one like https://yard.example.com)")))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Fail::new("the API's address has a user or password in it: a token goes in a token file, never in an address"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(Fail::new("the API's address has a query or fragment: give the address alone"));
    }
    let host = url.host().ok_or_else(|| Fail::new(format!("{raw:?} has no host")))?;
    match url.scheme() {
        "https" => {}
        "http" => {
            let loopback = match host {
                url::Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
                url::Host::Ipv4(ip) => IpAddr::V4(ip).is_loopback(),
                url::Host::Ipv6(ip) => IpAddr::V6(ip).is_loopback(),
            };
            if !loopback && !insecure_http {
                return Err(Fail::new(format!(
                    "refusing to send a token over plain HTTP to {host}: anyone on the way could take it. Use https://, or --insecure-http if you mean it"
                )));
            }
        }
        s => return Err(Fail::new(format!("{s}:// isn't an API address: use https:// (or http:// to this machine)"))),
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_only_to_this_machine() {
        assert_eq!(check_api("http://127.0.0.1:7300/", false).unwrap(), "http://127.0.0.1:7300");
        assert!(check_api("http://localhost:7300", false).is_ok());
        assert!(check_api("http://[::1]:7300", false).is_ok());
        assert!(check_api("http://10.0.0.2:7300", false).unwrap_err().message.contains("plain HTTP"));
        assert!(check_api("http://yard.example.com", true).is_ok());
        assert!(check_api("https://yard.example.com/prefix/", false).unwrap().ends_with("/prefix"));
        assert!(check_api("https://user:secret@yard.example.com", false).is_err());
        assert!(check_api("https://yard.example.com/?token=x", false).is_err());
        assert!(check_api("ftp://yard.example.com", false).is_err());
    }

    #[test]
    fn a_token_never_shows() {
        let t = Token::parse(" yard_abc_def_ghi \n", "test").unwrap();
        assert_eq!(format!("{t:?}"), "Token(…)");
        assert!(t.header().unwrap().is_sensitive());
        assert!(Token::parse("two tokens", "test").is_err());
        assert!(Token::parse("  ", "test").is_err());
    }
}
