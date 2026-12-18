//! Tokens: `yard_<id>_<secret>_<check>`. The ID looks a token up, the secret is 32 random bytes,
//! and the check refuses a typo without a lookup. Every part is lowercase base32, so `_` only ever
//! separates.
//!
//! Each token is a Secret in Yard's own namespace, never a tenant's: `yard-token-<id>`, labelled
//! `yard.dev/token`, holding the tenant, the scopes and the secret's SHA-256. Deleting it revokes
//! the token. A token is written once, to a file with mode 0600, and never to argv or a log.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write as _,
    os::unix::fs::OpenOptionsExt as _,
    path::Path,
};

use anyhow::{Context as _, bail};
use k8s_openapi::{api::core::v1::Secret, apimachinery::pkg::apis::meta::v1::ObjectMeta};
use sha2::{Digest as _, Sha256};
use yard_types::Scope;

/// The label on every token's Secret.
pub const LABEL: &str = "yard.dev/token";

const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// RFC 4648 base32, lowercase, without padding.
fn base32(bytes: &[u8]) -> String {
    let mut out = String::new();
    let (mut buf, mut bits) = (0u32, 0);
    for &b in bytes {
        buf = (buf << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            out.push(ALPHABET[((buf >> (bits - 5)) & 31) as usize] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buf << (5 - bits)) & 31) as usize] as char);
    }
    out
}

fn is_base32(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| ALPHABET.contains(&b))
}

fn check(id: &str, secret: &str) -> String {
    let sum = Sha256::digest(format!("yard_{id}_{secret}"));
    base32(&sum[..5])
}

/// The secret's SHA-256, in hex, as its Secret holds it.
pub fn hash(secret: &str) -> String {
    Sha256::digest(secret.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Equal, in a time that doesn't depend on where they differ.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    std::hint::black_box(a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y))) == 0
}

/// A token's ID and secret, when it's well formed and its check matches.
pub fn parse(token: &str) -> Option<(&str, &str)> {
    let rest = token.strip_prefix("yard_")?;
    let mut parts = rest.split('_');
    let (id, secret, sum) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || ![id, secret, sum].iter().all(|p| is_base32(p)) {
        return None;
    }
    same(check(id, secret).as_bytes(), sum.as_bytes()).then_some((id, secret))
}

/// A new token: the token itself, its ID, and its secret's hash.
pub struct Minted {
    pub token: String,
    pub id: String,
    pub hash: String,
}

pub fn mint() -> anyhow::Result<Minted> {
    let mut id = [0u8; 10];
    let mut secret = [0u8; 32];
    getrandom::fill(&mut id).context("random bytes")?;
    getrandom::fill(&mut secret).context("random bytes")?;
    let (id, secret) = (base32(&id), base32(&secret));
    let token = format!("yard_{id}_{secret}_{}", check(&id, &secret));
    Ok(Minted { hash: hash(&secret), token, id })
}

fn scope(s: &str) -> Option<Scope> {
    [Scope::Read, Scope::Manage, Scope::Attach].into_iter().find(|x| x.as_str() == s.trim())
}

pub fn secret_name(id: &str) -> String {
    format!("yard-token-{id}")
}

/// What a token's Secret says.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub id: String,
    pub tenant: String,
    pub scopes: BTreeSet<Scope>,
    pub hash: String,
}

impl Record {
    pub fn from_secret(s: &Secret) -> Option<Record> {
        let data = s.data.as_ref()?;
        let field = |k: &str| data.get(k).and_then(|v| String::from_utf8(v.0.clone()).ok());
        let id = s.metadata.name.as_deref()?.strip_prefix("yard-token-")?.to_string();
        let scopes = field("scopes")?.split(',').filter(|s| !s.is_empty()).map(scope).collect::<Option<BTreeSet<_>>>()?;
        Some(Record { id, tenant: field("tenant")?, scopes, hash: field("sha256")? })
    }

    /// Its scopes as its Secret holds them: each once, in the order read, manage, attach.
    pub fn scopes_text(&self) -> String {
        self.scopes.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(",")
    }

    pub fn to_secret(&self, namespace: &str) -> Secret {
        Secret {
            metadata: ObjectMeta {
                name: Some(secret_name(&self.id)),
                namespace: Some(namespace.into()),
                labels: Some(BTreeMap::from([(LABEL.to_string(), "true".to_string())])),
                ..ObjectMeta::default()
            },
            string_data: Some(BTreeMap::from([("tenant".to_string(), self.tenant.clone()), ("scopes".to_string(), self.scopes_text()), ("sha256".to_string(), self.hash.clone())])),
            type_: Some("Opaque".into()),
            ..Secret::default()
        }
    }

    /// Whether `secret` is this token's.
    pub fn accepts(&self, secret: &str) -> bool {
        same(hash(secret).as_bytes(), self.hash.as_bytes())
    }
}

/// Scopes as typed: comma-separated, each read, manage or attach.
fn parse_scopes(scopes: &str) -> anyhow::Result<BTreeSet<Scope>> {
    let scopes = scopes.split(',').map(|s| scope(s).ok_or_else(|| anyhow::anyhow!("{s:?} isn't a scope: read, manage or attach"))).collect::<anyhow::Result<BTreeSet<_>>>()?;
    if scopes.is_empty() {
        bail!("a token needs at least one scope");
    }
    Ok(scopes)
}

/// `yard-controller token create`: makes a token's Secret, and writes the token to `out` (mode
/// 0600, which must not exist yet). The token is printed nowhere. Gives back what the Secret
/// holds, the hash of the secret included.
pub async fn create(client: kube::Client, namespace: &str, tenant: &str, scopes: &str, out: &Path) -> anyhow::Result<Record> {
    let scopes = parse_scopes(scopes)?;
    if tenant.is_empty() {
        bail!("a token needs a tenant");
    }
    let mut file =
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(out).with_context(|| format!("{}: it's written once, so it mustn't exist", out.display()))?;
    let minted = mint()?;
    let record = Record { id: minted.id.clone(), tenant: tenant.into(), scopes, hash: minted.hash };
    let api: kube::Api<Secret> = kube::Api::namespaced(client, namespace);
    if let Err(e) = api.create(&Default::default(), &record.to_secret(namespace)).await {
        drop(file);
        let _ = std::fs::remove_file(out);
        return Err(e).context("making the token's Secret");
    }
    file.write_all(format!("{}\n", minted.token).as_bytes()).context("writing the token")?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_are_said_as_they_are_kept() {
        let r = Record { id: "x".into(), tenant: "t".into(), scopes: parse_scopes(" attach,read , read").unwrap(), hash: String::new() };
        assert_eq!(r.scopes_text(), "read,attach");
        let held = r.to_secret("yard-system").string_data.unwrap()["scopes"].clone();
        assert_eq!(held, r.scopes_text());
        assert!(parse_scopes("read,admin").is_err());
    }

    #[test]
    fn base32_is_rfc4648_lowercase() {
        assert_eq!(base32(b""), "");
        assert_eq!(base32(b"f"), "my");
        assert_eq!(base32(b"fo"), "mzxq");
        assert_eq!(base32(b"foobar"), "mzxw6ytboi");
    }

    #[test]
    fn tokens_parse_and_check() {
        let m = mint().unwrap();
        let (id, secret) = parse(&m.token).expect("a minted token parses");
        assert_eq!(id, m.id);
        assert_eq!(id.len(), 16);
        assert_eq!(secret.len(), 52);
        assert_eq!(hash(secret), m.hash);
        assert!(m.token.bytes().all(|b| b == b'_' || ALPHABET.contains(&b)));
        // A typo anywhere fails the check, without a lookup.
        for i in 5..m.token.len() {
            let mut t = m.token.clone().into_bytes();
            if t[i] == b'_' {
                continue;
            }
            t[i] = if t[i] == b'a' { b'b' } else { b'a' };
            assert!(parse(std::str::from_utf8(&t).unwrap()).is_none(), "a typo at {i} passed");
        }
        for bad in ["", "yard_", "yard_a_b", "yard_a_b_c_d", "Yard_a_b_c", "yard_A_b_c", "bearer"] {
            assert!(parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_record_round_trips_through_its_secret_and_checks_in_constant_time() {
        let m = mint().unwrap();
        let r = Record { id: m.id.clone(), tenant: "yard".into(), scopes: [Scope::Read, Scope::Attach].into(), hash: m.hash.clone() };
        let mut s = r.to_secret("yard-system");
        // As the API answers it: stringData becomes data.
        s.data = Some(s.string_data.take().unwrap().into_iter().map(|(k, v)| (k, k8s_openapi::ByteString(v.into_bytes()))).collect());
        let back = Record::from_secret(&s).unwrap();
        assert_eq!(back, r);
        let (_, secret) = parse(&m.token).unwrap();
        assert!(back.accepts(secret));
        assert!(!back.accepts("nope"));
        assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"abc", b"ab"));
    }
}
