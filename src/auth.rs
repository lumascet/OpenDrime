//! OAuth 2 (PKCE, loopback redirect) against app.drime.cloud, plus DPAPI-protected storage
//! for tokens and unlocked vault keys. The user's password never passes through drime-od:
//! sign-in happens in the browser.

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const WEB: &str = "https://app.drime.cloud";
// Drime's desktop OAuth client (public client, PKCE).
const CLIENT_ID: &str = "drime_desktop";
/// same scopes as Drime's own desktop app (sharing.* for share links, analytics.read for space usage)
const SCOPE: &str = "files.write files.read folders.write folders.read workspaces.read vault.write vault.read analytics.read notifications.read contacts.read sharing.read sharing.write";
const CALLBACK: &str = "/callback";

#[derive(Clone, Serialize, Deserialize)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
}

impl Tokens {
    pub fn expires_soon(&self) -> bool {
        now() + 120 >= self.expires_at
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

pub fn data_dir() -> Result<PathBuf> {
    let base = std::env::var_os("APPDATA").ok_or_else(|| anyhow!("APPDATA not set"))?;
    let d = PathBuf::from(base).join("drime-od");
    std::fs::create_dir_all(&d)?;
    Ok(d)
}

fn rand_b64(n: usize) -> String {
    let mut b = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

fn parse_token_response(v: serde_json::Value) -> Result<Tokens> {
    let at = v["access_token"].as_str().unwrap_or("").trim().to_string();
    let rt = v["refresh_token"].as_str().unwrap_or("").trim().to_string();
    if at.is_empty() || rt.is_empty() {
        bail!("token response without access/refresh token");
    }
    let exp = v["expires_in"].as_u64().unwrap_or(3600);
    Ok(Tokens { access_token: at, refresh_token: rt, expires_at: now() + exp })
}

async fn token_request(http: &reqwest::Client, form: &[(&str, &str)]) -> Result<Tokens> {
    let r = http.post(format!("{WEB}/oauth/token")).form(form).timeout(std::time::Duration::from_secs(30)).send().await.context("oauth/token")?;
    let st = r.status();
    let body = r.text().await?;
    if !st.is_success() {
        bail!("oauth/token: HTTP {st}: {}", body.chars().take(300).collect::<String>());
    }
    parse_token_response(serde_json::from_str(&body)?)
}

/// New tokens for `current`, safe with several processes (app + CLI) sharing tokens.bin:
/// Drime's refresh tokens are single-use, so whoever refreshes first must be the only one.
/// Takes a lock file, then prefers tokens another process already rotated, else refreshes.
pub async fn refreshed(http: &reqwest::Client, current: &Tokens) -> Result<Tokens> {
    if cfg!(test) {
        bail!("unit tests never use the stored sign-in");
    }
    let lock_path = data_dir()?.join("tokens.lock");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let _lock = loop {
        use std::os::windows::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new().create(true).write(true).share_mode(0).open(&lock_path) {
            Ok(f) => break f,
            Err(_) if std::time::Instant::now() < deadline => tokio::time::sleep(std::time::Duration::from_millis(150)).await,
            Err(e) => return Err(e).context("token lock"),
        }
    };
    if let Ok(disk) = load_tokens() {
        if disk.refresh_token != current.refresh_token && !disk.expires_soon() {
            return Ok(disk); // another process refreshed in the meantime
        }
    }
    let base = load_tokens().ok().filter(|d| d.refresh_token != current.refresh_token).unwrap_or_else(|| current.clone());
    let nt = refresh(http, &base.refresh_token).await?;
    // the old refresh token is spent now: keep the new one even if it can't be saved this time
    if let Err(e) = save_tokens(&nt) {
        tracing::warn!("saving the new sign-in failed ({e:#}); it is kept in memory");
    }
    Ok(nt)
}

pub async fn refresh(http: &reqwest::Client, refresh_token: &str) -> Result<Tokens> {
    token_request(http, &[("grant_type", "refresh_token"), ("refresh_token", refresh_token), ("client_id", CLIENT_ID)]).await
}

/// Interactive browser sign-in.
pub async fn login() -> Result<Tokens> {
    let verifier = rand_b64(48);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = rand_b64(24);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let redirect = format!("http://127.0.0.1:{port}{CALLBACK}");
    let mut auth = url::Url::parse(&format!("{WEB}/oauth/authorize"))?;
    auth.query_pairs_mut()
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", &redirect)
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPE)
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");
    println!("Opening your browser to sign in to Drime. If it doesn't open, visit:\n{auth}\n");
    let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", auth.as_str()]).spawn();

    let code = loop {
        let (mut sock, _) = tokio::time::timeout(std::time::Duration::from_secs(600), listener.accept())
            .await
            .context("timed out waiting for the browser sign-in")??;
        let mut buf = vec![0u8; 8192];
        let n = sock.read(&mut buf).await?;
        let req = String::from_utf8_lossy(&buf[..n]);
        let path = req.split_whitespace().nth(1).unwrap_or("/");
        let u = url::Url::parse(&format!("http://127.0.0.1{path}"))?;
        if u.path() != CALLBACK {
            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").await;
            continue;
        }
        let q: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
        let (status, msg, result) = if q.get("state") != Some(&state) {
            ("400 Bad Request", "State mismatch. Close this tab and try again.", None)
        } else if let Some(e) = q.get("error") {
            ("400 Bad Request", "Sign-in was declined.", Some(Err(anyhow!("authorization denied: {e}"))))
        } else if let Some(c) = q.get("code") {
            ("200 OK", "Signed in. You can close this tab and return to drime-od.", Some(Ok(c.clone())))
        } else {
            ("400 Bad Request", "No authorization code received.", None)
        };
        let html = format!("<!doctype html><meta charset=utf-8><title>drime-od</title><p style=\"font:16px system-ui;margin:3em\">{msg}</p>");
        let _ = sock
            .write_all(format!("HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}", html.len()).as_bytes())
            .await;
        if let Some(r) = result {
            break r?;
        }
    };
    let http = reqwest::Client::new();
    token_request(&http, &[
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("redirect_uri", &redirect),
        ("client_id", CLIENT_ID),
        ("code_verifier", &verifier),
    ])
    .await
}

// ------------------------------------------------------------------ DPAPI storage

pub fn save_tokens(t: &Tokens) -> Result<()> {
    write_protected("tokens.bin", &serde_json::to_vec(t)?)
}

pub fn load_tokens() -> Result<Tokens> {
    let raw = read_protected("tokens.bin").context("not signed in: run `drime-od login`")?;
    Ok(serde_json::from_slice(&raw)?)
}

pub fn write_protected(name: &str, data: &[u8]) -> Result<()> {
    let enc = dpapi::protect(data)?;
    let p = data_dir()?.join(name);
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, enc)?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

pub fn read_protected(name: &str) -> Result<Vec<u8>> {
    let enc = std::fs::read(data_dir()?.join(name))?;
    dpapi::unprotect(&enc)
}

pub fn remove(name: &str) -> Result<()> {
    let p = data_dir()?.join(name);
    if p.exists() {
        std::fs::remove_file(p)?;
    }
    Ok(())
}

mod dpapi {
    use anyhow::{anyhow, Result};
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    const ENTROPY: &[u8] = b"drime-od v1";

    fn blob(d: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: d.len() as u32, pbData: d.as_ptr() as *mut u8 }
    }

    unsafe fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(HLOCAL(out.pbData as _));
        v
    }

    pub fn protect(d: &[u8]) -> Result<Vec<u8>> {
        let input = blob(d);
        let ent = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptProtectData(&input, None, Some(&ent), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
                .map_err(|e| anyhow!("CryptProtectData: {e}"))?;
            Ok(take(out))
        }
    }

    pub fn unprotect(d: &[u8]) -> Result<Vec<u8>> {
        let input = blob(d);
        let ent = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptUnprotectData(&input, None, Some(&ent), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
                .map_err(|e| anyhow!("CryptUnprotectData: {e}"))?;
            Ok(take(out))
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dpapi_roundtrip() {
        let enc = super::dpapi::protect(b"secret").unwrap();
        assert_ne!(enc, b"secret");
        assert_eq!(super::dpapi::unprotect(&enc).unwrap(), b"secret");
    }
}
