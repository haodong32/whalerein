//! Cloud native App sign-in over the Account Service's OIDC authorization-code flow.
//! Pending attempts only live in memory; active bearer secrets only persist in
//! the OS Keychain or Credential Manager.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::RngCore as _;
use reqwest::{Client, Response, StatusCode, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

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
}

impl AccountClient {
    pub(crate) fn new(environment: CloudEnvironment, installation_id: &str) -> Self {
        Self {
            http: Self::http_client(environment),
            environment,
            api_origin: environment.catalog().api_origin.into(),
            installation_id: installation_id.to_string(),
        }
    }

    fn http_client(environment: CloudEnvironment) -> Result<Client, Error> {
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .use_rustls_tls()
            .tls_built_in_webpki_certs(false);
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

    fn entry(&self) -> Result<keyring::Entry, Error> {
        keyring::Entry::new(
            "com.whalerein.hub",
            &format!(
                "account:{}:{}",
                self.environment.as_str(),
                self.installation_id
            ),
        )
        .map_err(|_| Error::Keychain)
    }

    pub(crate) fn load(&self) -> Result<Option<Account>, Error> {
        let bytes = match self.entry()?.get_secret() {
            Ok(bytes) => bytes,
            Err(keyring::Error::NoEntry) => return Ok(None),
            Err(_) => return Err(Error::Keychain),
        };
        let account: Account = serde_json::from_slice(&bytes).map_err(|_| Error::Keychain)?;
        self.verify_session(&account.session)?;
        Ok(Some(account))
    }

    pub(crate) fn save(&self, account: &Account) -> Result<(), Error> {
        let bytes = serde_json::to_vec(account).map_err(|_| Error::Keychain)?;
        self.entry()?
            .set_secret(&bytes)
            .map_err(|_| Error::Keychain)
    }

    pub(crate) fn clear(&self) -> Result<(), Error> {
        match self.entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(Error::Keychain),
        }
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
        if account.expired() {
            return Err(Error::Expired);
        }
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
        let (outgoing, mut incoming) = tokio::sync::oneshot::channel();
        let outgoing = std::sync::Mutex::new(Some(outgoing));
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
            if let Some(result) = result {
                if let Some(sender) = outgoing.lock().expect("callback lock poisoned").take() {
                    let _ = sender.send(result);
                }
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
        if let Ok(result) = incoming.try_recv() {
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
        let _ = rustls::crypto::ring::default_provider().install_default();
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
    async fn declines_untrusted_browser_url_before_presenting_prompt() {
        let _ = rustls::crypto::ring::default_provider().install_default();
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
