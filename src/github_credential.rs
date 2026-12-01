//! GitHub credentials named by an environment variable.
//!
//! The variable holds either a token, used as is, or a GitHub App installation
//! reference `github-app:<app id>:<installation id>:<private key file>`. A
//! reference is exchanged for a short-lived installation token, cached for the
//! process and minted again before it expires. The key never leaves the file.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{
    collections::HashMap,
    error::Error,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const APP_PREFIX: &str = "github-app:";
const API: &str = "https://api.github.com";
/// Mint a new token once less than this remains; installation tokens last one
/// hour and a single Git transfer must fit in the remainder.
const REFRESH_MARGIN: i64 = 20 * 60;

static TOKENS: Mutex<Option<HashMap<String, (String, i64)>>> = Mutex::new(None);

#[derive(Debug, PartialEq)]
struct AppReference {
    app_id: u64,
    installation_id: u64,
    key_file: PathBuf,
}

fn parse(reference: &str) -> Result<AppReference> {
    let mut parts = reference.splitn(3, ':');
    let app_id = parts.next().and_then(|v| v.parse().ok()).filter(|v| *v > 0);
    let installation_id = parts.next().and_then(|v| v.parse().ok()).filter(|v| *v > 0);
    let key_file = parts
        .next()
        .filter(|v| v.starts_with('/'))
        .map(PathBuf::from);
    match (app_id, installation_id, key_file) {
        (Some(app_id), Some(installation_id), Some(key_file)) => Ok(AppReference {
            app_id,
            installation_id,
            key_file,
        }),
        _ => Err("invalid GitHub App credential reference".into()),
    }
}

fn value(name: &str) -> Result<String> {
    let value = std::env::var(name).map_err(|_| "GitHub credential missing")?;
    if value.is_empty() || value.contains(['\r', '\n']) {
        return Err("invalid GitHub credential".into());
    }
    Ok(value)
}

/// Check the named credential without contacting GitHub: a token is present,
/// or an App reference names a readable RSA private key.
pub fn check(name: &str) -> Result<()> {
    let value = value(name)?;
    if let Some(reference) = value.strip_prefix(APP_PREFIX) {
        key_pair(&parse(reference)?)?;
    }
    Ok(())
}

/// The bearer secret for the named credential.
pub fn resolve(name: &str) -> Result<String> {
    let value = value(name)?;
    let Some(reference) = value.strip_prefix(APP_PREFIX) else {
        return Ok(value);
    };
    let now = now()?;
    let mut tokens = TOKENS
        .lock()
        .map_err(|_| "GitHub credential cache poisoned")?;
    let cache = tokens.get_or_insert_with(HashMap::new);
    if let Some((token, expires)) = cache.get(reference)
        && expires - now > REFRESH_MARGIN
    {
        return Ok(token.clone());
    }
    let app = parse(reference)?;
    let jwt = app_jwt(&app, now)?;
    let installation_id = app.installation_id;
    // reqwest's blocking client must not run on an async runtime thread.
    let minted = std::thread::scope(|s| {
        s.spawn(|| mint(API, installation_id, &jwt).map_err(|e| e.to_string()))
            .join()
    })
    .map_err(|_| "GitHub App token request panicked")??;
    cache.insert(reference.to_string(), minted.clone());
    Ok(minted.0)
}

fn now() -> Result<i64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64)
}

fn key_pair(app: &AppReference) -> Result<ring::signature::RsaKeyPair> {
    let pem = std::fs::read_to_string(&app.key_file)
        .map_err(|_| "GitHub App private key is unreadable")?;
    let (label, body) = pem_body(&pem).ok_or("GitHub App private key is not PEM")?;
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(|_| "GitHub App private key is not PEM")?;
    match label.as_str() {
        "RSA PRIVATE KEY" => ring::signature::RsaKeyPair::from_der(&der),
        "PRIVATE KEY" => ring::signature::RsaKeyPair::from_pkcs8(&der),
        _ => return Err("GitHub App private key is not an RSA key".into()),
    }
    .map_err(|_| "GitHub App private key is not a valid RSA key".into())
}

fn pem_body(pem: &str) -> Option<(String, String)> {
    let mut lines = pem
        .lines()
        .map(str::trim)
        .skip_while(|l| !l.starts_with("-----BEGIN "));
    let label = lines
        .next()?
        .strip_prefix("-----BEGIN ")?
        .strip_suffix("-----")?
        .to_string();
    let end = format!("-----END {label}-----");
    let mut body = String::new();
    for line in lines {
        if line == end {
            return Some((label, body));
        }
        body.push_str(line);
    }
    None
}

/// An RS256 JWT for the App, backdated a minute for clock drift, valid nine.
fn app_jwt(app: &AppReference, now: i64) -> Result<String> {
    let key = key_pair(app)?;
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&serde_json::json!({
        "iat": now - 60,
        "exp": now + 9 * 60,
        "iss": app.app_id.to_string(),
    }))?);
    let message = format!("{header}.{claims}");
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        message.as_bytes(),
        &mut signature,
    )
    .map_err(|_| "GitHub App JWT signing failed")?;
    Ok(format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

fn mint(api: &str, installation_id: u64, jwt: &str) -> Result<(String, i64)> {
    #[derive(serde::Deserialize)]
    struct Minted {
        token: String,
        expires_at: String,
    }
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .post(format!(
            "{api}/app/installations/{installation_id}/access_tokens"
        ))
        .header("User-Agent", "releases")
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .bearer_auth(jwt)
        .send()
        .map_err(|_| "GitHub App token request failed")?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("GitHub App token request refused ({status})").into());
    }
    let minted: Minted = response
        .json()
        .map_err(|_| "invalid GitHub App token response")?;
    let expires = chrono::DateTime::parse_from_rfc3339(&minted.expires_at)
        .map_err(|_| "invalid GitHub App token expiry")?
        .timestamp();
    if minted.token.is_empty() || minted.token.contains(['\r', '\n']) {
        return Err("invalid GitHub App token".into());
    }
    Ok((minted.token, expires))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_references_are_parsed_strictly() {
        assert_eq!(
            parse("12:34:/etc/key.pem").unwrap(),
            AppReference {
                app_id: 12,
                installation_id: 34,
                key_file: "/etc/key.pem".into()
            }
        );
        for bad in [
            "",
            "12",
            "12:34",
            "0:34:/k",
            "12:0:/k",
            "x:34:/k",
            "12:34:relative.pem",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pem_bodies_are_read_between_matching_markers() {
        let pem =
            "junk\n-----BEGIN RSA PRIVATE KEY-----\nAAA\nBBB\n-----END RSA PRIVATE KEY-----\n";
        assert_eq!(
            pem_body(pem),
            Some(("RSA PRIVATE KEY".into(), "AAABBB".into()))
        );
        assert_eq!(pem_body("-----BEGIN X-----\nAAA\n"), None);
    }

    #[test]
    fn plain_tokens_resolve_unchanged_and_missing_keys_fail_checks() {
        // SAFETY: test-only variables with names no other test reads.
        unsafe {
            std::env::set_var("RELEASES_TEST_GITHUB_PLAIN", "ghs_fixture");
            std::env::set_var(
                "RELEASES_TEST_GITHUB_APP",
                "github-app:1:2:/nonexistent/releases-test-key.pem",
            );
        }
        assert_eq!(
            resolve("RELEASES_TEST_GITHUB_PLAIN").unwrap(),
            "ghs_fixture"
        );
        assert!(check("RELEASES_TEST_GITHUB_PLAIN").is_ok());
        assert!(check("RELEASES_TEST_GITHUB_APP").is_err());
        assert!(resolve("RELEASES_TEST_GITHUB_APP").is_err());
    }
}
