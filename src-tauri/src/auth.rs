//! Sign-in with the tárhely's own OAuth server (authorization code + PKCE, loopback redirect).
//!
//! The owner approves the uploader in the browser with the owner password (and the second step,
//! if it is on); the app never sees the password. It asks for `files:upload` only: the token can
//! add files to the drive root and nothing else. The rotating refresh token lives in the Keychain
//! (macOS) or the Credential Manager (Windows); the short-lived access token only in memory.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

const CLIENT_NAME: &str = "vizitor drop";
const SCOPE: &str = "files:upload";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug)]
pub enum AuthError {
    /// Not signed in, or the server ended the connection (revoked on the Napló page, expired).
    SignedOut,
    /// No network or the server did not answer; try again later.
    Network,
    Other(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::SignedOut => write!(f, "Nincs bejelentkezve"),
            AuthError::Network => write!(f, "Nincs kapcsolat"),
            AuthError::Other(message) => write!(f, "{message}"),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Stored {
    api: String,
    client_id: String,
    token_endpoint: String,
    refresh_token: String,
}

struct Session {
    stored: Stored,
    access: Option<(String, Instant)>,
}

#[derive(Deserialize)]
struct Metadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: String,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    expires_in: Option<u64>,
    #[serde(default)]
    scope: Option<String>,
}

pub struct Auth {
    pub api: String,
    http: reqwest::Client,
    session: Mutex<Option<Session>>,
    data_dir: PathBuf,
}

fn random_b64(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buffer);
    URL_SAFE_NO_PAD.encode(buffer)
}

impl Auth {
    pub fn new(api: String, http: reqwest::Client, data_dir: PathBuf) -> Self {
        let stored = store::load(&data_dir).filter(|stored| stored.api == api);
        Auth {
            api,
            http,
            session: Mutex::new(stored.map(|stored| Session {
                stored,
                access: None,
            })),
            data_dir,
        }
    }

    pub fn signed_in(&self) -> bool {
        self.session
            .try_lock()
            .map(|session| session.is_some())
            .unwrap_or(true)
    }

    pub async fn logout(&self) {
        *self.session.lock().await = None;
        store::clear(&self.data_dir);
    }

    /// A valid access token; refreshes when it is about to expire or when `force` is set (after a 401).
    pub async fn token(&self, force: bool) -> Result<String, AuthError> {
        let mut guard = self.session.lock().await;
        let session = guard.as_mut().ok_or(AuthError::SignedOut)?;
        if !force {
            if let Some((token, until)) = &session.access {
                if Instant::now() + Duration::from_secs(60) < *until {
                    return Ok(token.clone());
                }
            }
        }
        // Refresh tokens rotate: the lock keeps this single-flight, so one is never used twice.
        let response = self
            .http
            .post(&session.stored.token_endpoint)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", session.stored.refresh_token.as_str()),
                ("client_id", session.stored.client_id.as_str()),
            ])
            .send()
            .await
            .map_err(|_| AuthError::Network)?;
        if response.status().is_server_error()
            || response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            return Err(AuthError::Network);
        }
        if !response.status().is_success() {
            *guard = None;
            store::clear(&self.data_dir);
            return Err(AuthError::SignedOut);
        }
        let tokens: TokenResponse = response.json().await.map_err(|_| AuthError::Network)?;
        // A connection made with an older tárhely may carry a wider permission: drop it.
        if tokens.scope.as_deref().is_some_and(|scope| scope != SCOPE) {
            *guard = None;
            store::clear(&self.data_dir);
            return Err(AuthError::SignedOut);
        }
        session.stored.refresh_token = tokens.refresh_token;
        session.access = Some((
            tokens.access_token.clone(),
            Instant::now() + Duration::from_secs(tokens.expires_in.unwrap_or(3600)),
        ));
        store::save(&self.data_dir, &session.stored);
        Ok(tokens.access_token)
    }

    /// The whole browser round trip. `open` shows the approval page in the default browser.
    pub async fn login(&self, open: impl Fn(&str)) -> Result<(), AuthError> {
        let net = |_: reqwest::Error| AuthError::Network;
        let metadata: Metadata = self
            .http
            .get(format!(
                "{}/.well-known/oauth-authorization-server",
                self.api
            ))
            .send()
            .await
            .map_err(net)?
            .error_for_status()
            .map_err(net)?
            .json()
            .await
            .map_err(net)?;

        // An older tárhely does not know the upload-only permission and would hand out a wider one.
        if !metadata.scopes_supported.iter().any(|scope| scope == SCOPE) {
            return Err(AuthError::Other(
                "A tárhely szervere még nem frissült".into(),
            ));
        }

        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|error| AuthError::Other(error.to_string()))?;
        let port = listener
            .local_addr()
            .map_err(|error| AuthError::Other(error.to_string()))?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");

        #[derive(Deserialize)]
        struct Registered {
            client_id: String,
        }
        let registered: Registered = self
            .http
            .post(&metadata.registration_endpoint)
            .json(
                &serde_json::json!({ "client_name": CLIENT_NAME, "redirect_uris": [redirect_uri] }),
            )
            .send()
            .await
            .map_err(net)?
            .error_for_status()
            .map_err(net)?
            .json()
            .await
            .map_err(net)?;

        let verifier = random_b64(32);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = random_b64(16);
        let mut url = url::Url::parse(&metadata.authorization_endpoint)
            .map_err(|error| AuthError::Other(error.to_string()))?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &registered.client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("scope", SCOPE);
        open(url.as_str());

        let code = tokio::time::timeout(
            LOGIN_TIMEOUT,
            wait_for_code(&listener, &state, &metadata.issuer),
        )
        .await
        .map_err(|_| AuthError::Other("Lejárt az idő".into()))??;

        let response = self
            .http
            .post(&metadata.token_endpoint)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("code_verifier", verifier.as_str()),
                ("client_id", registered.client_id.as_str()),
                ("redirect_uri", redirect_uri.as_str()),
            ])
            .send()
            .await
            .map_err(net)?;
        if !response.status().is_success() {
            return Err(AuthError::Other("A bejelentkezés nem sikerült".into()));
        }
        let tokens: TokenResponse = response.json().await.map_err(net)?;
        if tokens.scope.as_deref() != Some(SCOPE) {
            return Err(AuthError::Other(
                "A tárhely szervere még nem frissült".into(),
            ));
        }
        let stored = Stored {
            api: self.api.clone(),
            client_id: registered.client_id,
            token_endpoint: metadata.token_endpoint,
            refresh_token: tokens.refresh_token,
        };
        store::save(&self.data_dir, &stored);
        *self.session.lock().await = Some(Session {
            stored,
            access: Some((
                tokens.access_token,
                Instant::now() + Duration::from_secs(tokens.expires_in.unwrap_or(3600)),
            )),
        });
        Ok(())
    }
}

/// A tiny one-shot HTTP server on the loopback port: waits for /callback?code=…&state=….
async fn wait_for_code(
    listener: &TcpListener,
    state: &str,
    issuer: &str,
) -> Result<String, AuthError> {
    loop {
        let (mut socket, _) = listener
            .accept()
            .await
            .map_err(|error| AuthError::Other(error.to_string()))?;
        let mut buffer = vec![0u8; 8192];
        let mut read = 0;
        while read < buffer.len() {
            let n = socket.read(&mut buffer[read..]).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            read += n;
            if buffer[..read]
                .windows(4)
                .any(|window| window == b"\r\n\r\n")
            {
                break;
            }
        }
        let request = String::from_utf8_lossy(&buffer[..read]);
        let target = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        let Ok(url) = url::Url::parse(&format!("http://127.0.0.1{target}")) else {
            continue;
        };
        if url.path() != "/callback" {
            let _ = socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await;
            continue;
        }
        let param = |key: &str| {
            url.query_pairs()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.into_owned())
        };
        // Another tab or site cannot finish someone else's sign-in: the state must match.
        if param("state").as_deref() != Some(state) {
            respond(
                &mut socket,
                400,
                "Ez a link nem ehhez a bejelentkezéshez tartozik.",
            )
            .await;
            continue;
        }
        if let Some(iss) = param("iss") {
            if iss.trim_end_matches('/') != issuer.trim_end_matches('/') {
                respond(&mut socket, 400, "Ismeretlen kiszolgáló.").await;
                return Err(AuthError::Other("Ismeretlen kiszolgáló".into()));
            }
        }
        if let Some(code) = param("code") {
            respond(&mut socket, 200, "").await;
            return Ok(code);
        }
        respond(
            &mut socket,
            200,
            "Mégse: a feltöltő nem kapott hozzáférést.",
        )
        .await;
        return Err(AuthError::Other("Elutasítva".into()));
    }
}

async fn respond(socket: &mut tokio::net::TcpStream, status: u16, message: &str) {
    let (title, body) = if message.is_empty() {
        (
            "Kész",
            "Visszatérhetsz az asztalra, ezt a lapot bezárhatod.",
        )
    } else {
        ("Nem sikerült", message)
    };
    let mark = if message.is_empty() { "<i></i>" } else { "" };
    let html = format!(
        r#"<!doctype html><html lang="hu"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>vizitor drop</title><style>
html{{color-scheme:dark}}body{{margin:0;min-height:100vh;display:grid;place-items:center;background:#0c0e11;color:#f1f1ec;font:16px/1.5 -apple-system,'Segoe UI',sans-serif}}
main{{text-align:center;padding:24px}}p{{margin:0}}.b{{font:500 11px/1.5 ui-monospace,Menlo,monospace;letter-spacing:.15em;text-transform:uppercase;color:#92969b}}
h1{{margin:14px 0 6px;font-weight:400;font-size:34px;letter-spacing:-.05em}}.m{{color:#92969b;font-size:15px}}
i{{display:block;width:44px;height:44px;margin:0 auto 18px;border-radius:50%;background:#ff5c35;box-shadow:0 8px 30px #ff5c3540;animation:p .6s cubic-bezier(.3,1.7,.5,1)}}
@keyframes p{{from{{transform:scale(.3);opacity:0}}}}</style></head><body><main>{mark}<p class="b">vizitor drop</p><h1>{title}</h1><p class="m">{body}</p></main></body></html>"#
    );
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\ncache-control: no-store\r\nreferrer-policy: no-referrer\r\nconnection: close\r\n\r\n",
        html.len()
    );
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(html.as_bytes()).await;
    let _ = socket.shutdown().await;
}

/// Where the refresh token is kept.
mod store {
    use super::Stored;
    use std::path::Path;

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn entry() -> Option<keyring::Entry> {
        keyring::Entry::new("hu.vizitor.drop", "session").ok()
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub fn load(_dir: &Path) -> Option<Stored> {
        serde_json::from_str(&entry()?.get_password().ok()?).ok()
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub fn save(_dir: &Path, stored: &Stored) {
        if let (Some(entry), Ok(json)) = (entry(), serde_json::to_string(stored)) {
            let _ = entry.set_password(&json);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub fn clear(_dir: &Path) {
        if let Some(entry) = entry() {
            let _ = entry.delete_credential();
        }
    }

    // Elsewhere: a file only the user can read.
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    pub fn load(dir: &Path) -> Option<Stored> {
        serde_json::from_slice(&std::fs::read(dir.join("session.json")).ok()?).ok()
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    pub fn save(dir: &Path, stored: &Stored) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::create_dir_all(dir);
        if let (Ok(mut file), Ok(json)) = (
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(dir.join("session.json")),
            serde_json::to_vec(stored),
        ) {
            let _ = file.write_all(&json);
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    pub fn clear(dir: &Path) {
        let _ = std::fs::remove_file(dir.join("session.json"));
    }
}
