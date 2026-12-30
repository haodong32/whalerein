//! Cloud native App sign-in over the Account Service's OIDC authorization-code flow.
//! Pending attempts only live in memory; active bearer secrets only persist in
//! the OS Keychain or Credential Manager.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::RngCore as _;
use reqwest::{Client, Response, StatusCode, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use whalerein_cloud_account::secrets::{KeyringSecretStore, SecretStore};

use crate::service::{CloudEnvironment, CA_ENV};

const MAX_ATTEMPT: Duration = Duration::from_secs(20 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE: usize = 64 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Account {
    bearer: String,
    revocation: String,
    session: Session,
}

impl Account {
    pub(crate) fn email(&self) -> &str {
        &self.session.account.email
    }

    pub(crate) fn workspace(&self) -> &str {
        &self.session.workspace.id
    }

    pub(crate) fn bearer(&self) -> &str {
        &self.bearer
    }

    pub(crate) fn changed(&self, other: &Self) -> bool {
        self.session.expires_at != other.session.expires_at || self.email() != other.email()
    }

    pub(crate) fn expired(&self) -> bool {
        self.session.expires_at <= now()
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Session {
    session_id: String,
    expires_at: u64,
    account: Identity,
    workspace: Workspace,
}

#[derive(Clone, Deserialize, Serialize)]
struct Identity {
    email: String,
    issuer: String,
    subject: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Workspace {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Prompt {
    authorization_url: Url,
    expires_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
    Keychain,
    Network,
    Protocol,
    Expired,
    Timeout,
    Denied,
}

impl Error {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Keychain => "The OS Keychain is unavailable. Unlock it and try again.",
            Self::Network => {
                "Could not reach WhaleRein Cloud. Check your connection and try again."
            }
            Self::Protocol => "Cloud sign-in is unavailable for this Hub version.",
            Self::Expired => "Your Cloud session expired. Sign in again.",
            Self::Denied => "Sign-in was cancelled. Try again when you are ready.",
            Self::Timeout => "Sign-in timed out. Try signing in again.",
        }
    }
}

pub(crate) struct AccountClient {
    http: Result<Client, Error>,
    environment: CloudEnvironment,
    api_origin: std::borrow::Cow<'static, str>,
    installation_id: String,
    secrets: std::sync::Arc<dyn SecretStore>,
}

impl AccountClient {
    pub(crate) fn new(environment: CloudEnvironment, installation_id: &str) -> Self {
        Self {
            http: Self::http_client(environment),
            environment,
            api_origin: environment.catalog().api_origin.into(),
            installation_id: installation_id.to_string(),
            secrets: std::sync::Arc::new(KeyringSecretStore::new(
                crate::build_info::keyring_service(),
            )),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_api_origin(mut self, origin: String) -> Self {
        self.api_origin = origin.into();
        self
    }

    /// Replace the OS keychain with a process-local store so sign-in paths can
    /// be exercised without touching the user's keychain.
    #[cfg(test)]
    pub(crate) fn with_secret_store(mut self, store: std::sync::Arc<dyn SecretStore>) -> Self {
        self.secrets = store;
        self
    }

    fn http_client(environment: CloudEnvironment) -> Result<Client, Error> {
        // The Hub enables reqwest's native-root support. A local CA override
        // below replaces those roots with the configured bundle.
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .use_rustls_tls();
        if environment == CloudEnvironment::Local {
            if let Some(path) = std::env::var_os(CA_ENV) {
                let pem = std::fs::read(path).map_err(|_| Error::Protocol)?;
                let roots =
                    reqwest::Certificate::from_pem_bundle(&pem).map_err(|_| Error::Protocol)?;
                if roots.is_empty() {
                    return Err(Error::Protocol);
                }
                builder = builder.tls_built_in_root_certs(false);
                for root in roots {
                    builder = builder.add_root_certificate(root);
                }
            }
        }
        builder.build().map_err(|_| Error::Network)
    }

    fn http(&self) -> Result<&Client, Error> {
        self.http.as_ref().map_err(|error| *error)
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}/api/v1/client/{path}", self.api_origin)
    }

    /// The account entry keeps its historic Keychain service and account key,
    /// so upgrading to the shared store reads the existing credential in place
    /// instead of logging the user out; there is no separate legacy entry to
    /// migrate.
    fn secret_store(&self) -> std::sync::Arc<dyn SecretStore> {
        std::sync::Arc::clone(&self.secrets)
    }

    fn secret_key(&self) -> String {
        format!(
            "account:{}:{}",
            self.environment.as_str(),
            self.installation_id
        )
    }

    pub(crate) fn load(&self) -> Result<Option<Account>, Error> {
        let bytes = match self.secret_store().load(&self.secret_key()) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(None),
            Err(_) => return Err(Error::Keychain),
        };
        let account: Account = serde_json::from_slice(&bytes).map_err(|_| Error::Keychain)?;
        self.verify_session(&account.session)?;
        Ok(Some(account))
    }

    pub(crate) fn save(&self, account: &Account) -> Result<(), Error> {
        let bytes = serde_json::to_vec(account).map_err(|_| Error::Keychain)?;
        self.secret_store()
            .save(&self.secret_key(), &bytes)
            .map_err(|_| Error::Keychain)
    }

    pub(crate) fn clear(&self) -> Result<(), Error> {
        self.secret_store()
            .delete(&self.secret_key())
            .map_err(|_| Error::Keychain)
    }

    pub(crate) async fn login(
        &self,
        present: impl FnOnce(String) -> Result<(), Error>,
    ) -> Result<Account, Error> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|_| Error::Network)?;
        let authority = listener
            .local_addr()
            .map_err(|_| Error::Network)?
            .to_string();
        let redirect = format!("http://{authority}/callback");
        let bearer = token();
        let revocation = token();
        let attempt = hex::encode(Sha256::digest(token().as_bytes()));
        let verifier = token();
        let request = serde_json::json!({
            "attemptId": attempt,
            "credentialDigest": digest(&bearer),
            "revocationDigest": digest(&revocation),
            "codeChallenge": digest(&verifier),
            "codeChallengeMethod": "S256",
            "redirectUri": redirect,
        });
        let prompt: Prompt = decode(
            self.http()?
                .post(self.endpoint("hub/attempts"))
                .json(&request)
                .send()
                .await
                .map_err(|_| Error::Network)?,
        )
        .await?;
        let issuer = Url::parse(self.environment.catalog().issuer).map_err(|_| Error::Protocol)?;
        let url = prompt.authorization_url;
        if !url.username().is_empty()
            || url.password().is_some()
            || url.origin() != issuer.origin()
            || url.fragment().is_some()
            || query_value(&url, "redirect_uri").as_deref() != Some(redirect.as_str())
        {
            return Err(Error::Protocol);
        }
        let state = query_value(&url, "state")
            .filter(|value| !value.is_empty())
            .ok_or(Error::Protocol)?;
        let max_wait =
            MAX_ATTEMPT.min(Duration::from_secs(prompt.expires_at.saturating_sub(now())));
        if max_wait.is_zero() {
            return Err(Error::Timeout);
        }
        present(url.into())?;
        let code = tokio::time::timeout(max_wait, callback(listener, &authority, &state))
            .await
            .map_err(|_| Error::Timeout)??;
        let session: Session = decode(
            self.http()?
                .post(self.endpoint("hub/exchange"))
                .json(&serde_json::json!({
                    "attemptId": attempt, "code": code, "state": state, "codeVerifier": verifier,
                }))
                .send()
                .await
                .map_err(|_| Error::Network)?,
        )
        .await?;
        self.verify_session(&session)?;
        Ok(Account {
            bearer,
            revocation,
            session,
        })
    }

    pub(crate) async fn revalidate(&self, account: &mut Account) -> Result<(), Error> {
        // Always confirm against `/me` even when the locally cached
        // `expires_at` has passed: Cloud may have extended the session via
        // sliding renewal while this client was offline or asleep.
        let session: Session = decode(
            self.http()?
                .get(self.endpoint("me"))
                .bearer_auth(account.bearer())
                .send()
                .await
                .map_err(|_| Error::Network)?,
        )
        .await?;
        self.verify_session(&session)?;
        if session.session_id != account.session.session_id
            || session.account.subject != account.session.account.subject
            || session.workspace.id != account.workspace()
        {
            return Err(Error::Protocol);
        }
        account.session = session;
        Ok(())
    }

    pub(crate) async fn revoke(&self, account: &Account) {
        let Ok(http) = self.http() else {
            return;
        };
        let _ = http
            .post(self.endpoint(&format!("sessions/{}/revoke", account.session.session_id)))
            .bearer_auth(&account.revocation)
            .timeout(Duration::from_secs(2))
            .send()
            .await;
    }

    fn verify_session(&self, session: &Session) -> Result<(), Error> {
        if session.expires_at <= now() {
            return Err(Error::Expired);
        }
        let id = &session.session_id;
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            || session.account.issuer != self.environment.catalog().issuer
            || session.account.subject.is_empty()
            || session.account.email.is_empty()
            || session.workspace.id.is_empty()
        {
            return Err(Error::Protocol);
        }
        Ok(())
    }
}

fn query_value(url: &Url, name: &str) -> Option<String> {
    let mut matches = url.query_pairs().filter(|(key, _)| key == name);
    let value = matches.next()?.1.into_owned();
    matches.next().is_none().then_some(value)
}

async fn callback(
    listener: tokio::net::TcpListener,
    authority: &str,
    state: &str,
) -> Result<String, Error> {
    use http_body_util::Full;
    use hyper::{
        body::{Bytes, Incoming},
        server::conn::http1,
        service::service_fn,
        Request, Response,
    };
    use hyper_util::rt::TokioIo;

    loop {
        let (stream, _) = listener.accept().await.map_err(|_| Error::Network)?;
        let received = std::sync::Mutex::new(None);
        let handler = service_fn(|request: Request<Incoming>| {
            let target = request.uri();
            let valid = request.method() == hyper::Method::GET
                && target.authority().is_none()
                && target.path() == "/callback"
                && request
                    .headers()
                    .get(hyper::header::HOST)
                    .and_then(|host| host.to_str().ok())
                    == Some(authority);
            let result = valid
                .then(|| Url::parse(&format!("http://{authority}{target}")).ok())
                .flatten()
                .filter(|url| query_value(url, "state").as_deref() == Some(state))
                .and_then(|url| {
                    if query_value(&url, "error").is_some() {
                        Some(Err(Error::Denied))
                    } else {
                        query_value(&url, "code")
                            .filter(|code| !code.is_empty() && code.len() <= 4096)
                            .map(Ok)
                    }
                });
            let (status, message) = match result {
                Some(Ok(_)) => (
                    200,
                    "Sign-in response received. Return to WhaleRein Hub to finish.",
                ),
                Some(Err(_)) => (
                    200,
                    "Sign-in was cancelled. You can try again in WhaleRein Hub.",
                ),
                None => (400, "This sign-in response is invalid."),
            };
            if result.is_some() {
                *received.lock().expect("callback lock poisoned") = result;
            }
            std::future::ready(Ok::<_, std::convert::Infallible>(
                Response::builder()
                    .status(status)
                    .header("content-type", "text/plain; charset=utf-8")
                    .header("cache-control", "no-store")
                    .header("referrer-policy", "no-referrer")
                    .body(Full::new(Bytes::from_static(message.as_bytes())))
                    .expect("valid callback response"),
            ))
        });
        let connection = http1::Builder::new()
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), handler);
        let _ = tokio::time::timeout(Duration::from_secs(3), connection).await;
        if let Some(result) = received.into_inner().expect("callback lock poisoned") {
            return result;
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn token() -> String {
    let mut bytes = [0; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn digest(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

async fn decode<T: DeserializeOwned>(mut response: Response) -> Result<T, Error> {
    match response.status() {
        StatusCode::UNAUTHORIZED => return Err(Error::Expired),
        StatusCode::GONE => return Err(Error::Timeout),
        status if status.is_server_error() => return Err(Error::Network),
        status if !status.is_success() => return Err(Error::Protocol),
        _ => (),
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Network)? {
        if bytes.len() + chunk.len() > MAX_RESPONSE {
            return Err(Error::Protocol);
        }
        bytes.extend(chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| Error::Protocol)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignInView {
    pub state: SignInState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SignInState {
    #[default]
    Idle,
    Waiting,
    SignedIn,
    Expired,
    Error,
}

impl SignInView {
    pub(crate) fn new(state: SignInState) -> Self {
        Self {
            state,
            ..Default::default()
        }
    }

    pub(crate) fn failure(state: SignInState, error: impl Into<String>) -> Self {
        Self {
            state,
            error: Some(error.into()),
            ..Default::default()
        }
    }
}

/// Production-shaped account fixture for tests outside this module.
#[cfg(test)]
pub(crate) fn test_account(email: &str) -> Account {
    serde_json::from_value(serde_json::json!({
        "bearer": "test-bearer",
        "revocation": "test-revocation",
        "session": {
            "sessionId": "session-test",
            "expiresAt": now() + 3600,
            "account": {
                "email": email,
                "subject": "subject-test",
                "issuer": CloudEnvironment::Production.catalog().issuer,
            },
            "workspace": {"id": "workspace-test"},
        },
    }))
    .expect("account fixture")
}

/// Expired session fixture used to drive recovery paths without the network.
#[cfg(test)]
pub(crate) fn expired_test_account(email: &str) -> Account {
    let mut value = serde_json::to_value(test_account(email)).expect("account fixture");
    value["session"]["expiresAt"] = serde_json::json!(1);
    serde_json::from_value(value).expect("expired account fixture")
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;

    use super::*;

    async fn answer(listener: &TcpListener, status: &str, reply: Value) -> (String, Value) {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = BufReader::new(&mut stream);
        let mut headers = String::new();
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert_ne!(request.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(content_length) = line.strip_prefix("content-length: ") {
                length = content_length.trim().parse().unwrap();
            }
            headers.push_str(&line);
        }
        let mut payload = vec![0; length];
        request.read_exact(&mut payload).await.unwrap();
        let reply = reply.to_string();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let payload = serde_json::from_slice(&payload).unwrap_or(Value::Null);
        (headers, payload)
    }

    #[tokio::test]
    async fn native_session_opens_browser_prompt_and_revalidates_bound_account() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = AccountClient::new(CloudEnvironment::Production, "host-test");
        client.api_origin = format!("http://{}", server.local_addr().unwrap()).into();
        let server = tokio::spawn(async move {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut request = BufReader::new(&mut stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(request.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.strip_prefix("content-length: ") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut payload = vec![0; length];
            request.read_exact(&mut payload).await.unwrap();
            let digests: Value = serde_json::from_slice(&payload).unwrap();
            let mut browser = Url::parse("https://login.whalerein.com/oidc/auth").unwrap();
            browser
                .query_pairs_mut()
                .append_pair("redirect_uri", digests["redirectUri"].as_str().unwrap())
                .append_pair("state", "test-state");
            let response = json!({"authorizationUrl":browser,"expiresAt":now()+30}).to_string();
            stream.write_all(format!("HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",response.len()).as_bytes()).await.unwrap();
            drop(stream);
            let session = json!({
                "sessionId": "session-test", "expiresAt": now() + 120,
                "account": {"email": "account@example.test", "subject": "subject-test",
                            "issuer": "https://login.whalerein.com/oidc"},
                "workspace": {"id": "workspace-test"},
            });
            let (exchange, grant) = answer(&server, "200 OK", session.clone()).await;
            assert!(exchange.starts_with("POST /api/v1/client/hub/exchange "));
            assert_eq!(grant["code"], "test-code");
            assert_eq!(grant["state"], "test-state");
            let (profile, _) = answer(&server, "200 OK", session).await;
            assert!(profile.starts_with("GET /api/v1/client/me "));
            let (expired, _) = answer(&server, "401 Unauthorized", json!({})).await;
            assert!(expired.starts_with("GET /api/v1/client/me "));
            (digests, grant, profile)
        });

        let mut account = client
            .login(|url| {
                let url = Url::parse(&url).unwrap();
                let redirect = query_value(&url, "redirect_uri").unwrap();
                tokio::spawn(async move {
                    let invalid = reqwest::get(format!("{redirect}?code=test-code&state=wrong"))
                        .await
                        .unwrap();
                    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
                    let response =
                        reqwest::get(format!("{redirect}?code=test-code&state=test-state"))
                            .await
                            .unwrap();
                    assert_eq!(response.status(), StatusCode::OK);
                });
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(account.email(), "account@example.test");
        assert_eq!(account.workspace(), "workspace-test");
        client.revalidate(&mut account).await.unwrap();
        assert_eq!(client.revalidate(&mut account).await, Err(Error::Expired));

        let (digests, grant, profile) = server.await.unwrap();
        assert_eq!(digests["credentialDigest"], digest(account.bearer()));
        assert_eq!(digests["revocationDigest"], digest(&account.revocation));
        assert!(!digests.to_string().contains(account.bearer()));
        assert_eq!(digests["attemptId"], grant["attemptId"]);
        assert_eq!(
            digests["codeChallenge"],
            digest(grant["codeVerifier"].as_str().unwrap())
        );
        assert!(profile.contains(&format!("authorization: Bearer {}\r\n", account.bearer())));
    }

    #[tokio::test]
    async fn revalidate_recovers_locally_expired_account_when_server_extends_session() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = AccountClient::new(CloudEnvironment::Production, "host-test");
        client.api_origin = format!("http://{}", server.local_addr().unwrap()).into();
        let extended_expiry = now() + 3600;
        let server = tokio::spawn(async move {
            let extended = json!({
                "sessionId": "session-test",
                "expiresAt": extended_expiry,
                "account": {
                    "email": "owner@example.test",
                    "subject": "subject-test",
                    "issuer": "https://login.whalerein.com/oidc"
                },
                "workspace": {"id": "workspace-test"},
            });
            let (req1, _) = answer(&server, "200 OK", extended).await;
            assert!(req1.starts_with("GET /api/v1/client/me "));
            let (req2, _) = answer(&server, "401 Unauthorized", json!({})).await;
            assert!(req2.starts_with("GET /api/v1/client/me "));
        });

        let mut account = expired_test_account("owner@example.test");
        assert!(account.expired());
        client.revalidate(&mut account).await.unwrap();
        assert!(!account.expired());
        assert_eq!(account.session.expires_at, extended_expiry);

        // Make it locally expired again and verify 401 still reports Expired.
        account.session.expires_at = 1;
        assert_eq!(client.revalidate(&mut account).await, Err(Error::Expired));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn declines_untrusted_browser_url_before_presenting_prompt() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = AccountClient::new(CloudEnvironment::Production, "host-test");
        client.api_origin = format!("http://{}", server.local_addr().unwrap()).into();
        let fixture = tokio::spawn(async move {
            answer(
                &server,
                "200 OK",
                json!({
                    "authorizationUrl": "https://unexpected.example.test/oidc/auth",
                    "expiresAt": now() + 30,
                }),
            )
            .await
        });
        assert!(matches!(
            client.login(|_| panic!("browser must not be opened")).await,
            Err(Error::Protocol)
        ));
        fixture.await.unwrap();
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::tests_support::*;
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn errors_carry_display_safe_user_messages() {
        for (error, expected) in [
            (
                Error::Keychain,
                "The OS Keychain is unavailable. Unlock it and try again.",
            ),
            (
                Error::Network,
                "Could not reach WhaleRein Cloud. Check your connection and try again.",
            ),
            (
                Error::Protocol,
                "Cloud sign-in is unavailable for this Hub version.",
            ),
            (Error::Expired, "Your Cloud session expired. Sign in again."),
            (
                Error::Denied,
                "Sign-in was cancelled. Try again when you are ready.",
            ),
            (Error::Timeout, "Sign-in timed out. Try signing in again."),
        ] {
            assert_eq!(error.message(), expected);
        }
    }

    #[test]
    fn accounts_report_accessors_changes_and_expiry() {
        let account = test_account("owner@example.test");
        assert_eq!(account.email(), "owner@example.test");
        assert_eq!(account.workspace(), "workspace-test");
        assert_eq!(account.bearer(), "test-bearer");
        assert!(!account.expired());
        assert!(!account.changed(&test_account("owner@example.test")));
        assert!(account.changed(&test_account("other@example.test")));

        let mut later: Account = serde_json::from_value(serde_json::json!({
            "bearer": "test-bearer",
            "revocation": "test-revocation",
            "session": {
                "sessionId": "session-test",
                "expiresAt": 1,
                "account": {
                    "email": "owner@example.test",
                    "subject": "subject-test",
                    "issuer": CloudEnvironment::Production.catalog().issuer,
                },
                "workspace": {"id": "workspace-test"},
            },
        }))
        .unwrap();
        assert!(later.expired());
        assert!(account.changed(&later));
        later.session.expires_at = now() + 3600;
        assert!(!later.expired());
        assert!(!account.changed(&later));
    }

    #[test]
    fn session_verification_rejects_every_untrusted_field() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = AccountClient::new(CloudEnvironment::Production, "host-test");
        let valid = session_value();
        let session =
            |value: serde_json::Value| -> Session { serde_json::from_value(value).unwrap() };
        assert!(client.verify_session(&session(valid.clone())).is_ok());

        let mut expired = valid.clone();
        expired["expiresAt"] = serde_json::json!(1);
        assert_eq!(
            client.verify_session(&session(expired)).unwrap_err(),
            Error::Expired
        );
        let mut cases = Vec::new();
        for id in ["", &"x".repeat(129), "bad/id"] {
            let mut value = valid.clone();
            value["sessionId"] = serde_json::json!(id);
            cases.push(value);
        }
        let mut issuer = valid.clone();
        issuer["account"]["issuer"] = serde_json::json!("https://other.example.test/oidc");
        cases.push(issuer);
        let mut subject = valid.clone();
        subject["account"]["subject"] = serde_json::json!("");
        cases.push(subject);
        let mut email = valid.clone();
        email["account"]["email"] = serde_json::json!("");
        cases.push(email);
        let mut workspace = valid.clone();
        workspace["workspace"]["id"] = serde_json::json!("");
        cases.push(workspace);
        for value in cases {
            assert_eq!(
                client.verify_session(&session(value)).unwrap_err(),
                Error::Protocol
            );
        }
    }

    #[test]
    fn query_values_require_exactly_one_occurrence() {
        let url = Url::parse("https://example.test/?a=1&b=2").unwrap();
        assert_eq!(query_value(&url, "a").as_deref(), Some("1"));
        assert_eq!(query_value(&url, "missing"), None);
        let duplicated = Url::parse("https://example.test/?a=1&a=2").unwrap();
        assert_eq!(query_value(&duplicated, "a"), None);
    }

    #[tokio::test]
    async fn decode_maps_every_http_status_to_a_safe_error() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        assert_eq!(
            decode::<serde_json::Value>(response("401 Unauthorized", "{}").await).await,
            Err(Error::Expired)
        );
        assert_eq!(
            decode::<serde_json::Value>(response("410 Gone", "{}").await).await,
            Err(Error::Timeout)
        );
        assert_eq!(
            decode::<serde_json::Value>(response("503 Service Unavailable", "{}").await).await,
            Err(Error::Network)
        );
        assert_eq!(
            decode::<serde_json::Value>(response("400 Bad Request", "{}").await).await,
            Err(Error::Protocol)
        );
        assert_eq!(
            decode::<serde_json::Value>(response("200 OK", "not json").await).await,
            Err(Error::Protocol)
        );
        let oversized = format!("{{\"value\":\"{}\"}}", "x".repeat(MAX_RESPONSE));
        assert_eq!(
            decode::<serde_json::Value>(response("200 OK", &oversized).await).await,
            Err(Error::Protocol)
        );
        let value: serde_json::Value = decode(response("200 OK", "{\"ok\":true}").await)
            .await
            .unwrap();
        assert_eq!(value, serde_json::json!({"ok": true}));
    }

    #[tokio::test]
    async fn loopback_callback_ignores_invalid_responses_and_returns_the_code() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let authority = listener.local_addr().unwrap().to_string();
        let state = "expected-state";
        let task_authority = authority.clone();
        let task = tokio::spawn(async move { callback(listener, &task_authority, state).await });

        for request in [
            format!(
                "POST /callback?code=c&state={state} HTTP/1.1\r\nHost: {authority}\r\nContent-Length: 0\r\n\r\n"
            ),
            format!("GET /other?code=c&state={state} HTTP/1.1\r\nHost: {authority}\r\n\r\n"),
            format!("GET /callback?code=c&state={state} HTTP/1.1\r\nHost: wrong.example\r\n\r\n"),
            format!("GET /callback?code=c&state=wrong HTTP/1.1\r\nHost: {authority}\r\n\r\n"),
        ] {
            assert_eq!(raw_request(&authority, &request).await, 400, "{request}");
        }
        let denied = format!(
            "GET /callback?error=access_denied&state={state} HTTP/1.1\r\nHost: {authority}\r\n\r\n"
        );
        assert_eq!(raw_request(&authority, &denied).await, 200);
        assert_eq!(task.await.unwrap(), Err(Error::Denied));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let authority = listener.local_addr().unwrap().to_string();
        let task_authority = authority.clone();
        let task =
            tokio::spawn(
                async move { callback(listener, &task_authority, "expected-state").await },
            );
        let accepted = format!(
            "GET /callback?code=authorization-code&state=expected-state HTTP/1.1\r\nHost: {authority}\r\n\r\n"
        );
        assert_eq!(raw_request(&authority, &accepted).await, 200);
        assert_eq!(task.await.unwrap(), Ok("authorization-code".to_string()));
    }

    async fn read_json_request(stream: &mut tokio::net::TcpStream) -> serde_json::Value {
        use tokio::io::AsyncBufReadExt as _;

        let mut reader = tokio::io::BufReader::new(stream);
        let mut length = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                break;
            }
            if let Some(value) = line.strip_prefix("content-length: ") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut payload = vec![0; length];
        tokio::io::AsyncReadExt::read_exact(&mut reader, &mut payload)
            .await
            .unwrap();
        serde_json::from_slice(&payload).unwrap()
    }

    async fn write_reply(stream: &mut tokio::net::TcpStream, status: &str, body: &str) {
        tokio::io::AsyncWriteExt::write_all(
            stream,
            format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    }

    /// A loopback Account Service that answers one attempt request with a
    /// signed-in prompt whose expiry the caller controls.
    async fn prompt_fixture(expires_at: u64) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_json_request(&mut stream).await;
            let mut browser = Url::parse("https://login.whalerein.com/oidc/auth").unwrap();
            browser
                .query_pairs_mut()
                .append_pair("redirect_uri", request["redirectUri"].as_str().unwrap())
                .append_pair("state", "state-1");
            let response =
                serde_json::json!({"authorizationUrl": browser, "expiresAt": expires_at})
                    .to_string();
            write_reply(&mut stream, "200 OK", &response).await;
        });
        (format!("http://{address}"), task)
    }

    /// A loopback Account Service that prompts, then answers the token exchange
    /// with a fixed status.
    async fn exchange_fixture(status: &'static str) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_json_request(&mut stream).await;
            let mut browser = Url::parse("https://login.whalerein.com/oidc/auth").unwrap();
            browser
                .query_pairs_mut()
                .append_pair("redirect_uri", request["redirectUri"].as_str().unwrap())
                .append_pair("state", "state-1");
            let prompt = serde_json::json!({"authorizationUrl": browser, "expiresAt": now() + 60})
                .to_string();
            write_reply(&mut stream, "200 OK", &prompt).await;

            let (mut exchange, _) = listener.accept().await.unwrap();
            let _ = read_json_request(&mut exchange).await;
            write_reply(&mut exchange, status, "{}").await;
        });
        (format!("http://{address}"), task)
    }

    #[tokio::test]
    async fn login_times_out_when_the_prompt_is_already_expired() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let (origin, fixture) = prompt_fixture(1).await;
        let mut client = AccountClient::new(CloudEnvironment::Production, "host-test");
        client.api_origin = origin.into();
        assert_eq!(
            client
                .login(|_| panic!("an expired prompt must not open a browser"))
                .await
                .err(),
            Some(Error::Timeout)
        );
        fixture.await.unwrap();
    }

    #[tokio::test]
    async fn login_reports_an_unreachable_account_service() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let mut client = AccountClient::new(CloudEnvironment::Production, "host-test");
        client.api_origin = "http://127.0.0.1:1".into();
        assert_eq!(
            client
                .login(|_| panic!("no prompt without a service"))
                .await
                .err(),
            Some(Error::Network)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_account_credentials_round_trip_through_the_os_keychain() {
        if std::env::var_os("WHALEREIN_KEYCHAIN_TESTS").is_none() {
            eprintln!(
                "keychain test skipped: set WHALEREIN_KEYCHAIN_TESTS=1 in an unlocked session"
            );
            return;
        }
        let _keychain = crate::test_support::keychain_lock();
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let installation = format!("host-keychain-test-{}", std::process::id());
        let client = AccountClient::new(CloudEnvironment::Production, &installation);
        // Start from a clean entry so the test is repeatable.
        client.clear().expect("clear");
        assert!(client.load().expect("load").is_none());

        let account = test_account("keychain@example.test");
        client.save(&account).expect("save");
        let loaded = client.load().expect("load").expect("stored account");
        assert_eq!(loaded.email(), "keychain@example.test");
        assert_eq!(loaded.workspace(), "workspace-test");
        assert_eq!(loaded.bearer(), account.bearer());

        client.clear().expect("clear");
        assert!(client.load().expect("load after clear").is_none());
        // Deleting an absent entry is idempotent.
        client.clear().expect("clear again");
    }

    #[tokio::test]
    async fn login_surfaces_a_broken_local_ca_before_any_request() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        {
            let _guard = crate::test_support::env_lock();
            std::env::set_var(CA_ENV, std::env::temp_dir().join("missing-auth-ca.pem"));
        }
        let client = AccountClient::new(CloudEnvironment::Local, "host-test");
        assert_eq!(
            client
                .login(|_| panic!("no prompt without a usable CA"))
                .await
                .err(),
            Some(Error::Protocol)
        );
        std::env::remove_var(CA_ENV);
    }

    #[tokio::test]
    async fn login_propagates_a_denied_callback_and_a_failed_presentation() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let (origin, fixture) = prompt_fixture(now() + 60).await;
        let mut client = AccountClient::new(CloudEnvironment::Production, "host-test");
        client.api_origin = origin.into();
        let error = client
            .login(|url| {
                let redirect = query_value(&Url::parse(&url).unwrap(), "redirect_uri").unwrap();
                tokio::spawn(async move {
                    let _ =
                        reqwest::get(format!("{redirect}?error=access_denied&state=state-1")).await;
                });
                Ok(())
            })
            .await
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error, Error::Denied);
        fixture.await.unwrap();

        let (origin, fixture) = prompt_fixture(now() + 60).await;
        let mut client = AccountClient::new(CloudEnvironment::Production, "host-test");
        client.api_origin = origin.into();
        let error = client
            .login(|_| Err(Error::Denied))
            .await
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error, Error::Denied);
        fixture.await.unwrap();
    }

    #[tokio::test]
    async fn login_maps_a_refused_exchange_to_an_expired_session() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let (origin, fixture) = exchange_fixture("401 Unauthorized").await;
        let mut client = AccountClient::new(CloudEnvironment::Production, "host-test");
        client.api_origin = origin.into();
        let error = client
            .login(|url| {
                let redirect = query_value(&Url::parse(&url).unwrap(), "redirect_uri").unwrap();
                tokio::spawn(async move {
                    let _ = reqwest::get(format!("{redirect}?code=test-code&state=state-1")).await;
                });
                Ok(())
            })
            .await
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error, Error::Expired);
        fixture.await.unwrap();
    }

    #[tokio::test]
    async fn a_truncated_token_response_is_a_network_error() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer).await;
            tokio::io::AsyncWriteExt::write_all(
                &mut stream,
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 4096\r\nconnection: close\r\n\r\n{}",
            )
            .await
            .unwrap();
        });
        let response = reqwest::get(format!("http://{address}/")).await.unwrap();
        assert_eq!(
            decode::<serde_json::Value>(response).await.unwrap_err(),
            Error::Network
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn corrupt_keychain_entries_are_keychain_errors() {
        if std::env::var_os("WHALEREIN_KEYCHAIN_TESTS").is_none() {
            eprintln!(
                "keychain test skipped: set WHALEREIN_KEYCHAIN_TESTS=1 in an unlocked session"
            );
            return;
        }
        let _keychain = crate::test_support::keychain_lock();
        // Building an AccountClient constructs the HTTP stack, which requires
        // a process-wide rustls provider even though this test never issues a
        // request.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let installation = format!("host-corrupt-entry-{}", std::process::id());
        let store = whalerein_cloud_account::secrets::KeyringSecretStore::new(
            crate::build_info::keyring_service(),
        );
        let key = format!("account:production:{installation}");
        store.save(&key, b"not-json").unwrap();
        let client = AccountClient::new(CloudEnvironment::Production, &installation);
        assert_eq!(client.load().err(), Some(Error::Keychain));
        whalerein_cloud_account::secrets::SecretStore::delete(&store, &key).unwrap();
    }

    #[tokio::test]
    async fn local_ca_configuration_is_validated_before_it_is_used() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let _guard = crate::test_support::env_lock();
        let client = AccountClient::new(CloudEnvironment::Production, "host-test");
        assert!(client.http.is_ok());

        let missing = std::env::temp_dir().join("whalerein-missing-ca-auth.pem");
        let _ = std::fs::remove_file(&missing);
        std::env::set_var(CA_ENV, &missing);
        assert_eq!(
            AccountClient::http_client(CloudEnvironment::Local).err(),
            Some(Error::Protocol)
        );
        let empty = tempfile::NamedTempFile::new().unwrap();
        std::env::set_var(CA_ENV, empty.path());
        assert_eq!(
            AccountClient::http_client(CloudEnvironment::Local).err(),
            Some(Error::Protocol)
        );
        std::env::remove_var(CA_ENV);
        assert!(AccountClient::http_client(CloudEnvironment::Local).is_ok());
        assert_eq!(
            AccountClient::new(CloudEnvironment::Local, "host").endpoint("hub/attempts"),
            "https://app.local.whalerein.com/api/v1/client/hub/attempts"
        );
    }

    #[test]
    fn sign_in_views_serialize_without_empty_optional_fields() {
        assert_eq!(
            serde_json::to_value(SignInView::new(SignInState::Waiting)).unwrap(),
            serde_json::json!({"state": "waiting"})
        );
        assert_eq!(
            serde_json::to_value(SignInView::failure(SignInState::Error, "nope")).unwrap(),
            serde_json::json!({"state": "error", "error": "nope"})
        );
        assert_eq!(SignInState::default(), SignInState::Idle);
    }
}

#[cfg(test)]
mod tests_support {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpStream;

    pub(super) fn session_value() -> serde_json::Value {
        serde_json::json!({
            "sessionId": "session-test",
            "expiresAt": now() + 3600,
            "account": {
                "email": "owner@example.test",
                "subject": "subject-test",
                "issuer": CloudEnvironment::Production.catalog().issuer,
            },
            "workspace": {"id": "workspace-test"},
        })
    }

    /// One HTTP response from a throwaway loopback server.
    pub(super) async fn response(status: &str, body: &str) -> Response {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let status = status.to_string();
        let body = body.to_string();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer).await;
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
            let _ = stream.shutdown().await;
        });
        reqwest::get(format!("http://{address}/")).await.unwrap()
    }

    /// Send one raw request and return the response status code.
    ///
    /// The status line is enough for these assertions, and reading only up to
    /// it keeps the client from racing the server's connection teardown.
    pub(super) async fn raw_request(authority: &str, request: &str) -> u16 {
        let mut stream = TcpStream::connect(authority).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = Vec::new();
        let mut buffer = [0u8; 256];
        loop {
            let read = stream.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            reply.extend_from_slice(&buffer[..read]);
            if reply.windows(2).any(|window| window == b"\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&reply)
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn revoking_a_session_posts_the_revocation_bearer() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = tokio::io::BufReader::new(&mut stream);
            let mut headers = String::new();
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                headers.push_str(&line);
            }
            stream
                .write_all(
                    b"HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            headers
        });
        let client = AccountClient::new(CloudEnvironment::Production, "revoke-installation")
            .with_api_origin(origin);
        client.revoke(&test_account("revoke@example.test")).await;
        let headers = server.await.unwrap();
        assert!(
            headers.starts_with("POST /api/v1/client/sessions/session-test/revoke "),
            "{headers}"
        );
        assert!(headers
            .to_ascii_lowercase()
            .contains("authorization: bearer test-revocation"));
    }

    #[test]
    fn accounts_round_trip_through_the_secret_store() {
        use whalerein_cloud_account::secrets::{MemorySecretStore, SecretStore};

        let store = std::sync::Arc::new(MemorySecretStore::new());
        let client = AccountClient::new(CloudEnvironment::Production, "store-installation")
            .with_secret_store(store.clone());
        assert_eq!(client.load().err(), None);
        assert!(client.load().unwrap().is_none());

        let account = test_account("store@example.test");
        client.save(&account).unwrap();
        let loaded = client.load().unwrap().expect("stored account");
        assert_eq!(loaded.email(), "store@example.test");
        assert_eq!(loaded.workspace(), "workspace-test");
        assert_eq!(loaded.bearer(), account.bearer());

        client.clear().unwrap();
        assert!(client.load().unwrap().is_none());

        store
            .save(&client.secret_key(), b"not-json")
            .expect("corrupt entry");
        assert_eq!(client.load().err(), Some(Error::Keychain));
    }

    #[test]
    fn stored_sessions_are_verified_before_they_are_returned() {
        use whalerein_cloud_account::secrets::MemorySecretStore;

        let store = std::sync::Arc::new(MemorySecretStore::new());
        let client = AccountClient::new(CloudEnvironment::Production, "verify-installation")
            .with_secret_store(store.clone());
        let cases = [
            ("sessionId", serde_json::json!("")),
            ("sessionId", serde_json::json!("bad session")),
            (
                "issuer",
                serde_json::json!("https://login.example.invalid/oidc"),
            ),
        ];
        for (field, value) in cases {
            let mut account = serde_json::to_value(test_account("verify@example.test")).unwrap();
            if field == "issuer" {
                account["session"]["account"]["issuer"] = value;
            } else {
                account["session"][field] = value;
            }
            store
                .save(&client.secret_key(), &serde_json::to_vec(&account).unwrap())
                .unwrap();
            assert_eq!(client.load().err(), Some(Error::Protocol), "{field}");
        }
        for (field, value) in [
            ("subject", serde_json::json!("")),
            ("email", serde_json::json!("")),
        ] {
            let mut account = serde_json::to_value(test_account("verify@example.test")).unwrap();
            account["session"]["account"][field] = value;
            store
                .save(&client.secret_key(), &serde_json::to_vec(&account).unwrap())
                .unwrap();
            assert_eq!(client.load().err(), Some(Error::Protocol), "{field}");
        }
        let mut account = serde_json::to_value(test_account("verify@example.test")).unwrap();
        account["session"]["workspace"]["id"] = serde_json::json!("");
        store
            .save(&client.secret_key(), &serde_json::to_vec(&account).unwrap())
            .unwrap();
        assert_eq!(client.load().err(), Some(Error::Protocol));

        client
            .save(&expired_test_account("expired@example.test"))
            .unwrap();
        assert_eq!(client.load().err(), Some(Error::Expired));
    }
}
