//! Google OAuth for desktop apps: loopback redirect plus PKCE (S256).
//!
//! Nothing here may log tokens, codes, the client secret, the email or the name.

use std::{future::Future, sync::Arc, time::Duration};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::{rngs::OsRng, RngCore};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Runtime};
use tauri_plugin_store::StoreExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinSet;

use super::commands::CalendarStatus;
use super::token_store::{KeychainStore, TokenStore, Tokens};

const AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const USERINFO_ENDPOINT: &str = "https://openidconnect.googleapis.com/v1/userinfo";
const CALENDAR_SCOPE: &str = "https://www.googleapis.com/auth/calendar.readonly";
const SCOPES: &str = "openid email profile https://www.googleapis.com/auth/calendar.readonly";

const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);
const STATUS_CHANGED_EVENT: &str = "calendar-status-changed";
const REFRESH_MARGIN_SECS: i64 = 60;

/// Serializes every read-modify-write of the stored tokens, so a refresh that is
/// in flight cannot bring back tokens that a disconnect just removed.
static TOKEN_LOCK: Mutex<()> = Mutex::const_new(());

/// The messages reach the user as they are: keep them friendly and free of data.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum OAuthError {
    #[error("Google Calendar no está configurado en esta versión de Meetily (faltan GOOGLE_CLIENT_ID y GOOGLE_CLIENT_SECRET al compilar).")]
    NotConfigured,
    #[error(
        "La respuesta de Google no corresponde a este intento de conexión. Inténtalo de nuevo."
    )]
    StateMismatch,
    #[error("No se autorizó el acceso a tu cuenta de Google.")]
    Denied,
    #[error(
        "Falta permiso para leer tu calendario. Vuelve a conectar y marca la casilla de Calendar."
    )]
    MissingScope,
    #[error("Google no devolvió el código de autorización. Inténtalo de nuevo.")]
    MissingCode,
    #[error("Se agotó el tiempo de espera para iniciar sesión en Google. Inténtalo de nuevo.")]
    Timeout,
    #[error("No se pudo comunicar con Google. Revisa tu conexión a internet.")]
    Network,
    #[error("Google rechazó el inicio de sesión. Inténtalo de nuevo.")]
    TokenExchange,
    #[error("El acceso a Google caducó o fue revocado. Vuelve a conectar tu cuenta.")]
    Revoked,
    #[error("No hay ninguna cuenta de Google conectada.")]
    NotConnected,
    #[error("No se pudo acceder al Llavero de macOS.")]
    Storage,
    #[error("No se pudo preparar el inicio de sesión en tu navegador.")]
    Browser,
}

/// Build-time OAuth client of type "Desktop app".
pub struct ClientCredentials {
    id: &'static str,
    secret: &'static str,
}

fn client_credentials() -> Result<ClientCredentials, OAuthError> {
    let non_empty = |v: Option<&'static str>| v.filter(|v| !v.is_empty());
    match (
        non_empty(option_env!("GOOGLE_CLIENT_ID")),
        non_empty(option_env!("GOOGLE_CLIENT_SECRET")),
    ) {
        (Some(id), Some(secret)) => Ok(ClientCredentials { id, secret }),
        _ => Err(OAuthError::NotConfigured),
    }
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn challenge_for(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Returns `(verifier, challenge)`.
pub fn pkce_pair() -> (String, String) {
    let verifier = random_token();
    let challenge = challenge_for(&verifier);
    (verifier, challenge)
}

pub fn auth_url(client_id: &str, redirect: &str, challenge: &str, state: &str) -> String {
    let mut url = url::Url::parse(AUTH_ENDPOINT).expect("constant URL is valid");
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect)
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPES)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    url.into()
}

/// Returns the authorization code carried by the redirect's query string.
pub fn parse_callback(query: &str, expected_state: &str) -> Result<String, OAuthError> {
    let (mut code, mut state, mut error) = (None, None, None);
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "code" => code = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            "error" => error = Some(value),
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Err(OAuthError::StateMismatch);
    }
    if error.is_some() {
        return Err(OAuthError::Denied);
    }
    code.filter(|c| !c.is_empty())
        .ok_or(OAuthError::MissingCode)
}

/// Seam so tests can make `accept()` fail.
trait Accept {
    async fn accept_stream(&mut self) -> std::io::Result<TcpStream>;
}

impl Accept for TcpListener {
    async fn accept_stream(&mut self) -> std::io::Result<TcpStream> {
        self.accept().await.map(|(stream, _)| stream)
    }
}

/// Waits for the one redirect that carries our `state`. Anything else (favicon,
/// browser preconnects, forged requests) is answered or dropped and ignored.
async fn wait_for_callback(
    mut listener: impl Accept,
    state: &str,
    timeout: Duration,
) -> Result<String, OAuthError> {
    let (tx, mut rx) = mpsc::channel(1);
    // Dropping the set aborts whatever connections are still open.
    let mut connections = JoinSet::new();
    let serve = async {
        loop {
            tokio::select! {
                accepted = listener.accept_stream() => {
                    match accepted {
                        Ok(stream) => {
                            connections.spawn(answer(stream, state.to_owned(), tx.clone()));
                        }
                        Err(e) => {
                            log::warn!("Sign-in listener could not accept a connection: {e}");
                            // Do not spin if the error persists.
                            tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                        }
                    }
                }
                Some(result) = rx.recv() => return result,
            }
        }
    };
    tokio::time::timeout(timeout, serve)
        .await
        .unwrap_or(Err(OAuthError::Timeout))
}

async fn answer(
    mut stream: TcpStream,
    state: String,
    result_tx: mpsc::Sender<Result<String, OAuthError>>,
) {
    let Ok(Some(target)) = tokio::time::timeout(REQUEST_TIMEOUT, read_target(&mut stream)).await
    else {
        return;
    };
    let result = target
        .strip_prefix("/?")
        .map(|query| parse_callback(query, &state))
        .filter(|r| matches!(r, Ok(_) | Err(OAuthError::Denied)));

    let (status, message) = match &result {
        Some(Ok(_)) => (
            "200 OK",
            "Ya puedes cerrar esta pestaña y volver a Meetily.",
        ),
        Some(Err(_)) => (
            "200 OK",
            "No se autorizó el acceso. Ya puedes cerrar esta pestaña.",
        ),
        None => ("404 Not Found", "Página no encontrada."),
    };
    let body = format!(
        "<!doctype html><html lang=\"es\"><meta charset=\"utf-8\"><title>Meetily</title>\
         <body style=\"font-family:system-ui;text-align:center;margin-top:4rem\"><p>{message}</p>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    // The code is valid even if the browser hangs up before reading the page.
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;

    if let Some(result) = result {
        let _ = result_tx.send(result).await;
    }
}

/// Reads the request headers and returns the target of a `GET`.
async fn read_target(stream: &mut TcpStream) -> Option<String> {
    let mut request = Vec::new();
    let mut chunk = [0u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 || request.len() > 16 * 1024 {
            return None;
        }
        request.extend_from_slice(&chunk[..n]);
    }
    let request = String::from_utf8_lossy(&request);
    let mut parts = request.lines().next()?.split_whitespace();
    (parts.next()? == "GET").then_some(())?;
    parts.next().map(str::to_owned)
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: i64,
    refresh_token: Option<String>,
    scope: Option<String>,
}

impl TokenResponse {
    fn into_tokens(self, now: i64, old_refresh: Option<&str>) -> Result<Tokens, OAuthError> {
        Ok(Tokens {
            access_token: self.access_token,
            refresh_token: self
                .refresh_token
                .or_else(|| old_refresh.map(str::to_owned))
                .ok_or(OAuthError::TokenExchange)?,
            expires_at: now + self.expires_in,
            email: None,
        })
    }
}

fn http_client() -> Result<reqwest::Client, OAuthError> {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|_| OAuthError::Network)
}

async fn request_token(
    http: &reqwest::Client,
    form: &[(&str, &str)],
) -> Result<TokenResponse, OAuthError> {
    #[derive(Deserialize)]
    struct TokenError {
        error: String,
    }

    let response = http
        .post(TOKEN_ENDPOINT)
        .form(form)
        .send()
        .await
        .map_err(|_| OAuthError::Network)?;
    let status = response.status();
    if status.is_success() {
        return response.json().await.map_err(|_| OAuthError::TokenExchange);
    }
    if status.is_server_error() {
        return Err(OAuthError::Network);
    }
    match response.json::<TokenError>().await {
        Ok(body) if body.error == "invalid_grant" => Err(OAuthError::Revoked),
        _ => Err(OAuthError::TokenExchange),
    }
}

/// Trades the authorization code for tokens.
pub async fn exchange_code(
    http: &reqwest::Client,
    client: &ClientCredentials,
    code: &str,
    verifier: &str,
    redirect: &str,
) -> Result<Tokens, OAuthError> {
    let response = request_token(
        http,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", client.id),
            ("client_secret", client.secret),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect),
        ],
    )
    .await
    .map_err(|e| match e {
        OAuthError::Revoked => OAuthError::TokenExchange,
        other => other,
    })?;
    // Google lets the user untick individual permissions on the consent screen.
    if let Some(scope) = &response.scope {
        if !scope.split_whitespace().any(|s| s == CALENDAR_SCOPE) {
            return Err(OAuthError::MissingScope);
        }
    }
    response.into_tokens(now(), None)
}

async fn refresh(old: Tokens) -> Result<Tokens, OAuthError> {
    let client = client_credentials()?;
    let response = request_token(
        &http_client()?,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", client.id),
            ("client_secret", client.secret),
            ("refresh_token", &old.refresh_token),
        ],
    )
    .await?;
    let mut tokens = response.into_tokens(now(), Some(&old.refresh_token))?;
    tokens.email = old.email;
    Ok(tokens)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Keychain calls can block (macOS may show a prompt): keep them off the runtime.
async fn with_store<T: Send + 'static>(
    store: &Arc<dyn TokenStore>,
    f: impl FnOnce(&dyn TokenStore) -> Result<T, OAuthError> + Send + 'static,
) -> Result<T, OAuthError> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || f(store.as_ref()))
        .await
        .map_err(|_| OAuthError::Storage)?
}

fn keychain() -> Arc<dyn TokenStore> {
    Arc::new(KeychainStore)
}

async fn access_token_with<F, Fut>(
    store: Arc<dyn TokenStore>,
    now: i64,
    rejected: Option<&str>,
    refresh: F,
) -> Result<String, OAuthError>
where
    F: FnOnce(Tokens) -> Fut,
    Fut: Future<Output = Result<Tokens, OAuthError>>,
{
    let _guard = TOKEN_LOCK.lock().await;
    let tokens = with_store(&store, |s| s.load())
        .await?
        .ok_or(OAuthError::NotConnected)?;
    let fresh_enough = tokens.expires_at - now >= REFRESH_MARGIN_SECS;
    if fresh_enough && rejected != Some(tokens.access_token.as_str()) {
        return Ok(tokens.access_token);
    }
    match refresh(tokens).await {
        Ok(fresh) => {
            let access_token = fresh.access_token.clone();
            with_store(&store, move |s| s.save(&fresh)).await?;
            Ok(access_token)
        }
        Err(OAuthError::Revoked) => {
            // The sign-in is dead even if the Keychain refuses to forget it.
            let _ = with_store(&store, |s| s.clear()).await;
            Err(OAuthError::Revoked)
        }
        Err(e) => Err(e),
    }
}

async fn access_token_notifying<F, Fut>(
    store: Arc<dyn TokenStore>,
    now: i64,
    rejected: Option<&str>,
    refresh: F,
    on_revoked: impl FnOnce(),
) -> Result<String, OAuthError>
where
    F: FnOnce(Tokens) -> Fut,
    Fut: Future<Output = Result<Tokens, OAuthError>>,
{
    let result = access_token_with(store, now, rejected, refresh).await;
    if result == Err(OAuthError::Revoked) {
        on_revoked();
    }
    result
}

/// A usable access token, refreshed when less than 60 s remain. Tells the UI
/// when the refresh reports that the sign-in was revoked.
pub async fn access_token<R: Runtime>(app: &AppHandle<R>) -> Result<String, OAuthError> {
    app_access_token(app, None).await
}

/// For when the API refused `rejected` although it still looked valid: refreshes,
/// unless someone else has already replaced it.
pub async fn refresh_access_token<R: Runtime>(
    app: &AppHandle<R>,
    rejected: &str,
) -> Result<String, OAuthError> {
    app_access_token(app, Some(rejected)).await
}

async fn app_access_token<R: Runtime>(
    app: &AppHandle<R>,
    rejected: Option<&str>,
) -> Result<String, OAuthError> {
    access_token_notifying(keychain(), now(), rejected, refresh, || {
        let status = CalendarStatus {
            connected: false,
            email: None,
        };
        if app.emit(STATUS_CHANGED_EVENT, status).is_err() {
            log::warn!("Could not report the calendar disconnection");
        }
    })
    .await
}

#[derive(Default, Deserialize)]
struct UserInfo {
    name: Option<String>,
    email: Option<String>,
}

/// Best effort: a failure here must not undo a successful sign-in.
async fn user_info(http: &reqwest::Client, access_token: &str) -> UserInfo {
    let request = http.get(USERINFO_ENDPOINT).bearer_auth(access_token);
    match request.send().await.and_then(|r| r.error_for_status()) {
        Ok(response) => response.json().await.unwrap_or_default(),
        Err(_) => UserInfo::default(),
    }
}

fn display_name_to_save(current: Option<&serde_json::Value>, name: Option<&str>) -> Option<String> {
    let has_current = current
        .and_then(|v| v.as_str())
        .is_some_and(|v| !v.trim().is_empty());
    let name = name?.trim();
    (!has_current && !name.is_empty()).then(|| name.to_owned())
}

/// Writes the account name where transcription reads it, unless the user has one.
fn save_display_name<R: Runtime>(app: &AppHandle<R>, name: Option<&str>) {
    let Ok(store) = app.store("preferences.json") else {
        log::warn!("Could not open preferences to set the display name");
        return;
    };
    if let Some(name) = display_name_to_save(store.get("user_display_name").as_ref(), name) {
        store.set("user_display_name", name);
        if store.save().is_err() {
            log::warn!("Could not save the display name preference");
        }
    }
}

/// Runs the whole browser sign-in and stores the tokens. Returns the account email.
pub async fn connect<R: Runtime>(app: &AppHandle<R>) -> Result<Option<String>, OAuthError> {
    let client = client_credentials()?;
    let http = http_client()?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| OAuthError::Browser)?;
    let port = listener
        .local_addr()
        .map_err(|_| OAuthError::Browser)?
        .port();
    let redirect = format!("http://127.0.0.1:{port}");
    let (verifier, challenge) = pkce_pair();
    let state = random_token();

    open::that_detached(auth_url(client.id, &redirect, &challenge, &state))
        .map_err(|_| OAuthError::Browser)?;
    let code = wait_for_callback(listener, &state, CALLBACK_TIMEOUT).await?;
    let mut tokens = exchange_code(&http, &client, &code, &verifier, &redirect).await?;

    let user = user_info(&http, &tokens.access_token).await;
    tokens.email = user.email;
    let email = tokens.email.clone();
    {
        let _guard = TOKEN_LOCK.lock().await;
        with_store(&keychain(), move |s| s.save(&tokens)).await?;
    }
    save_display_name(app, user.name.as_deref());
    Ok(email)
}

pub async fn disconnect() -> Result<(), OAuthError> {
    let _guard = TOKEN_LOCK.lock().await;
    with_store(&keychain(), |s| s.clear()).await
}

/// The stored sign-in, if any. An unreadable Keychain counts as signed out.
pub async fn stored_tokens() -> Option<Tokens> {
    with_store(&keychain(), |s| s.load()).await.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::token_store::MemoryStore;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    #[test]
    fn pkce_challenge_matches_rfc7636() {
        assert_eq!(
            challenge_for("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn pkce_pair_is_random_and_consistent() {
        let (verifier, challenge) = pkce_pair();
        assert!((43..=128).contains(&verifier.len()));
        assert_eq!(challenge, challenge_for(&verifier));
        assert_ne!(verifier, pkce_pair().0);
    }

    #[test]
    fn auth_url_has_required_params() {
        let url = url::Url::parse(&auth_url("cid", "http://127.0.0.1:5000", "chal", "st")).unwrap();
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(url.host_str(), Some("accounts.google.com"));
        for (key, value) in [
            ("client_id", "cid"),
            ("redirect_uri", "http://127.0.0.1:5000"),
            ("response_type", "code"),
            (
                "scope",
                "openid email profile https://www.googleapis.com/auth/calendar.readonly",
            ),
            ("code_challenge", "chal"),
            ("code_challenge_method", "S256"),
            ("state", "st"),
            ("access_type", "offline"),
            ("prompt", "consent"),
        ] {
            assert_eq!(q.get(key).map(String::as_str), Some(value), "{key}");
        }
    }

    #[test]
    fn callback_returns_code() {
        assert_eq!(
            parse_callback("state=st&code=4%2Fabc", "st"),
            Ok("4/abc".into())
        );
    }

    #[test]
    fn callback_rejects_wrong_state() {
        assert_eq!(
            parse_callback("state=other&code=abc", "st"),
            Err(OAuthError::StateMismatch)
        );
        assert_eq!(
            parse_callback("code=abc", "st"),
            Err(OAuthError::StateMismatch)
        );
    }

    #[test]
    fn callback_returns_error_param() {
        assert_eq!(
            parse_callback("error=access_denied&state=st", "st"),
            Err(OAuthError::Denied)
        );
    }

    async fn get(port: u16, target: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let request = format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    #[tokio::test]
    async fn listener_ignores_stray_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiting =
            tokio::spawn(
                async move { wait_for_callback(listener, "st", Duration::from_secs(5)).await },
            );

        // A browser preconnect that never sends anything must not block the rest.
        let _idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        assert!(get(port, "/favicon.ico").await.starts_with("HTTP/1.1 404"));
        assert!(get(port, "/?state=forged&code=x")
            .await
            .starts_with("HTTP/1.1 404"));
        let page = get(port, "/?state=st&code=real").await;
        assert!(page.starts_with("HTTP/1.1 200"));
        assert!(page.contains("Ya puedes cerrar esta pestaña"));
        assert_eq!(waiting.await.unwrap(), Ok("real".into()));
    }

    #[tokio::test]
    async fn listener_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        assert_eq!(
            wait_for_callback(listener, "st", Duration::from_millis(20)).await,
            Err(OAuthError::Timeout)
        );
    }

    struct FailsOnce(TcpListener, bool);

    impl Accept for FailsOnce {
        async fn accept_stream(&mut self) -> std::io::Result<TcpStream> {
            if !std::mem::replace(&mut self.1, true) {
                return Err(std::io::ErrorKind::ConnectionAborted.into());
            }
            self.0.accept_stream().await
        }
    }

    #[tokio::test]
    async fn listener_survives_an_accept_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiting = tokio::spawn(async move {
            wait_for_callback(FailsOnce(listener, false), "st", Duration::from_secs(5)).await
        });

        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        // The write or read may fail if the listener gave up, which the assert reports.
        let _ = stream
            .write_all(b"GET /?state=st&code=real HTTP/1.1\r\n\r\n")
            .await;
        assert_eq!(waiting.await.unwrap(), Ok("real".into()));
    }

    struct ClearFails(MemoryStore);

    impl TokenStore for ClearFails {
        fn save(&self, tokens: &Tokens) -> Result<(), OAuthError> {
            self.0.save(tokens)
        }

        fn load(&self) -> Result<Option<Tokens>, OAuthError> {
            self.0.load()
        }

        fn clear(&self) -> Result<(), OAuthError> {
            Err(OAuthError::Storage)
        }
    }

    #[tokio::test]
    async fn revocation_is_reported_even_if_clearing_fails() {
        let store = ClearFails(MemoryStore::default());
        store.save(&stored(0).load().unwrap().unwrap()).unwrap();
        let result = access_token_with(Arc::new(store), 1_000, None, |_| async {
            Err(OAuthError::Revoked)
        })
        .await;
        assert_eq!(result, Err(OAuthError::Revoked));
    }

    #[tokio::test]
    async fn only_revocation_notifies_disconnection() {
        for (error, expected) in [(OAuthError::Revoked, 1), (OAuthError::Network, 0)] {
            let mut notified = 0;
            let result = access_token_notifying(
                stored(0),
                1_000,
                None,
                |_| async move { Err(error) },
                || notified += 1,
            )
            .await;
            assert!(result.is_err());
            assert_eq!(notified, expected);
        }
    }

    fn stored(expires_at: i64) -> Arc<MemoryStore> {
        let store = Arc::new(MemoryStore::default());
        store
            .save(&Tokens {
                access_token: "old".into(),
                refresh_token: "refresh".into(),
                expires_at,
                email: None,
            })
            .unwrap();
        store
    }

    #[tokio::test]
    async fn access_token_is_reused_while_fresh() {
        let token = access_token_with(stored(1_060), 1_000, None, |_| async {
            panic!("must not refresh")
        })
        .await;
        assert_eq!(token, Ok("old".into()));
    }

    #[tokio::test]
    async fn a_rejected_token_is_refreshed_even_if_fresh() {
        let refresh = |old: Tokens| async move {
            Ok(Tokens {
                access_token: "new".into(),
                ..old
            })
        };
        let token = access_token_with(stored(9_000), 1_000, Some("old"), refresh).await;
        assert_eq!(token, Ok("new".into()));
        // Already replaced by someone else: nothing to do.
        let token = access_token_with(stored(9_000), 1_000, Some("older"), refresh).await;
        assert_eq!(token, Ok("old".into()));
    }

    #[tokio::test]
    async fn access_token_refreshes_within_60s_of_expiry() {
        let store = stored(1_059);
        let token = access_token_with(store.clone(), 1_000, None, |old| async move {
            Ok(Tokens {
                access_token: "new".into(),
                expires_at: 4_600,
                ..old
            })
        })
        .await;
        assert_eq!(token, Ok("new".into()));
        assert_eq!(store.load().unwrap().unwrap().access_token, "new");
    }

    #[tokio::test]
    async fn revoked_refresh_token_signs_out() {
        let store = stored(0);
        let result = access_token_with(store.clone(), 1_000, None, |_| async {
            Err(OAuthError::Revoked)
        })
        .await;
        assert_eq!(result, Err(OAuthError::Revoked));
        assert_eq!(store.load().unwrap(), None);
    }

    #[tokio::test]
    async fn network_failure_keeps_tokens() {
        let store = stored(0);
        let result = access_token_with(store.clone(), 1_000, None, |_| async {
            Err(OAuthError::Network)
        })
        .await;
        assert_eq!(result, Err(OAuthError::Network));
        assert!(store.load().unwrap().is_some());
    }

    #[tokio::test]
    async fn access_token_without_sign_in_fails() {
        let result = access_token_with(Arc::new(MemoryStore::default()), 0, None, |_| async {
            panic!("must not refresh")
        })
        .await;
        assert_eq!(result, Err(OAuthError::NotConnected));
    }

    #[test]
    fn token_response_keeps_old_refresh_token() {
        let response: TokenResponse =
            serde_json::from_str(r#"{"access_token":"a","expires_in":3600}"#).unwrap();
        let tokens = response.into_tokens(1_000, Some("kept")).unwrap();
        assert_eq!(tokens.refresh_token, "kept");
        assert_eq!(tokens.expires_at, 4_600);
    }

    #[test]
    fn display_name_is_only_set_when_empty() {
        use serde_json::json;
        let name = Some(" Ana Prueba ");
        assert_eq!(display_name_to_save(None, name), Some("Ana Prueba".into()));
        assert_eq!(
            display_name_to_save(Some(&json!("  ")), name),
            Some("Ana Prueba".into())
        );
        assert_eq!(display_name_to_save(Some(&json!("Otro")), name), None);
        assert_eq!(display_name_to_save(None, Some("  ")), None);
        assert_eq!(display_name_to_save(None, None), None);
    }
}
