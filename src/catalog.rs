//! The ArtCraft Launcher catalog: which apps exist and where they come from.
//!
//! The catalog is Ed25519-signed by ArtCraft; the signature is checked against the launcher's
//! pinned public key before parsing. A valid signature still cannot redirect installs:
//! official apps must live at `storytold/<id>` and be signed by ArtCraft's Apple team, and
//! community apps must match the repository and team pinned in `COMMUNITY` below. On Linux,
//! official tarballs must also be PGP-signed by ArtCraft's pinned release key.

use crate::net::Http;
use crate::util::home;
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey, pkcs8::DecodePublicKey};
use serde::Deserialize;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

pub const CATALOG_URL: &str = "https://getartcraft.com/launcher-catalog.toml";
pub const SIGNATURE_URL: &str = "https://getartcraft.com/launcher-catalog.toml.sig";
/// From storytold/craft-launcher, crates/core/assets/launcher-catalog-public-key.pem.
const PUBLIC_KEY_PEM: &str = include_str!("../assets/launcher-catalog-public-key.pem");
const MAX_CATALOG: u64 = 8 << 20;
const MAX_SIGNATURE: u64 = 128;

/// Apple Developer team that signs every official ArtCraft app.
pub const ARTCRAFT_TEAM: &str = "DJ6XS33FX8";

/// Community apps craftctl will install: (id, GitHub repository, Apple team, Linux PGP key).
/// Adding one is a code change on purpose, as it is in the launcher.
pub const COMMUNITY: &[(&str, &str, &str, Option<&str>)] =
    &[("solidcraft", "tangency-labs/solidcraft", "G5QA5U5X2S", None)];

#[derive(Debug, Clone, PartialEq)]
pub struct App {
    pub id: String,
    pub name: String,
    /// CLI is `<binary>-cli`.
    pub binary: String,
    /// GUI bundle is `/Applications/<bundle_name>.app`.
    pub bundle_name: String,
    pub repo: String,
    pub team: String,
    /// Fingerprint of the key that signs Linux releases, if the publisher signs them.
    pub linux_key: Option<String>,
    /// One-line description from the catalog, e.g. "Parametric 3D CAD".
    pub tagline: Option<String>,
}

#[derive(Debug)]
pub struct Catalog {
    pub apps: Vec<App>,
    /// Rows refused by the identity policy: (id, reason).
    pub rejected: Vec<(String, String)>,
    /// Apps the catalog lists with release data but no stable release yet (nightly only).
    pub unreleased: Vec<String>,
}

#[derive(Deserialize)]
struct Record {
    id: String,
    name: String,
    #[serde(default)]
    binary: Option<String>,
    #[serde(default)]
    mac_bundle_name: Option<String>,
    #[serde(default)]
    mac_team: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    tagline: Option<String>,
}

#[derive(Deserialize)]
struct Document {
    apps: Vec<toml::Value>,
}

pub fn pinned_key() -> VerifyingKey {
    VerifyingKey::from_public_key_pem(PUBLIC_KEY_PEM).expect("compiled catalog key is valid")
}

pub fn verify(bytes: &[u8], signature: &[u8], key: &VerifyingKey) -> Result<()> {
    let encoded = std::str::from_utf8(signature).context("signature is not UTF-8")?.trim();
    let raw = STANDARD.decode(encoded).context("signature is not base64")?;
    let sig = Signature::from_slice(&raw).map_err(|_| anyhow!("signature is not 64 bytes"))?;
    key.verify_strict(bytes, &sig)
        .map_err(|_| anyhow!("catalog signature does not match ArtCraft's pinned key"))
}

fn safe_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Apply the identity policy to one catalog row.
fn vet(r: Record) -> Result<App, String> {
    if !safe_name(&r.id) {
        return Err("unsafe app id".into());
    }
    let repo = r.repo.unwrap_or_default();
    let (team, linux_key) = if r.kind.as_deref() == Some("official") {
        if repo != format!("storytold/{}", r.id) {
            return Err(format!("official app outside storytold/{}", r.id));
        }
        if r.mac_team.as_deref().is_some_and(|t| t != ARTCRAFT_TEAM) {
            return Err("official app with a non-ArtCraft signing team".into());
        }
        (ARTCRAFT_TEAM.to_string(), Some(crate::pgp::ARTCRAFT_FPR.to_string()))
    } else {
        match COMMUNITY.iter().find(|(id, ..)| *id == r.id) {
            Some((_, pinned_repo, pinned_team, key)) if repo == *pinned_repo => {
                (pinned_team.to_string(), key.map(String::from))
            }
            Some(_) => return Err("repository differs from the pinned one".into()),
            None => return Err("community app not in craftctl's pinned allowlist".into()),
        }
    };
    let binary = r.binary.unwrap_or_else(|| r.id.clone());
    if !safe_name(&binary) {
        return Err("unsafe binary name".into());
    }
    let bundle_name = r.mac_bundle_name.unwrap_or_else(|| r.name.clone());
    if bundle_name.is_empty() || bundle_name.contains('/') || bundle_name.starts_with('.') {
        return Err("unsafe bundle name".into());
    }
    let tagline = r.tagline.filter(|t| !t.trim().is_empty());
    Ok(App { id: r.id, name: r.name, binary, bundle_name, repo, team, linux_key, tagline })
}

/// Parse verified catalog bytes. Bad rows are skipped, not fatal.
pub fn parse(bytes: &[u8]) -> Result<Catalog> {
    let text = std::str::from_utf8(bytes).context("catalog is not UTF-8")?;
    let doc: Document = toml::from_str(text).context("parsing catalog")?;
    let mut cat = Catalog { apps: vec![], rejected: vec![], unreleased: vec![] };
    let has_release_data = doc.apps.iter().any(|r| r.get("releases").is_some());
    for row in doc.apps {
        let id = row.get("id").and_then(|v| v.as_str()).unwrap_or("?").to_string();
        // Catalogs that carry release metadata list nightly-only and not-yet-built apps too;
        // those have no GitHub "latest" release to install.
        if has_release_data && row.get("releases").and_then(|r| r.get("stable")).is_none() {
            cat.unreleased.push(id);
            continue;
        }
        match row.try_into::<Record>() {
            Ok(rec) => match vet(rec) {
                Ok(app) => cat.apps.push(app),
                Err(why) => cat.rejected.push((id, why)),
            },
            Err(e) => cat.rejected.push((id, format!("malformed row: {e}"))),
        }
    }
    if cat.apps.is_empty() {
        bail!("catalog has no usable apps");
    }
    Ok(cat)
}

fn cache_dir() -> PathBuf {
    if cfg!(target_os = "macos") {
        return home().join("Library/Caches/craftctl");
    }
    match std::env::var_os("XDG_CACHE_HOME") {
        Some(d) if !d.is_empty() => PathBuf::from(d).join("craftctl"),
        _ => home().join(".cache/craftctl"),
    }
}

/// How long craftctl keeps working from a cached catalog it cannot refresh.
pub const MAX_STALE: Duration = Duration::from_secs(3 * 24 * 60 * 60);

const UPDATE_HINT: &str = "if ArtCraft changed its signing key, update craftctl: \
     curl -fsSL https://raw.githubusercontent.com/badriram/craftctl/main/install.sh | sh";

/// Why a fresh catalog could not be used.
enum Fresh {
    /// Network or HTTP failure.
    Unreachable(anyhow::Error),
    /// Downloaded, but the signature does not match the pinned key (a key rotation, or tampering).
    BadSignature,
}

/// Decide what to do with a cached catalog that is `age` old: a warning to print, or an error
/// once it is older than `MAX_STALE`.
fn stale_policy(age: Duration, why: &Fresh) -> Result<String> {
    let days = age.as_secs() as f64 / 86_400.0;
    let reason = match why {
        Fresh::Unreachable(e) => format!("catalog unavailable ({})", crate::util::first_line(e)),
        Fresh::BadSignature => {
            format!("live catalog signature does not match craftctl's pinned key; {UPDATE_HINT}")
        }
    };
    if age > MAX_STALE {
        bail!(
            "{reason}; the cached copy was last verified {days:.1} days ago, more than {} days",
            MAX_STALE.as_secs() / 86_400
        );
    }
    Ok(format!("warning: {reason}; using the cached copy from {days:.1} days ago"))
}

/// Fetch, verify and parse the catalog; fall back to the last verified copy for up to
/// `MAX_STALE` when the live one cannot be fetched or verified.
pub fn load(http: &Http) -> Result<Catalog> {
    let key = pinned_key();
    let fresh = http
        .get_bytes(CATALOG_URL, MAX_CATALOG)
        .and_then(|b| Ok((b, http.get_bytes(SIGNATURE_URL, MAX_SIGNATURE)?)))
        .map_err(Fresh::Unreachable)
        .and_then(|(b, s)| match verify(&b, &s, &key) {
            Ok(()) => Ok((b, s)),
            Err(_) => Err(Fresh::BadSignature),
        });
    let (dir, toml_path, sig_path) = {
        let d = cache_dir();
        (d.clone(), d.join("launcher-catalog.toml"), d.join("launcher-catalog.toml.sig"))
    };
    let bytes = match fresh {
        Ok((b, s)) => {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(&toml_path, &b);
            let _ = std::fs::write(&sig_path, &s);
            b
        }
        Err(why) => {
            // The cache is written only after a successful verification, so its mtime is
            // when the catalog was last verified live.
            let age = std::fs::metadata(&toml_path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .unwrap_or(Duration::MAX);
            let Ok(b) = std::fs::read(&toml_path) else {
                return Err(stale_policy(Duration::MAX, &why).unwrap_err().context("no cached catalog"));
            };
            eprintln!("{}", stale_policy(age, &why)?);
            verify(&b, &std::fs::read(&sig_path)?, &key).context("cached catalog")?;
            b
        }
    };
    parse(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/hosted-catalog.toml");
    const FIXTURE_SIG: &[u8] = include_bytes!("../tests/fixtures/hosted-catalog.toml.sig");

    #[test]
    fn real_signed_catalog_verifies_with_pinned_key() {
        verify(FIXTURE, FIXTURE_SIG, &pinned_key()).unwrap();
        let cat = parse(FIXTURE).unwrap();
        assert!(cat.apps.iter().any(|a| a.id == "figcraft" && a.repo == "storytold/figcraft"));
        assert!(cat.apps.iter().all(|a| a.tagline.is_some()), "every app has a description");
        // Nightly-only (stencilcraft) and release-less (loopcraft) rows are set aside, not installed.
        for id in ["stencilcraft", "loopcraft"] {
            assert!(cat.unreleased.iter().any(|u| u == id), "{id} should be unreleased");
            assert!(!cat.apps.iter().any(|a| a.id == id));
        }
    }

    #[test]
    fn tampered_catalog_is_rejected() {
        let mut bad = FIXTURE.to_vec();
        bad[10] ^= 1;
        assert!(verify(&bad, FIXTURE_SIG, &pinned_key()).is_err());
    }

    #[test]
    fn stale_cache_warns_then_fails_after_three_days() {
        let day = Duration::from_secs(86_400);
        let w = stale_policy(2 * day, &Fresh::BadSignature).unwrap();
        assert!(w.starts_with("warning:") && w.contains("update craftctl"), "{w}");
        assert!(stale_policy(3 * day + Duration::from_secs(1), &Fresh::BadSignature).is_err());
        let net = Fresh::Unreachable(anyhow!("timed out"));
        assert!(stale_policy(day, &net).unwrap().contains("timed out"));
        assert!(stale_policy(Duration::MAX, &net).is_err());
    }

    /// Run by the scheduled `catalog-key` workflow: does the live catalog still verify with the
    /// pinned key? Fails as soon as ArtCraft rotates it.
    #[test]
    #[ignore = "network"]
    fn live_catalog_verifies_with_pinned_key() {
        let http = Http::new();
        let b = http.get_bytes(CATALOG_URL, MAX_CATALOG).unwrap();
        let s = http.get_bytes(SIGNATURE_URL, MAX_SIGNATURE).unwrap();
        verify(&b, &s, &pinned_key()).expect("live catalog no longer verifies: ArtCraft rotated its key?");
        parse(&b).unwrap();
    }

    fn row(extra: &str) -> Vec<u8> {
        format!("[[apps]]\nname = \"X\"\nmac_bundle_name = \"X\"\n{extra}\n").into_bytes()
    }

    #[test]
    fn policy_pins_official_and_community_identities() {
        let ok =
            parse(&row("id = \"figcraft\"\nkind = \"official\"\nrepo = \"storytold/figcraft\"")).unwrap();
        assert_eq!(ok.apps[0].team, ARTCRAFT_TEAM);

        let moved = row("id = \"figcraft\"\nkind = \"official\"\nrepo = \"evil/figcraft\"");
        assert!(parse(&moved).is_err());

        let team =
            row("id = \"figcraft\"\nkind = \"official\"\nrepo = \"storytold/figcraft\"\nmac_team = \"EVIL\"");
        assert!(parse(&team).is_err());

        let solid =
            parse(&row("id = \"solidcraft\"\nkind = \"community\"\nrepo = \"tangency-labs/solidcraft\""))
                .unwrap();
        assert_eq!(solid.apps[0].team, "G5QA5U5X2S");
        assert_eq!(solid.apps[0].linux_key, None);
        assert_eq!(ok.apps[0].linux_key.as_deref(), Some(crate::pgp::ARTCRAFT_FPR));

        let unknown = row("id = \"mailcraft\"\nkind = \"community\"\nrepo = \"someone/mailcraft\"");
        assert!(parse(&unknown).is_err());

        let traversal = row("id = \"../x\"\nkind = \"official\"\nrepo = \"storytold/../x\"");
        assert!(parse(&traversal).is_err());
    }
}
