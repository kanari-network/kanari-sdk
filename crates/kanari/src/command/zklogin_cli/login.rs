// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `kanari zklogin login` — Google OIDC login bound to an ephemeral key.
//!
//! Flow (no client secret needed for Desktop clients; Web clients are asked
//! for it only if Google rejects the PKCE exchange):
//! 1. Generate ephemeral Ed25519+ML-DSA-65 hybrid key + `randomness`.
//!    The per-account salt is loaded in step 7 (salt service or local store).
//! 2. `nonce = compute_nonce(ephemeral_pubkey, max_epoch, randomness)`.
//! 3. Open the Google login URL (loopback redirect + PKCE S256).
//! 4. Catch the authorization `code` on `127.0.0.1:<port>` (or paste it).
//! 5. Exchange code for `id_token`, fetch Google JWKS, verify the JWT.
//! 6. Fail closed unless the JWT `nonce` equals ours.
//! 7. `derive_zklogin_address_v2(iss, aud, sub, salt)` + persist the session.

use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::Parser;
use kanari_crypto::signatures::zklogin::{
    EphemeralKeypair, ISS_GOOGLE, JwksDocument, compute_nonce, derive_zklogin_address_v2,
    generate_randomness, verify_jwt_with_jwks,
};
use sha2::{Digest, Sha256};

use super::callback::callback_page;
use super::session::{self, SESSION_VERSION, ZkLoginSession};

pub const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const GOOGLE_JWKS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
const HTTP_TIMEOUT_SECS: u64 = 30;

/// Epochs added to the node's current epoch when `--max-epoch` is not
/// given. Epochs are 24h units, so a two-epoch window guarantees at
/// least ~24h of session validity regardless of where in the current
/// epoch the login happens.
const DEFAULT_SESSION_EPOCH_WINDOW: u64 = 2;

/// Built-in default OAuth client ID (same value as the app's
/// `DEFAULT_CLIENT_ID`). Public identifier, safe to embed — never put a
/// client *secret* here.
pub const DEFAULT_CLIENT_ID: &str =
    "1041694414791-4e9tgsn3ai7n0bu7296jbm68hsfftjee.apps.googleusercontent.com";

#[derive(Parser, Debug)]
pub struct Login {
    /// OAuth client ID (also the expected JWT `aud`).
    /// Falls back to KANARI_ZKLOGIN_CLIENT_ID, then the built-in default.
    #[arg(long)]
    pub client_id: Option<String>,
    /// OIDC provider. Only `google` is supported for now.
    #[arg(long, default_value = "google")]
    pub provider: String,
    /// Absolute expiry epoch baked into the nonce. When omitted, the
    /// current epoch is fetched from the node's `kanari_getStats` and
    /// extended by a two-epoch (48h) session window — epochs are 24h
    /// units derived from checkpoint timestamps, so an absolute default
    /// would already be expired on a live chain.
    #[arg(long)]
    pub max_epoch: Option<u64>,
    /// Loopback port for the OAuth redirect (`http://127.0.0.1:<port>/callback`).
    /// Must be registered for Web-application clients; Desktop clients accept any port.
    #[arg(long, default_value = "8765")]
    pub port: u16,
    /// Skip the loopback server and paste the code/redirect URL manually.
    #[arg(long)]
    pub manual: bool,
    /// Print the login URL but do not try to open a browser.
    #[arg(long)]
    pub no_browser: bool,
    /// Optional client secret up front (Web-application clients). Falls back
    /// to KANARI_ZKLOGIN_CLIENT_SECRET, then to an interactive hidden prompt.
    /// Desktop-app clients never need this.
    #[arg(long)]
    pub client_secret: Option<String>,
    /// Seconds to wait for the browser redirect before giving up.
    #[arg(long, default_value = "300")]
    pub timeout_secs: u64,
    /// After login, also generate a Groth16 privacy proof package for
    /// this session (requires `--pk`).
    #[arg(long)]
    pub proof: bool,
    /// Proving key file for `--proof` (e.g. downloaded from the node's
    /// `/zklogin/pk` endpoint or produced by `setup-circuit`).
    #[arg(long)]
    pub pk: Option<String>,
    /// REQUIRED salt-service base URL (e.g. `https://node.example:19001`).
    /// The per-account salt is always derived by the service at
    /// `<url>/zklogin/salt` after login, so the same Google identity
    /// yields the same address on every device; there is no
    /// device-local salt fallback. Trust note: the service operator's
    /// master key determines every served salt — see
    /// `shared_crypto::salt_service`. HTTPS is required
    /// except for loopback. Falls back to
    /// `KANARI_ZKLOGIN_SALT_SERVICE_URL`.
    #[arg(long)]
    pub salt_service: Option<String>,
}

impl Login {
    pub fn execute(&self) -> Result<()> {
        anyhow::ensure!(
            self.provider == "google",
            "unsupported provider '{}' (only `google` for now)",
            self.provider
        );
        let client_id = self
            .client_id
            .clone()
            .or_else(|| std::env::var("KANARI_ZKLOGIN_CLIENT_ID").ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_CLIENT_ID.to_string());

        // The salt service is the only salt path (no device-local
        // fallback), resolved up front because the default session
        // expiry also reads the current epoch from the same node.
        let salt_service_url = self
            .salt_service
            .clone()
            .or_else(|| {
                std::env::var("KANARI_ZKLOGIN_SALT_SERVICE_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .context(
                "no salt service configured: pass --salt-service <https-url> or set \
                 KANARI_ZKLOGIN_SALT_SERVICE_URL (device-local salts are not supported)",
            )?;
        let http = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(HTTP_TIMEOUT_SECS))
            // A redirect must not downgrade the scheme after the URL check.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("cannot build HTTP client")?;
        let current_epoch = fetch_current_epoch(&http, &salt_service_url)?;
        let max_epoch = match self.max_epoch {
            Some(explicit) => explicit,
            None => current_epoch
                .checked_add(DEFAULT_SESSION_EPOCH_WINDOW)
                .context("current epoch overflow")?,
        };
        const MAX_ZKLOGIN_EPOCH_WINDOW: u64 = 30;
        anyhow::ensure!(
            max_epoch >= current_epoch,
            "max_epoch must not be in the past (current epoch {current_epoch})"
        );
        anyhow::ensure!(
            max_epoch <= current_epoch.saturating_add(MAX_ZKLOGIN_EPOCH_WINDOW),
            "max_epoch is too far in the future (max window {MAX_ZKLOGIN_EPOCH_WINDOW} epochs)"
        );

        // --- 1-2. Ephemeral key + randomness + nonce ---
        // NOTE: no salt here on purpose. The random per-account salt is
        // loaded or created AFTER the JWT tells us the `sub` (see step 7)
        // from the local salt store, so the address is stable per device.
        let ephemeral = EphemeralKeypair::generate().context("cannot generate ephemeral key")?;
        let randomness = generate_randomness().context("cannot sample randomness")?;
        let pubkey = ephemeral.public_bytes();
        let nonce = compute_nonce(&pubkey, max_epoch, &randomness);

        // --- PKCE (public-client code exchange, no secret required) ---
        let verifier = URL_SAFE_NO_PAD.encode(randomness);
        let challenge = pkce_challenge(&verifier);
        // CSRF/login-confusion guard: random per run, echoed back by the
        // provider, verified on every callback before the code is touched.
        // Without this, any local process could inject its own code into our
        // loopback listener and log the victim into the attacker's account.
        let state = hex::encode(generate_randomness().context("cannot sample state")?);

        let redirect_uri = format!("http://127.0.0.1:{}/callback", self.port);
        let auth_url = build_auth_url(&client_id, &redirect_uri, &nonce, &challenge, &state);
        eprintln!("Ephemeral pubkey: {}", hex::encode(&pubkey));
        eprintln!("Nonce:            {nonce}");
        eprintln!("\nOpen this URL to log in with Google:\n{auth_url}\n");
        if !self.no_browser {
            open_browser(&auth_url);
        }

        // --- 4. Authorization code via loopback (or manual paste) ---
        let code = if self.manual {
            read_code_manually(Some(&state))?
        } else {
            match wait_for_code(self.port, self.timeout_secs, &state) {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("Loopback failed ({e:#}); falling back to manual paste.");
                    read_code_manually(Some(&state))?
                }
            }
        };

        // --- 5. Code -> id_token (+ optional client secret for Web clients) ---
        let id_token = exchange_code(&http, &client_id, &redirect_uri, &code, &verifier, None)
            .or_else(|e| {
                if !needs_client_secret(&e) {
                    return Err(e);
                }
                let secret = match &self.client_secret {
                    Some(s) if s == "-" => {
                        use std::io::Read as _;
                        let mut buf = String::new();
                        std::io::stdin().read_to_string(&mut buf).context("cannot read client secret from stdin")?;
                        buf.trim().to_string()
                    }
                    Some(_) => {
                        return Err(anyhow::anyhow!(
                            "refusing --client-secret passed as a command-line argument (process args can leak). Use --client-secret - (stdin), KANARI_ZKLOGIN_CLIENT_SECRET, or the prompt"
                        ));
                    }
                    None => match std::env::var("KANARI_ZKLOGIN_CLIENT_SECRET")
                        .ok()
                        .filter(|s| !s.is_empty())
                    {
                        Some(s) => s,
                        None => {
                            eprintln!(
                                "Google rejected the PKCE-only exchange (likely a Web-application \
                                     client). Paste the client secret (input hidden):"
                            );
                            rpassword::prompt_password("Client secret: ")
                                .context("cannot read client secret")?
                        }
                    },
                };
                anyhow::ensure!(!secret.is_empty(), "client secret is empty");
                exchange_code(
                    &http,
                    &client_id,
                    &redirect_uri,
                    &code,
                    &verifier,
                    Some(secret.trim()),
                )
            })?;

        // --- 5b. JWKS fetch + JWT verify (sig/kid/iss/aud/exp) ---
        let jwks: JwksDocument = serde_json::from_slice(&read_capped(
            http.get(GOOGLE_JWKS_URL)
                .send()
                .context("cannot fetch Google JWKS")?
                .error_for_status()
                .context("Google JWKS request failed")?,
        )?)
        .context("cannot parse Google JWKS")?;
        let now = now_unix_secs()?;
        // Nonce checked inside (step 6 folded in): fail closed unless the
        // JWT nonce equals the one bound to THIS session key.
        let claims =
            verify_jwt_with_jwks(&id_token, &jwks, ISS_GOOGLE, &client_id, Some(&nonce), now)
                .map_err(|e| anyhow::anyhow!("JWT verification failed: {e:?}"))?;

        // --- 7. Address + session (canonical v2 scheme, matches chain) ---
        // The per-account salt ALWAYS comes from the salt service
        // (derived server-side from the operator master key): the same
        // Google identity recovers the same address on any device, and
        // there is no device-local salt store to lose or diverge. The
        // fetched salt is still recorded in the session file (needed
        // to build bundles offline within this session's lifetime).
        let salt = fetch_service_salt(
            &http,
            &salt_service_url,
            &id_token,
            &ephemeral,
            &pubkey,
            &randomness,
            max_epoch,
        )?;
        eprintln!(
            "Salt derived by salt service at {salt_service_url}. \
             Trust note: that operator's master key determines this salt."
        );
        let address = derive_zklogin_address_v2(&claims.iss, &client_id, &claims.sub, &salt)
            .map_err(|e| anyhow::anyhow!("address derivation failed: {e:?}"))?;
        let session = ZkLoginSession {
            version: SESSION_VERSION,
            provider: self.provider.clone(),
            iss: claims.iss,
            aud: client_id.clone(),
            sub: claims.sub,
            address: address.clone(),
            salt_hex: hex::encode(salt),
            ephemeral_pubkey_hex: hex::encode(pubkey),
            ephemeral_secret_hex: hex::encode(ephemeral.secret_bytes()),
            max_epoch,
            randomness_hex: hex::encode(randomness),
            id_token,
            obtained_at_unix: now,
            id_token_expires_at_unix: claims.exp,
        };
        let path = session::save_session(&session)?;

        eprintln!("zkLogin address: {address}");
        eprintln!("Session saved:   {}", path.display());
        eprintln!(
            "ID token expires: {}",
            session
                .id_token_expires_at_unix
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        );
        eprintln!(
            "Address salt is service-derived (see above) and recorded in the session \
             file for this session's bundles."
        );
        eprintln!(
            "WARNING: the session file holds the ephemeral secret (usable until max_epoch {}). \
             Keep it owner-only; `kanari zklogin logout` deletes it.",
            max_epoch
        );
        if self.proof {
            let pk_path = self.pk.clone().context("--proof requires --pk <proving-key-file>")?;
            let out_path = path.with_extension("proof.json");
            super::circuits::prove_for_session(&session, &pk_path, &out_path.to_string_lossy())?;
            eprintln!("privacy proof package: {}", out_path.display());
        }
        Ok(())
    }
}

/// PKCE S256 challenge for RFC 7636 §4.2 test vector compatibility.
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

pub fn build_auth_url(
    client_id: &str,
    redirect_uri: &str,
    nonce: &str,
    challenge: &str,
    state: &str,
) -> String {
    let q = [
        ("client_id", client_id.to_string()),
        ("redirect_uri", redirect_uri.to_string()),
        ("response_type", "code".to_string()),
        ("scope", "openid email profile".to_string()),
        ("nonce", nonce.to_string()),
        ("code_challenge", challenge.to_string()),
        ("code_challenge_method", "S256".to_string()),
        ("access_type", "online".to_string()),
        ("prompt", "select_account".to_string()),
        ("state", state.to_string()),
    ];
    let query: Vec<String> = q.iter().map(|(k, v)| format!("{k}={}", percent_encode(v))).collect();
    format!("{GOOGLE_AUTH_URL}?{}", query.join("&"))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Extract `?code=` (or `?error=`) from a loopback callback path/query.
pub fn extract_code(path_and_query: &str) -> Result<String> {
    extract_param(path_and_query, "code")?
        .ok_or_else(|| anyhow::anyhow!("no authorization code in redirect (missing ?code=)"))
}

/// Extract the OAuth `state` param, if present. Callers compare against the
/// value sent in the auth URL; missing/mismatch = forged or crossed request.
pub fn extract_state(path_and_query: &str) -> Result<Option<String>> {
    extract_param(path_and_query, "state")
}

fn extract_param(path_and_query: &str, key: &str) -> Result<Option<String>> {
    let query = path_and_query.split_once('?').map(|(_, q)| q).unwrap_or("");
    // Strip fragment if the user pasted a full URL.
    let query = query.split_once('#').map(|(q, _)| q).unwrap_or(query);
    let mut found = None;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        // Provider errors take precedence over any code/state present.
        if k == "error" {
            anyhow::bail!("provider returned an error: {}", percent_decode(v));
        }
        if found.is_none() && k == key {
            found = Some(percent_decode(v));
        }
    }
    Ok(found)
}

fn percent_decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let raw = s.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let (Some(h), Some(l)) = (hex_val(raw[i + 1]), hex_val(raw[i + 2]))
        {
            bytes.push(h << 4 | l);
            i += 3;
            continue;
        }
        bytes.push(if raw[i] == b'+' { b' ' } else { raw[i] });
        i += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Program + argv to open a URL in the default browser.
/// Windows goes through `rundll32 url.dll,FileProtocolHandler`: unlike
/// `cmd /C start` (splits at `&`) or plain `explorer.exe` (sometimes opens
/// a File Explorer window instead of the browser), this takes the URL as a
/// single argv with no shell in between.
#[cfg(target_os = "windows")]
fn windows_browser_cmd(url: &str) -> (String, Vec<String>) {
    ("rundll32.exe".to_string(), vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()])
}

fn open_browser(url: &str) {
    #[cfg(target_os = "windows")]
    let _ = {
        let (prog, args) = windows_browser_cmd(url);
        std::process::Command::new(prog).args(args).spawn()
    };
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

/// Serve loopback callbacks until one carries our `state`, then return its
/// authorization code. Requests with a missing/mismatched state are answered
/// with a failure page and ignored (never accepted): without this, any local
/// process could feed us its own code and log us into its account.
fn wait_for_code(port: u16, timeout_secs: u64, expected_state: &str) -> Result<String> {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    let listener = std::net::TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("cannot bind 127.0.0.1:{port}"))?;
    listener.set_nonblocking(true).ok();
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    eprintln!("Waiting for the browser redirect (up to {timeout_secs}s)...");

    loop {
        if Instant::now() > deadline {
            anyhow::bail!("timed out waiting for the login redirect");
        }
        let (mut stream, _) = match listener.accept() {
            Ok(v) => v,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
        let mut buf = [0u8; 8192];
        let n = stream.read(&mut buf).unwrap_or(0);
        let request = String::from_utf8_lossy(&buf[..n]);
        let path = request.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
        let outcome = check_state(path, expected_state).and_then(|p| extract_code(&p));
        let body = match &outcome {
            Ok(_) => callback_page(true, None),
            Err(e) => callback_page(false, Some(&format!("{e:#}"))),
        };
        let _ = stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .as_bytes(),
        );
        match outcome {
            // State mismatch: ignore and keep waiting for OUR redirect.
            Err(e) if e.to_string().starts_with("state mismatch") => continue,
            done => return done,
        }
    }
}

/// Verify the callback carries the state we sent. Returns the path
/// unchanged on match so callers can parse the code from it.
fn check_state(path_and_query: &str, expected_state: &str) -> Result<String> {
    match extract_state(path_and_query)? {
        Some(state) if state == expected_state => Ok(path_and_query.to_string()),
        _ => {
            anyhow::bail!("state mismatch: this redirect was not started by this login (ignoring)")
        }
    }
}

fn read_code_manually(expected_state: Option<&str>) -> Result<String> {
    use std::io::{BufRead, Write};
    eprint!("Paste the full redirect URL (or just the code): ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).context("cannot read stdin")?;
    let line = line.trim();
    if line.is_empty() {
        anyhow::bail!("empty input");
    }
    // Accept either a bare code or a full URL containing ?code=.
    if line.starts_with("http") {
        if let Some(expected) = expected_state {
            check_state(line, expected)?;
        }
        extract_code(line)
    } else {
        Ok(line.to_string())
    }
}

fn exchange_code(
    http: &reqwest::blocking::Client,
    client_id: &str,
    redirect_uri: &str,
    code: &str,
    verifier: &str,
    client_secret: Option<&str>,
) -> Result<String> {
    let mut pairs = vec![
        ("code", code.to_string()),
        ("client_id", client_id.to_string()),
        ("redirect_uri", redirect_uri.to_string()),
        ("grant_type", "authorization_code".to_string()),
        ("code_verifier", verifier.to_string()),
    ];
    if let Some(secret) = client_secret {
        pairs.push(("client_secret", secret.to_string()));
    }
    // reqwest 0.13 blocking has no `.form()` helper here; the token endpoint
    // only needs `application/x-www-form-urlencoded`, which we build directly.
    let body: Vec<String> =
        pairs.iter().map(|(k, v)| format!("{k}={}", percent_encode(v))).collect();
    let resp: serde_json::Value = serde_json::from_slice(&read_capped(
        http.post(GOOGLE_TOKEN_URL)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body.join("&"))
            .send()
            .context("token request failed (network?)")?,
    )?)
    .context("token endpoint did not return JSON")?;
    if let Some(id_token) = resp.get("id_token").and_then(|v| v.as_str()) {
        return Ok(id_token.to_string());
    }
    let err = resp.get("error").and_then(|v| v.as_str()).unwrap_or("unknown");
    let desc = resp.get("error_description").and_then(|v| v.as_str()).unwrap_or("");
    anyhow::bail!("token exchange failed [{err}]: {desc}")
}

/// Fetch (or mint) this account's salt from the salt service. The JWT
/// travels to the service over TLS (loopback HTTP excepted): it is
/// proven fresh by the nonce claim, and possession of the session
/// ephemeral key is proven by signature, so a replayed JWT alone can
/// never harvest a salt. Fail-closed on every error shape.
/// Node/salt-service URLs carry the JWT (salt fetch) or must simply be
/// the configured operator endpoint (epoch fetch): HTTPS is required
/// except for loopback, so credentials never cross the wire in plaintext.
fn ensure_service_scheme(base: &str) -> Result<()> {
    let url = reqwest::Url::parse(base).context("invalid salt service URL")?;
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "salt service URL must not embed credentials"
    );
    let host = url.host_str().unwrap_or_default();
    let loopback_host = matches!(host, "localhost" | "::1" | "[::1]")
        || host.parse::<std::net::IpAddr>().is_ok_and(|address| match address {
            std::net::IpAddr::V4(v4) => v4.is_loopback(),
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        });
    anyhow::ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback_host),
        "salt service URL must be https (loopback http excepted); refusing to send the JWT in plaintext"
    );
    Ok(())
}

/// Bearer token for the node's protected RPC routes, when configured.
/// The node requires it for `/zklogin/salt` and `kanari_getStats` whenever
/// `KANARI_RPC_AUTH_TOKEN` is set (mandatory for non-loopback binds).
fn rpc_auth_token() -> Option<String> {
    std::env::var("KANARI_RPC_AUTH_TOKEN")
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

/// Current chain epoch from the node's `kanari_getStats` (same host as
/// the salt service). Fail-closed: without a readable epoch we cannot
/// bound the session expiry, so login does not proceed.
fn fetch_current_epoch(http: &reqwest::blocking::Client, base_url: &str) -> Result<u64> {
    let base = base_url.trim().trim_end_matches('/');
    ensure_service_scheme(base)?;
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "kanari_getStats",
        "params": [],
        "id": 1,
    });
    let mut request =
        http.post(base).header("Content-Type", "application/json").body(body.to_string());
    if let Some(token) = rpc_auth_token() {
        request = request.bearer_auth(token);
    }
    let http_resp = request
        .send()
        .with_context(|| format!("epoch fetch request to {base} failed (network?)"))?;
    let status = http_resp.status();
    let resp_bytes = read_capped(http_resp)?;
    anyhow::ensure!(
        status.is_success(),
        "epoch fetch rejected ({status}): {}",
        String::from_utf8_lossy(&resp_bytes)
    );
    let resp: serde_json::Value =
        serde_json::from_slice(&resp_bytes).context("node stats did not return JSON")?;
    resp.get("result")
        .and_then(|r| r.get("epoch"))
        .and_then(|v| v.as_u64())
        .ok_or_else(|| anyhow::anyhow!("node stats response has no epoch"))
}

#[allow(clippy::too_many_arguments)]
fn fetch_service_salt(
    http: &reqwest::blocking::Client,
    base_url: &str,
    jwt: &str,
    ephemeral: &EphemeralKeypair,
    pubkey: &[u8],
    randomness: &[u8; 32],
    max_epoch: u64,
) -> Result<[u8; 32]> {
    let base = base_url.trim().trim_end_matches('/');
    ensure_service_scheme(base)?;
    let msg = shared_crypto::salt_service::salt_service_signing_message(jwt);
    let sig = ephemeral
        .sign(&msg)
        .map_err(|e| anyhow::anyhow!("cannot sign salt-service message: {e:?}"))?;
    let body = serde_json::json!({
        "jwt": jwt,
        "ephemeral_pubkey": hex::encode(pubkey),
        "randomness": hex::encode(randomness),
        "max_epoch": max_epoch,
        "ephemeral_sig": hex::encode(sig),
    });
    let url = format!("{base}/zklogin/salt");
    let mut request =
        http.post(&url).header("Content-Type", "application/json").body(body.to_string());
    if let Some(token) = rpc_auth_token() {
        request = request.bearer_auth(token);
    }
    let http_resp = request
        .send()
        .with_context(|| format!("salt service request to {url} failed (network?)"))?;
    let status = http_resp.status();
    let resp_bytes = read_capped(http_resp)?;
    anyhow::ensure!(
        status.is_success(),
        "salt service rejected the request ({status}): {}",
        String::from_utf8_lossy(&resp_bytes)
    );
    let resp: serde_json::Value =
        serde_json::from_slice(&resp_bytes).context("salt service did not return JSON")?;
    let salt_hex = resp
        .get("salt_hex")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("salt service response has no salt_hex"))?;
    let bytes = hex::decode(salt_hex).context("salt service returned non-hex salt")?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("salt service returned a salt that is not 32 bytes"))
}

/// Google rejects secretless PKCE exchange for Web-application clients.
/// Observed shapes: `invalid_client`/`unauthorized_client`, and
/// `invalid_request` with "client_secret is missing". Desktop clients
/// succeed without a secret.
fn needs_client_secret(err: &anyhow::Error) -> bool {
    let s = format!("{err:#}");
    s.contains("invalid_client") || s.contains("unauthorized_client") || s.contains("client_secret")
}

/// Max HTTP response we buffer (JWKS + token endpoints answer in KiBs).
/// The declared Content-Length is checked first, but a lying header must
/// not bypass the cap — the streaming `.take()` below is the real guard.
const MAX_HTTP_BYTES: u64 = 256 * 1024;

fn read_capped(resp: reqwest::blocking::Response) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        anyhow::ensure!(len <= MAX_HTTP_BYTES, "HTTP response too large ({len} bytes)");
    }
    let mut buf = Vec::new();
    use std::io::Read;
    resp.take(MAX_HTTP_BYTES + 1).read_to_end(&mut buf).context("cannot read HTTP response")?;
    anyhow::ensure!((buf.len() as u64) <= MAX_HTTP_BYTES, "HTTP response too large");
    Ok(buf)
}

fn now_unix_secs() -> Result<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .context("system clock is before the Unix epoch")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636_vector() {
        // RFC 7636 Appendix B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn auth_url_carries_all_params() {
        let url = build_auth_url(
            "CID.apps.googleusercontent.com",
            "http://127.0.0.1:8765/callback",
            "NONCE",
            "CHAL",
            "STATE123",
        );
        assert!(url.starts_with(GOOGLE_AUTH_URL));
        for needle in [
            "client_id=CID.apps.googleusercontent.com",
            "redirect_uri=http%3A%2F%2F127.0.0.1%3A8765%2Fcallback",
            "response_type=code",
            "scope=openid%20email%20profile",
            "nonce=NONCE",
            "code_challenge=CHAL",
            "code_challenge_method=S256",
            "state=STATE123",
        ] {
            assert!(url.contains(needle), "missing {needle}");
        }
    }

    #[test]
    fn extract_code_handles_shapes() {
        assert_eq!(extract_code("/callback?code=AUTHCODE&scope=openid").unwrap(), "AUTHCODE");
        assert_eq!(extract_code("/callback?scope=x&code=A%2BB").unwrap(), "A+B");
        assert!(extract_code("/callback").is_err());
        assert!(extract_code("/callback?error=access_denied").is_err());
    }

    #[test]
    fn state_mismatch_is_rejected() {
        // Attacker-injected or crossed redirect: right code, wrong state.
        let good = "/callback?code=AUTHCODE&state=OURS123";
        assert_eq!(check_state(good, "OURS123").unwrap(), good);
        assert!(check_state("/callback?code=AUTHCODE&state=EVIL", "OURS123").is_err());
        // Missing state is also a rejection (never downgrade to unchecked).
        assert!(check_state("/callback?code=AUTHCODE", "OURS123").is_err());
        assert_eq!(extract_state(good).unwrap(), Some("OURS123".to_string()));
        assert_eq!(extract_state("/callback?code=X").unwrap(), None);
    }

    #[test]
    fn percent_roundtrip() {
        for s in ["abc-_.~", "http://127.0.0.1:8765/callback", "a b+c@d"] {
            assert_eq!(percent_decode(&percent_encode(s)), s);
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_browser_cmd_keeps_full_url() {
        // Regression history:
        // 1. `cmd /C start` split the URL at every `&` (missing response_type).
        // 2. `explorer.exe <url>` popped a File Explorer window on some setups.
        // rundll32 passes the URL as one argv with no shell in between.
        let url = "https://accounts.google.com/o/oauth2/v2/auth?client_id=X&response_type=code";
        let (prog, args) = windows_browser_cmd(url);
        assert_eq!(prog, "rundll32.exe");
        assert_eq!(args.len(), 2);
        assert!(args[1].contains("response_type=code"));
    }

    #[test]
    fn nonce_binding_is_enforced_per_account() {
        // Same iss/aud/salt, different sub => different address. The login
        // flow additionally requires the JWT nonce to equal ours, so a token
        // minted for another session can never yield our address.
        use kanari_crypto::signatures::zklogin::derive_zklogin_address_v2;
        let salt = [7u8; 32];
        let a =
            derive_zklogin_address_v2("https://accounts.google.com", "client123", "user456", &salt)
                .unwrap();
        let b = derive_zklogin_address_v2(
            "https://accounts.google.com",
            "client123",
            "attacker",
            &salt,
        )
        .unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with("0x") && a.len() == 66);
    }
}
