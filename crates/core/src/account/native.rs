//! Native App sessions owned by the configured Cloud account authority.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::{Client, Response, StatusCode};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::time::{sleep, timeout_at, Instant};
use url::Url;
use zeroize::{ZeroizeOnDrop, Zeroizing};

use whalerein_cloud_account::{renewal, AccountApi, AccountError};

use crate::api::instance::{AccountScope, Instance};
use crate::api::{CoreError, CoreResult, SecretStore};
use crate::security::device::{retryable_admission_error, DeviceIdentity, ProfileLock};

const MAX_BODY: usize = 1024 * 1024;
const MAX_LOGIN: u64 = 20 * 60;
const ACCOUNT_SESSION: &str = "cloud-app-session";
/// Fixed native callback registered for the iOS authorization-code flow.
const IOS_REDIRECT_URI: &str = "whalerein://auth/callback";
/// Fixed Android App Link callback for the pinned local native client.
pub const ANDROID_REDIRECT_URI: &str = "https://app.local.whalerein.com/client/android/callback";
/// App Link callback registered on the staging console origin.
const ANDROID_STAGING_REDIRECT_URI: &str =
    "https://app.staging.whalerein.com/client/android/callback";
/// App Link callback registered on the production console origin.
const ANDROID_PRODUCTION_REDIRECT_URI: &str = "https://app.whalerein.com/client/android/callback";

const NODE_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const NODE_PROBES_PER_CANDIDATE: usize = 2;
/// Bound the probe fan-out of one round. A compromised or stale directory must
/// not turn one foreground refresh into an unbounded probe storm.
const MAX_NODE_PROBE_CANDIDATES: usize = 8;

/// Public description of a placement-eligible Access node for latency probing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateNode {
    pub node_id: String,
    pub region_id: String,
    pub https_url: String,
}

/// One Client->Access RTT measurement reported to Central.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeProbe {
    pub node_id: String,
    pub rtt_ms: u32,
}

/// The App Link callback registered for one official Cloud environment.
///
/// Cloud validates the exact redirect it is asked to use, so the client cannot
/// keep one fixed callback once more than the local environment is reachable.
pub fn android_redirect_uri(environment: &str) -> &'static str {
    match environment {
        "staging" => ANDROID_STAGING_REDIRECT_URI,
        "production" => ANDROID_PRODUCTION_REDIRECT_URI,
        _ => ANDROID_REDIRECT_URI,
    }
}

/// Host component of the callback for one official Cloud environment.
fn android_redirect_host(environment: &str) -> &'static str {
    android_redirect_uri(environment)
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default()
}

/// Native authorization-code platform. The platform decides the Cloud route,
/// the registered redirect and the callback shape; an attempt can only be
/// completed by its own platform.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudAuthPlatform {
    #[default]
    Ios,
    Android,
}

impl CloudAuthPlatform {
    fn attempts_path(self) -> &'static str {
        match self {
            Self::Ios => "ios/attempts",
            Self::Android => "android/attempts",
        }
    }

    fn exchange_path(self) -> &'static str {
        match self {
            Self::Ios => "ios/exchange",
            Self::Android => "android/exchange",
        }
    }

    fn redirect_uri(self, environment: &str) -> &'static str {
        match self {
            Self::Ios => IOS_REDIRECT_URI,
            Self::Android => android_redirect_uri(environment),
        }
    }

    /// Reject a callback that is not the exact registered redirect for this
    /// platform before any attempt state is read.
    fn accepts_callback(self, parsed: &Url, environment: &str) -> bool {
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
        {
            return false;
        }
        match self {
            Self::Ios => {
                parsed.scheme() == "whalerein"
                    && parsed.host_str() == Some("auth")
                    && parsed.path() == "/callback"
            }
            Self::Android => {
                parsed.scheme() == "https"
                    && parsed.host_str() == Some(android_redirect_host(environment))
                    && parsed.port_or_known_default() == Some(443)
                    && parsed.path() == "/client/android/callback"
            }
        }
    }

    /// Android pins the authorization page to the configured issuer authority;
    /// iOS keeps its existing hosted-page contract.
    fn validate_authorization_url(self, url: &Url, issuer: &Url) -> bool {
        match self {
            Self::Ios => true,
            Self::Android => same_authority(url, issuer),
        }
    }
}

pub use whalerein_cloud_account::{
    AccountIdentity, AccountSessionInfo, AccountSessionState, AccountWorkspace, SignedInAccount,
};

#[derive(Serialize, Deserialize)]
#[serde(rename_all(deserialize = "camelCase"))]
pub struct AccountHost {
    pub host_id: String,
    pub display_name: String,
    #[serde(default)]
    pub agent_count: u32,
    #[serde(default)]
    pub connected_clients: u32,
    #[serde(default)]
    pub summary_observed_at_unix_ms: i64,
    #[serde(default = "default_stale_summary")]
    pub summary_stale: bool,
    pub enrolled: bool,
    pub online: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub presence: String,
    #[serde(default)]
    pub observation: String,
    #[serde(default)]
    pub enrollment_state: String,
    #[serde(default)]
    pub pairing_eligible: bool,
    #[serde(default)]
    pub device_access: String,
    /// Central's current route for this Host. Older services omit it.
    #[serde(default)]
    pub route: Option<crate::route::HostRoute>,
}

fn default_stale_summary() -> bool {
    true
}

pub struct AccountLoginPrompt {
    pub verification_uri: Url,
    pub user_code: String,
}

/// One native authorization-code attempt. The URL is the official hosted
/// sign-in page; the attempt identity, PKCE material, Cloud state and the
/// locally generated credential material never leave Core's SecretStore.
pub struct CloudAuthAttempt {
    pub url: String,
    pub attempt_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginPrompt {
    user_code: String,
    verification_uri: Url,
    expires_at: u64,
    interval_seconds: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActiveSession {
    session_id: String,
    expires_at: u64,
    #[serde(flatten)]
    account: SignedInAccount,
}

/// iOS exchange success. This is the same native app-session shape the device
/// grant returns, so Cloud never issues a token and the local credential stays
/// in the SecretStore.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IOSSessionResponse {
    state: String,
    #[serde(flatten)]
    session: ActiveSession,
}

#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
struct Session {
    id: String,
    credential: String,
    revocation: String,
    expires: u64,
    #[zeroize(skip)]
    verified: SignedInAccount,
    regional: Option<RegionalSession>,
    /// PKCS#8 Ed25519 key bound to this App session. Never leaves SecretStore.
    #[serde(default)]
    proof_key: String,
}

pub(crate) struct LocalCloudSession {
    pub id: String,
    pub expires: u64,
    pub regional: Option<RegionalSession>,
}

/// Local classification of the retained Cloud App session, read without any
/// network call.
pub(crate) enum LocalSessionState {
    /// No usable retained row exists for this profile.
    Absent,
    /// A retained row with a proof key whose cached expiry is still ahead.
    Valid(SignedInAccount),
    /// A retained row whose cached expiry passed. Cloud may have slid the
    /// server-side expiry without this client observing the new value, so an
    /// authoritative `/me` read may still recover it.
    Stale,
}

impl LocalSessionState {
    pub(crate) fn is_valid(&self) -> bool {
        matches!(self, Self::Valid(_))
    }

    pub(crate) fn is_stale(&self) -> bool {
        matches!(self, Self::Stale)
    }

    pub(crate) fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }
}

/// Upper bound on the permits cached per Cloud session. A client only talks to
/// a couple of regional Access origins at once; the bound stops a stale route
/// list or a misbehaving authority from growing the SecretStore value without
/// limit. Eviction is deterministic; see `RegionalSession::insert_permission`.
pub(crate) const MAX_REGIONAL_PERMITS: usize = 4;

#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
pub(crate) struct RegionalSession {
    pub id: String,
    pub(crate) device_id: String,
    /// Short-lived permits keyed by normalized Access origin
    /// (`scheme://host[:port]`). Keying by origin makes "serve this request
    /// the credential for this origin" a lookup instead of a comparison every
    /// caller has to remember. The container is skipped by the drop derive
    /// because each `RegionalPermission` value already wipes its bearer string
    /// on drop; a collection type has no zeroizing accessor.
    #[zeroize(skip)]
    #[serde(default)]
    permissions: BTreeMap<String, RegionalPermission>,
}

impl RegionalSession {
    /// The resolved permit of a session snapshot.
    ///
    /// Callers receive a snapshot narrowed to one origin by `resolve`, so this
    /// accessor is unambiguous; state read straight from the SecretStore is
    /// queried through `permission_for`.
    pub(crate) fn permission(&self) -> Option<&RegionalPermission> {
        self.permissions.values().next()
    }

    /// The resolved permit string, if the snapshot holds a non-empty permit.
    pub(crate) fn permit(&self) -> Option<&str> {
        self.permission()
            .map(|permit| permit.permit.as_str())
            .filter(|permit| !permit.is_empty())
    }

    /// The Access origin of the resolved permit.
    pub(crate) fn origin(&self) -> Option<&Url> {
        self.permission().map(|permit| &permit.access_origin)
    }

    /// The cached permit for exactly this Access origin, if any.
    pub(crate) fn permission_for(&self, origin: &str) -> Option<&RegionalPermission> {
        self.permissions.get(&origin_key(origin)?)
    }

    /// Resolve the cached permit for one Access origin.
    ///
    /// The returned snapshot contains only that permit, so downstream
    /// transport code cannot hand another origin's credential to Access.
    /// `None` resolves the stored permit that stays valid longest (ties broken
    /// by the smaller origin key) for callers that only need the session's
    /// current route.
    pub(crate) fn resolve(&self, origin: Option<&str>) -> Option<Self> {
        let key = match origin.filter(|origin| !origin.is_empty()) {
            Some(origin) => origin_key(origin)?,
            None => self
                .permissions
                .iter()
                .max_by(|(left_key, left), (right_key, right)| {
                    left.expires_at
                        .cmp(&right.expires_at)
                        .then_with(|| right_key.cmp(left_key))
                })
                .map(|(key, _)| key.clone())?,
        };
        Some(Self {
            id: self.id.clone(),
            device_id: self.device_id.clone(),
            permissions: BTreeMap::from([(key.clone(), self.permissions.get(&key)?.clone())]),
        })
    }

    /// Store one renewed permit under its normalized origin and keep the cache
    /// bounded.
    ///
    /// Eviction policy: expired entries go first, then the live entry closest
    /// to expiry, with ties broken by the smaller origin key. The permit being
    /// stored is never the victim, and the order is independent of insertion
    /// order, so the surviving set is deterministic.
    fn insert_permission(&mut self, permission: RegionalPermission, now: u64) {
        if permission.expires_at <= now {
            return;
        }
        let Some(key) = origin_key(permission.access_origin.as_str()) else {
            return;
        };
        self.permissions.insert(key.clone(), permission);
        self.permissions.retain(|_, permit| permit.expires_at > now);
        while self.permissions.len() > MAX_REGIONAL_PERMITS {
            let victim = self
                .permissions
                .iter()
                .filter(|(origin, _)| origin.as_str() != key.as_str())
                .min_by(|(left_origin, left), (right_origin, right)| {
                    left.expires_at
                        .cmp(&right.expires_at)
                        .then_with(|| left_origin.cmp(right_origin))
                })
                .map(|(origin, _)| origin.clone());
            let Some(victim) = victim else { break };
            self.permissions.remove(&victim);
        }
    }
}

/// Normalized cache key for an Access origin: `scheme://host[:port]`.
///
/// `Url` lowercases the scheme and host and elides the scheme's default port,
/// so equivalent spellings of one Access origin share a cache entry. Userinfo
/// is rejected instead of being silently folded into a key.
fn origin_key(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{}://{}:{}", url.scheme(), host, port),
        None => format!("{}://{}", url.scheme(), host),
    })
}

impl RegionalPermission {
    /// True while the cached permit does not yet need renewal.
    pub(crate) fn is_fresh(&self, now: u64, session_expires: u64) -> bool {
        renewal::is_fresh(self.expires_at, self.renew_after, now, session_expires)
    }

    /// True while the cached permit can safely serve foreground calls while a
    /// background renewal refreshes it.
    pub(crate) fn is_usable(&self, now: u64, session_expires: u64) -> bool {
        renewal::is_usable(self.expires_at, now, session_expires)
    }
}

/// One short-lived Cloud permit. The cached permit string is a bearer
/// credential, so the whole value is wiped on drop; only the public origin URL
/// is skipped because the URL type has no zeroizing accessor.
#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RegionalPermission {
    pub region: String,
    #[serde(default)]
    pub revision: u64,
    #[zeroize(skip)]
    pub access_origin: Url,
    pub expires_at: u64,
    /// The signed permit Cloud issued for this session. It is the bearer
    /// credential Access verifies locally; there is no separate regional token
    /// and no server-side install step.
    pub permit: String,
    /// Local wall-clock timestamp when background renewal should start.
    /// Derived proportionally from the server-issued TTL so the client never
    /// hardcodes a fixed lead time larger than the server's `PermissionTTL`.
    #[serde(default)]
    pub renew_after: u64,
}

#[derive(Deserialize)]
struct RevocationStatus {
    state: AccountSessionState,
}

#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
struct Logout {
    id: String,
    revocation: String,
}

#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
struct LoginAttempt {
    credential: String,
    revocation: String,
    token: String,
    #[zeroize(skip)]
    prompt: Option<LoginPrompt>,
    #[serde(default)]
    proof_key: String,
}

/// Pending native authorization-code attempt. `state` is the exact value
/// Cloud embedded in the authorization URL; a callback carrying any other
/// value belongs to a cancelled, expired or different attempt and is rejected.
/// `platform` binds the Cloud route, redirect and callback shape.
#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
struct IOSAttempt {
    attempt_id: String,
    credential: String,
    revocation: String,
    verifier: String,
    challenge: String,
    state: String,
    expires: u64,
    #[serde(default)]
    proof_key: String,
    #[serde(default)]
    #[zeroize(skip)]
    platform: CloudAuthPlatform,
    #[serde(default)]
    exchange_started: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct AccountState {
    active: Option<Session>,
    attempt: Option<LoginAttempt>,
    /// Added after the device flow shipped; older stored states remain readable.
    #[serde(default)]
    ios: Option<IOSAttempt>,
    /// Last start eligible to install its result. Cancellation and later
    /// starts clear or replace it before an earlier HTTP response arrives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_start: Option<String>,
    logouts: Vec<Logout>,
    /// Desired device push registration and its durable sync journal.
    #[serde(default)]
    push: push::PushState,
}

pub struct AccountClient {
    http: Client,
    api: Url,
    issuer: Url,
    secrets: Arc<dyn SecretStore>,
    instance: Arc<Instance>,
}

impl AccountClient {
    #[cfg(test)]
    pub(crate) async fn for_instance(
        instance: Arc<Instance>,
        secrets: Arc<dyn SecretStore>,
        create: bool,
        platform_roots: Option<Vec<u8>>,
    ) -> CoreResult<Self> {
        let tls = crate::access::tls::client_config(
            instance.ca_pem.as_deref(),
            platform_roots.as_deref(),
            &[],
        )
        .map_err(CoreError::from)?;
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .use_preconfigured_tls((*tls).clone())
            .build()
            .map_err(|_| unavailable())?;
        Self::for_instance_with_http(instance, secrets, create, http)
    }

    pub(crate) fn for_instance_with_http(
        instance: Arc<Instance>,
        secrets: Arc<dyn SecretStore>,
        create: bool,
        http: Client,
    ) -> CoreResult<Self> {
        let definition = &instance
            .cloud
            .as_ref()
            .ok_or(CoreError::Unsupported)?
            .definition;
        let api = configured_url(definition.api_origin.as_deref())?;
        let issuer = configured_url(definition.issuer.as_deref())?;
        if create {
            instance.prepare_runtime()?;
        } else if instance.manifest()?.is_none() || secrets.load(ACCOUNT_SESSION)?.is_none() {
            return Err(CoreError::Unauthorized);
        }
        Ok(Self {
            http,
            api,
            issuer,
            secrets,
            instance,
        })
    }

    fn account_api(&self) -> CoreResult<AccountApi> {
        AccountApi::new(self.http.clone(), self.api.clone())
            .map_err(|_| CoreError::Config("account API origin is invalid".into()))
    }

    fn account_error(&self, error: AccountError) -> CoreError {
        match error {
            AccountError::Unauthorized => CoreError::AuthenticationRequired,
            AccountError::SessionExpired => CoreError::AuthenticationRequired,
            AccountError::NotFound | AccountError::DeviceNotRegistered => {
                CoreError::NotFound("Cloud client row".into())
            }
            AccountError::Protocol => CoreError::ProtocolIncompatible,
            AccountError::Timeout => CoreError::Timeout,
            AccountError::Unavailable => unavailable(),
            AccountError::InvalidInput(message) => CoreError::InvalidInput(message),
        }
    }

    /// Drop a credential Central no longer accepts and remember the pending
    /// remote sign-out so it can be retried.
    async fn discard_active(&self, credential: &str) -> CoreResult<()> {
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        if let Some(mut session) = state
            .active
            .take_if(|active| active.credential == credential)
        {
            let session_id = std::mem::take(&mut session.id);
            let revocation = std::mem::take(&mut session.revocation);
            push_logout(&mut state, &session_id, revocation);
            self.save(&state)?;
        }
        Ok(())
    }

    /// The official Cloud environment this client was opened for.
    fn cloud_environment(&self) -> &str {
        self.instance
            .cloud
            .as_ref()
            .map_or("local", |cloud| cloud.environment.as_str())
    }

    async fn lock(&self, name: &str) -> CoreResult<ProfileLock> {
        let directory = self.instance.runtime_dir();
        let deadline = Instant::now() + Duration::from_secs(MAX_LOGIN);
        loop {
            match ProfileLock::try_acquire(&directory, name) {
                Ok(lock) => return Ok(lock),
                Err(error) if retryable_admission_error(&error) => {
                    if Instant::now() >= deadline {
                        return Err(CoreError::Conflict(
                            "another account operation is still running".into(),
                        ));
                    }
                    sleep(Duration::from_millis(20)).await;
                }
                Err(_) => {
                    return Err(CoreError::Config(
                        "account session lock is unavailable".into(),
                    ));
                }
            }
        }
    }

    pub(crate) fn local_status(
        instance: &Instance,
        secrets: &Arc<dyn SecretStore>,
    ) -> CoreResult<Option<SignedInAccount>> {
        Ok(match Self::local_session_state(instance, secrets)? {
            LocalSessionState::Valid(account) => Some(account),
            LocalSessionState::Absent | LocalSessionState::Stale => None,
        })
    }

    /// Classify the locally retained App session without any network call.
    ///
    /// The `Valid`/`Absent` outcomes keep the exact historical `local_status`
    /// semantics. A proof-bearing row whose cached `expires` passed is reported
    /// as `Stale` only when it still belongs to this profile; authoritative
    /// callers may then attempt one `/me` recovery instead of failing closed.
    pub(crate) fn local_session_state(
        instance: &Instance,
        secrets: &Arc<dyn SecretStore>,
    ) -> CoreResult<LocalSessionState> {
        let Some(manifest) = instance.manifest()? else {
            return Ok(LocalSessionState::Absent);
        };
        let Some(session) = load_state(secrets)?.active else {
            return Ok(LocalSessionState::Absent);
        };
        if session.proof_key.is_empty() {
            return Ok(LocalSessionState::Absent);
        }
        let account = session.verified.clone();
        let bound = manifest.account.as_ref() == Some(&account.scope());
        if session.expires <= unix_now() {
            // A stale foreign-scope row stays invisible exactly like the old
            // local read; it is not eligible for a recovery attempt.
            return Ok(if bound {
                LocalSessionState::Stale
            } else {
                LocalSessionState::Absent
            });
        }
        if !bound {
            return Err(CoreError::Unauthorized);
        }
        Ok(LocalSessionState::Valid(account))
    }

    pub(crate) fn local_session_id(
        instance: &Instance,
        secrets: &Arc<dyn SecretStore>,
    ) -> CoreResult<Option<String>> {
        if instance.manifest()?.is_none() {
            return Ok(None);
        }
        Ok(load_state(secrets)?
            .active
            .filter(|session| session.expires > unix_now() && !session.proof_key.is_empty())
            .map(|mut session| std::mem::take(&mut session.id)))
    }

    pub(crate) fn local_logout_pending(secrets: &Arc<dyn SecretStore>) -> CoreResult<bool> {
        Ok(!load_state(secrets)?.logouts.is_empty())
    }

    pub(crate) fn local_regional_session(
        secrets: &Arc<dyn SecretStore>,
        device_id: Option<&str>,
    ) -> CoreResult<Option<RegionalSession>> {
        Ok(load_state(secrets)?
            .active
            .filter(|session| session.expires > unix_now() && !session.proof_key.is_empty())
            .and_then(|mut session| session.regional.take())
            .filter(|regional| device_id.is_none_or(|device| regional.device_id == device)))
    }

    /// Read the active Cloud session id and its cached regional session in a
    /// single SecretStore load so hot-path transport checks avoid duplicate
    /// Keychain/Keystore IPC reads.
    pub(crate) fn local_session_and_regional(
        instance: &Instance,
        secrets: &Arc<dyn SecretStore>,
        device_id: &str,
    ) -> CoreResult<Option<LocalCloudSession>> {
        if instance.manifest()?.is_none() {
            return Ok(None);
        }
        let Some(mut session) = load_state(secrets)?
            .active
            .filter(|session| session.expires > unix_now())
        else {
            return Ok(None);
        };
        let id = std::mem::take(&mut session.id);
        let expires = session.expires;
        let regional = if session.proof_key.is_empty() {
            None
        } else {
            session
                .regional
                .take()
                .filter(|regional| regional.device_id == device_id)
        };
        Ok(Some(LocalCloudSession {
            id,
            expires,
            regional,
        }))
    }

    pub(crate) async fn regional_session(
        &self,
        identity: &DeviceIdentity,
    ) -> CoreResult<RegionalSession> {
        self.regional_session_for_origin(identity, None).await
    }

    pub(crate) async fn regional_session_for_origin(
        &self,
        identity: &DeviceIdentity,
        target_origin: Option<&str>,
    ) -> CoreResult<RegionalSession> {
        // A locally stale `expires` timestamp may already have been extended
        // server-side via sliding renewal; verify with `/me` once before
        // failing closed.
        let needs_status_refresh = load_state(&self.secrets)?
            .active
            .is_some_and(|active| active.expires <= unix_now() && !active.proof_key.is_empty());
        if needs_status_refresh {
            let _ = self.status().await;
        }
        let (session, regional) = {
            let _lock = self.lock("account.lock").await?;
            let mut state = load_state(&self.secrets)?;
            let active = state
                .active
                .as_mut()
                .ok_or(CoreError::AuthenticationRequired)?;
            if active.expires <= unix_now() || active.proof_key.is_empty() {
                return Err(CoreError::AuthenticationRequired);
            }
            verify_bound_scope(&self.instance, &active.verified)?;
            let created = active.regional.is_none();
            let regional = active.regional.get_or_insert_with(|| RegionalSession {
                id: active.id.clone(),
                device_id: identity.device_id.clone(),
                permissions: BTreeMap::new(),
            });
            if regional.device_id != identity.device_id {
                return Err(CoreError::Conflict(
                    "Cloud session belongs to a different Device".into(),
                ));
            }
            // Serving a fresh permit is a cache lookup keyed by origin, so a
            // permit cached for another origin can never answer this request.
            let now = unix_now();
            if let Some(ready) = regional.resolve(target_origin) {
                if ready
                    .permission()
                    .is_some_and(|permit| permit.is_fresh(now, active.expires))
                {
                    return Ok(ready);
                }
            }
            let regional = regional.clone();
            let session = active.clone();
            if created {
                self.save(&state)?;
            }
            (session, regional)
        };

        self.retry_remote_signout().await?;
        let renewed = self
            .renew_region(identity, &session.credential, target_origin)
            .await;
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        let active = state
            .active
            .as_mut()
            .filter(|active| active.id == session.id)
            .ok_or(CoreError::AuthenticationRequired)?;
        if active
            .regional
            .as_ref()
            .is_none_or(|current| current.device_id != regional.device_id)
        {
            return Err(CoreError::AuthenticationRequired);
        }
        let (mut permission, session_expires_at) = match renewed {
            Ok(result) => result,
            Err(error @ (CoreError::Timeout | CoreError::Unavailable(_))) => {
                if active.expires <= unix_now() {
                    return Err(CoreError::AuthenticationRequired);
                }
                // Keep serving an unexpired permit for the requested origin
                // only; a permit cached for another origin is never a
                // substitute for a failed renewal.
                if let Some(cached) = active
                    .regional
                    .as_ref()
                    .and_then(|current| current.resolve(target_origin))
                {
                    if cached
                        .permission()
                        .is_some_and(|permit| permit.expires_at > unix_now())
                    {
                        return Ok(cached);
                    }
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if let Some(extended) = session_expires_at {
            if extended > active.expires {
                active.expires = extended;
            }
        }
        if active.expires <= unix_now() {
            return Err(CoreError::AuthenticationRequired);
        }
        let expires = active.expires;
        let regional = active
            .regional
            .as_mut()
            .ok_or(CoreError::AuthenticationRequired)?;
        let now = unix_now();
        if permission.expires_at <= now
            || permission.expires_at > expires
            || permission.permit.is_empty()
            || permission.permit.len() > 8192
            || permission.region.is_empty()
            // A regional permit names a Cloud origin, never a loopback or
            // path-bearing Access base; the shared grammar owns those rules.
            || whalerein_endpoint::validate_origin_url(
                &permission.access_origin,
                whalerein_endpoint::LoopbackHttp::Forbidden,
            )
            .is_err()
            || whalerein_endpoint::require_root_path(&permission.access_origin).is_err()
        {
            return Err(CoreError::ProtocolIncompatible);
        }
        permission.renew_after = renewal::compute_renew_after(now, permission.expires_at);
        // A keyed cache makes "another origin's permit" a different entry: it
        // is neither replaced nor allowed to replace this one. Within one
        // origin the server still orders revisions (or expiry, for permits
        // without revisions).
        let key =
            origin_key(permission.access_origin.as_str()).ok_or(CoreError::ProtocolIncompatible)?;
        let newer = regional.permissions.get(&key).is_none_or(|installed| {
            if installed.revision != 0 || permission.revision != 0 {
                installed.revision <= permission.revision
            } else {
                installed.expires_at <= permission.expires_at
            }
        });
        if newer {
            regional.insert_permission(permission, now);
        }
        let ready = regional
            .resolve(Some(&key))
            .ok_or(CoreError::ProtocolIncompatible)?;
        self.save(&state)?;
        Ok(ready)
    }

    async fn renew_region(
        &self,
        identity: &DeviceIdentity,
        credential: &str,
        target_origin: Option<&str>,
    ) -> CoreResult<(RegionalPermission, Option<u64>)> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct PermissionResponse {
            #[serde(flatten)]
            permission: RegionalPermission,
            #[serde(default)]
            session_expires_at: Option<u64>,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Device<'a> {
            device_id: &'a str,
            device_identity_key: String,
            credential_digest: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Challenge {
            challenge_id: String,
            nonce: String,
            expires_at: u64,
        }
        // One expired challenge is expected on a slow or delayed exchange; the
        // client re-signs a fresh challenge once instead of reporting the
        // permission service as unavailable. A second expiry stays retryable.
        let mut retried_challenge = false;
        loop {
            let response = self
                .http
                .post(self.endpoint("session/permission/challenge")?)
                .bearer_auth(credential)
                .json(&Device {
                    device_id: &identity.device_id,
                    device_identity_key: URL_SAFE_NO_PAD.encode(identity.key.public_key()),
                    credential_digest: token_digest(credential),
                })
                .send()
                .await
                .map_err(request_error)?;
            let challenge: Challenge =
                decode_scoped(self.check_active(response, credential).await?).await?;
            let nonce: [u8; 32] = URL_SAFE_NO_PAD
                .decode(challenge.nonce)
                .map_err(|_| CoreError::ProtocolIncompatible)?
                .try_into()
                .map_err(|_| CoreError::ProtocolIncompatible)?;
            if challenge.expires_at <= unix_now() || challenge.challenge_id.is_empty() {
                return Err(CoreError::ProtocolIncompatible);
            }
            let signed = format!(
                "whalerein/v1/device-session|{}|{}|{}|{}",
                challenge.challenge_id,
                identity.device_id,
                hex::encode(nonce),
                hex::encode(Sha256::digest(credential.as_bytes())),
            );
            let proof =
                URL_SAFE_NO_PAD.encode(identity.key.signing().sign(signed.as_bytes()).as_bytes());
            let mut body =
                serde_json::json!({ "challengeId": challenge.challenge_id, "proof": proof });
            if let Some(origin) = target_origin.filter(|s| !s.is_empty()) {
                body["accessOrigin"] = serde_json::json!(origin);
            }
            let response = self
                .http
                .post(self.endpoint("session/permission")?)
                .bearer_auth(credential)
                .json(&body)
                .send()
                .await
                .map_err(request_error)?;
            match decode_scoped::<PermissionResponse>(
                self.check_active(response, credential).await?,
            )
            .await
            {
                Ok(issued) => return Ok((issued.permission, issued.session_expires_at)),
                Err(error) if permission_challenge_expired(&error) && !retried_challenge => {
                    retried_challenge = true;
                }
                Err(error) if permission_challenge_expired(&error) => {
                    return Err(CoreError::Unavailable(
                        "permission challenge expired repeatedly".into(),
                    ));
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) async fn hosts_for_device(
        &self,
        device_id: Option<&str>,
    ) -> CoreResult<Vec<AccountHost>> {
        #[derive(Deserialize)]
        struct Listing {
            hosts: Vec<AccountHost>,
            workspace: AccountWorkspace,
        }
        let mut url = self
            .api
            .join("api/v1/client/hosts")
            .map_err(|_| CoreError::ProtocolIncompatible)?;
        if let Some(id) = device_id {
            url.query_pairs_mut().append_pair("deviceId", id);
        }
        let credential = self.access().await?;
        let response = self
            .http
            .get(url)
            .bearer_auth(&credential)
            .send()
            .await
            .map_err(request_error)?;
        let listing: Listing =
            decode_success(self.check_active(response, &credential).await?).await?;
        if self
            .instance
            .manifest()?
            .and_then(|manifest| manifest.account)
            .is_none_or(|scope| scope.workspace != listing.workspace.id)
        {
            return Err(CoreError::Unauthorized);
        }
        Ok(listing.hosts)
    }

    /// Fetch the region-stratified candidate Access node list for Client->Access
    /// latency probing.
    pub(crate) async fn fetch_candidate_nodes(&self) -> CoreResult<Vec<CandidateNode>> {
        #[derive(Deserialize)]
        struct CandidateResponse {
            candidates: Vec<CandidateNode>,
        }
        let url = self
            .api
            .join("api/v1/hub/candidates")
            .map_err(|_| CoreError::ProtocolIncompatible)?;
        let credential = self.access().await?;
        let response = self
            .http
            .get(url)
            .bearer_auth(&credential)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(request_error)?;
        let payload: CandidateResponse =
            decode_success(self.check_active(response, &credential).await?).await?;
        Ok(payload.candidates)
    }

    /// Concurrently measure HTTP `/healthz` RTT (min of up to 2 probes, 1.5s
    /// per-probe timeout, 2s total budget) to each candidate Access node.
    /// Fast-fails a candidate on its first error so unreachable nodes never stall.
    pub(crate) async fn probe_candidate_nodes(
        &self,
        candidates: &[CandidateNode],
    ) -> Vec<NodeProbe> {
        const TOTAL_BUDGET: Duration = Duration::from_secs(2);
        let mut set = tokio::task::JoinSet::new();
        for cand in candidates.iter().take(MAX_NODE_PROBE_CANDIDATES) {
            let Ok(base) = Url::parse(cand.https_url.trim_end_matches('/')) else {
                continue;
            };
            if !matches!(base.scheme(), "https" | "http") {
                continue;
            }
            let Ok(url) = base.join("healthz") else {
                continue;
            };
            let node_id = cand.node_id.clone();
            let http = self.http.clone();
            set.spawn(async move {
                let mut best_ms: Option<u32> = None;
                for _ in 0..NODE_PROBES_PER_CANDIDATE {
                    let started = Instant::now();
                    let ok = matches!(
                        http.get(url.clone()).timeout(NODE_PROBE_TIMEOUT).send().await,
                        Ok(resp) if resp.status().is_success()
                    );
                    if ok {
                        let elapsed = started.elapsed().as_millis().clamp(1, 60_000) as u32;
                        best_ms = Some(best_ms.map_or(elapsed, |prev| prev.min(elapsed)));
                    } else {
                        break;
                    }
                }
                best_ms.map(|rtt_ms| NodeProbe { node_id, rtt_ms })
            });
        }
        let deadline = Instant::now() + TOTAL_BUDGET;
        let mut results = Vec::new();
        loop {
            match timeout_at(deadline, set.join_next()).await {
                Ok(Some(Ok(Some(probe)))) => results.push(probe),
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    set.abort_all();
                    break;
                }
            }
        }
        results.sort_by(|a, b| a.node_id.cmp(&b.node_id));
        results
    }

    /// Report Client->Access RTT measurements to Central so idle Hub migration
    /// optimizes end-to-end Hub+Client latency.
    pub(crate) async fn report_node_probes(
        &self,
        device_id: &str,
        probes: &[NodeProbe],
    ) -> CoreResult<()> {
        if device_id.is_empty() || probes.is_empty() {
            return Ok(());
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct ProbePayload<'a> {
            device_id: &'a str,
            probes: &'a [NodeProbe],
        }
        let url = self
            .api
            .join("api/v1/devices/node-probes")
            .map_err(|_| CoreError::ProtocolIncompatible)?;
        let credential = self.access().await?;
        let response = self
            .http
            .post(url)
            .bearer_auth(&credential)
            .json(&ProbePayload { device_id, probes })
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(request_error)?;
        let response = self.check_active(response, &credential).await?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(CoreError::Unavailable("node probe report failed".into()))
        }
    }

    /// Fetch candidates, probe them concurrently, and report RTTs to Central.
    /// The caller owns the cooldown and single-flight gate.
    pub(crate) async fn probe_and_report_node_quality(&self, device_id: &str) -> CoreResult<usize> {
        let candidates = self.fetch_candidate_nodes().await?;
        if candidates.is_empty() {
            return Ok(0);
        }
        let probes = self.probe_candidate_nodes(&candidates).await;
        if probes.is_empty() {
            return Ok(0);
        }
        self.report_node_probes(device_id, &probes).await?;
        Ok(probes.len())
    }

    pub(crate) async fn get_scoped<T: DeserializeOwned>(&self, segments: &[&str]) -> CoreResult<T> {
        let mut target = self
            .api
            .join("api/v1/client/")
            .map_err(|_| CoreError::ProtocolIncompatible)?;
        target
            .path_segments_mut()
            .map_err(|_| CoreError::ProtocolIncompatible)?
            .pop_if_empty()
            .extend(segments.iter().copied());
        let credential = self.active_credential(None).await?;
        let response = self
            .http
            .get(target)
            .bearer_auth(&credential)
            .send()
            .await
            .map_err(request_error)?;
        decode_scoped(self.check_active(response, &credential).await?).await
    }

    pub(crate) async fn post_scoped<T: DeserializeOwned>(
        &self,
        segments: &[&str],
        body: &impl Serialize,
    ) -> CoreResult<T> {
        self.post_scoped_for_session(segments, body, None).await
    }

    pub(crate) async fn post_scoped_for_session<T: DeserializeOwned>(
        &self,
        segments: &[&str],
        body: &impl Serialize,
        expected_session: Option<&str>,
    ) -> CoreResult<T> {
        let mut target = self
            .api
            .join("api/v1/client/")
            .map_err(|_| CoreError::ProtocolIncompatible)?;
        target
            .path_segments_mut()
            .map_err(|_| CoreError::ProtocolIncompatible)?
            .pop_if_empty()
            .extend(segments.iter().copied());
        let credential = self.active_credential(expected_session).await?;
        let response = self
            .http
            .post(target)
            .bearer_auth(&credential)
            .json(body)
            .send()
            .await
            .map_err(request_error)?;
        decode_scoped(self.check_active(response, &credential).await?).await
    }

    /// Fetch the Central-signed scoped authority for one managed Host.
    ///
    /// Cloud derives the workspace, Device and App session from the presented
    /// credential and signs the authority for that exact scope; the returned
    /// bytes are the serialized `ScopedAuthority` the Host verifies.
    pub(crate) async fn authority_for_host(
        &self,
        host_id: &str,
        device_id: &str,
    ) -> CoreResult<Vec<u8>> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Request<'a> {
            device_id: &'a str,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Reply {
            authority: String,
        }
        let reply: Reply = self
            .post_scoped(&["hosts", host_id, "authority"], &Request { device_id })
            .await?;
        URL_SAFE_NO_PAD
            .decode(reply.authority)
            .map_err(|_| CoreError::ProtocolIncompatible)
    }

    pub async fn login(
        &self,
        present: impl FnOnce(AccountLoginPrompt),
    ) -> CoreResult<SignedInAccount> {
        let _login = self.lock("account-login.lock").await?;
        match self.status().await {
            Ok(account) => return Ok(account),
            Err(CoreError::Unauthorized | CoreError::AuthenticationRequired) => {}
            Err(error) => return Err(error),
        }
        let mut attempt = {
            let _lock = self.lock("account.lock").await?;
            let mut state = load_state(&self.secrets)?;
            // An attempt persisted before per-session proof keys has no key
            // Cloud can bind at session creation. Reusing it would install a
            // session whose local key Cloud never saw, so restart the attempt
            // with fresh material and a key instead.
            if state.attempt.as_ref().is_none_or(|attempt| {
                attempt.proof_key.is_empty()
                    || attempt
                        .prompt
                        .as_ref()
                        .is_some_and(|prompt| prompt.expires_at <= unix_now())
            }) {
                state.attempt = Some(LoginAttempt {
                    credential: new_token(),
                    revocation: new_token(),
                    token: new_token(),
                    prompt: None,
                    proof_key: new_proof_key(),
                });
                self.save(&state)?;
            }
            state.attempt.expect("login attempt allocated")
        };
        if attempt.prompt.is_none() {
            #[derive(Serialize)]
            #[serde(rename_all = "camelCase")]
            struct StartLogin<'a> {
                instance_id: &'a str,
                credential_digest: String,
                revocation_digest: String,
                attempt_digest: String,
                proof_public_key: String,
            }

            let manifest = self.instance.manifest()?.ok_or(CoreError::Unauthorized)?;
            let body = StartLogin {
                instance_id: &manifest.id,
                credential_digest: token_digest(&attempt.credential),
                revocation_digest: token_digest(&attempt.revocation),
                attempt_digest: token_digest(&attempt.token),
                proof_public_key: session_proof_public_key(&attempt.proof_key)
                    .ok_or_else(|| CoreError::InvalidInput("session proof key".into()))?,
            };
            let response = self
                .http
                .post(self.endpoint("login")?)
                .json(&body)
                .send()
                .await
                .map_err(request_error)?;
            if matches!(
                response.status(),
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ) {
                return Err(CoreError::ProtocolIncompatible);
            }
            let prompt: LoginPrompt = decode_scoped(response).await?;
            if !same_authority(&prompt.verification_uri, &self.issuer)
                || prompt.expires_at <= unix_now()
                || prompt.user_code.is_empty()
                || prompt.user_code.len() > 128
                || prompt.user_code.chars().any(char::is_control)
            {
                return Err(CoreError::ProtocolIncompatible);
            }
            attempt.prompt = Some(prompt);
            let _lock = self.lock("account.lock").await?;
            let mut state = load_state(&self.secrets)?;
            if state
                .attempt
                .as_ref()
                .is_none_or(|pending| pending.token != attempt.token)
            {
                return Err(CoreError::Unauthorized);
            }
            state.attempt = Some(attempt.clone());
            self.save(&state)?;
        }

        let prompt = attempt.prompt.as_ref().expect("login prompt allocated");
        let end = Instant::now()
            + Duration::from_secs(prompt.expires_at.saturating_sub(unix_now()).min(MAX_LOGIN));
        present(AccountLoginPrompt {
            verification_uri: prompt.verification_uri.clone(),
            user_code: prompt.user_code.clone(),
        });
        let result = timeout_at(end, self.poll(&attempt.token, prompt.interval_seconds))
            .await
            .map_err(|_| CoreError::Timeout)?;
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        let current = state
            .attempt
            .as_ref()
            .is_some_and(|pending| pending.token == attempt.token);
        let active = match result {
            Ok(active) => active,
            Err(error @ (CoreError::Unauthorized | CoreError::Timeout)) => {
                if current {
                    state.attempt = None;
                    self.save(&state)?;
                }
                return Err(error);
            }
            Err(other) => return Err(other),
        };
        if let Err(error) = self.validate_active(&active) {
            // Cloud created an App Session for this attempt, but it cannot be
            // installed (invalid id, or already expired at arrival). The
            // attempt's revocation credential is the only way to sign that
            // session out, so retire the attempt with a queued revocation
            // instead of abandoning a live remote session.
            queue_session_revocation(
                &mut state,
                &active.session_id,
                std::mem::take(&mut attempt.revocation),
            );
            if state
                .attempt
                .as_ref()
                .is_some_and(|pending| pending.token == attempt.token)
            {
                state.attempt = None;
            }
            self.save(&state)?;
            return Err(error);
        }
        if !current {
            queue_session_revocation(
                &mut state,
                &active.session_id,
                std::mem::take(&mut attempt.revocation),
            );
            self.save(&state)?;
            return Err(CoreError::Unauthorized);
        }
        if let Err(error) = self.instance.bind_account(&active.account.scope()) {
            state.attempt = None;
            queue_session_revocation(
                &mut state,
                &active.session_id,
                std::mem::take(&mut attempt.revocation),
            );
            self.save(&state)?;
            return Err(error);
        }
        state.attempt = None;
        // A fresh sign-in revalidates any retained push journal: a workspace
        // sign-out, account disable or session revocation may have purged the
        // Cloud rows while this installation was signed out, and a journal
        // stamped for another account must never be replayed with this one.
        let next_scope = push::account_scope(&active.account);
        state.push.reconcile_after_sign_in(&next_scope);
        // A fresh sign-in replaces any earlier session, including a legacy
        // proof-less session that status() can no longer use. Keep the old
        // session's revocation credential so the superseded remote session is
        // still signed out.
        if let Some(mut previous) = state.active.take() {
            if previous.id != active.session_id {
                let session_id = std::mem::take(&mut previous.id);
                let revocation = std::mem::take(&mut previous.revocation);
                push_logout(&mut state, &session_id, revocation);
            }
        }
        let verified = active.account;
        state.active = Some(Session {
            id: active.session_id,
            credential: std::mem::take(&mut attempt.credential),
            revocation: std::mem::take(&mut attempt.revocation),
            expires: active.expires_at,
            verified: verified.clone(),
            regional: None,
            proof_key: std::mem::take(&mut attempt.proof_key),
        });
        self.save(&state)?;
        Ok(verified)
    }

    pub async fn status(&self) -> CoreResult<SignedInAccount> {
        self.retry_remote_signout().await?;
        let session = load_state(&self.secrets)?
            .active
            .ok_or(CoreError::Unauthorized)?;
        if session.proof_key.is_empty() {
            return Err(CoreError::AuthenticationRequired);
        }
        let credential = session.credential.clone();
        let active: whalerein_cloud_account::AccountSession =
            match self.account_api()?.me(&credential).await {
                Ok(active) => active,
                Err(AccountError::Unauthorized) => {
                    self.discard_active(&credential).await?;
                    return Err(CoreError::AuthenticationRequired);
                }
                Err(error) => return Err(self.account_error(error)),
            };
        let active = ActiveSession {
            session_id: active.session_id,
            expires_at: active.expires_at,
            account: active.account,
        };
        self.validate_active(&active)?;
        if session.id != active.session_id {
            return Err(CoreError::ProtocolIncompatible);
        }
        verify_bound_scope(&self.instance, &active.account)?;
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        let session = state
            .active
            .as_mut()
            .filter(|current| current.id == session.id)
            .ok_or(CoreError::AuthenticationRequired)?;
        session.expires = active.expires_at;
        session.verified = active.account.clone();
        self.save(&state)?;
        Ok(active.account)
    }

    pub(crate) async fn sessions(&self) -> CoreResult<Vec<AccountSessionInfo>> {
        let credential = self.access().await?;
        match self.account_api()?.sessions(&credential).await {
            Ok(sessions) => Ok(sessions),
            Err(AccountError::Unauthorized) => {
                self.discard_active(&credential).await?;
                Err(CoreError::AuthenticationRequired)
            }
            Err(error) => Err(self.account_error(error)),
        }
    }

    pub(crate) async fn revoke_session(&self, session_id: &str) -> CoreResult<AccountSessionState> {
        if !valid_session_id(session_id) {
            return Err(CoreError::InvalidInput("invalid Cloud session ID".into()));
        }
        if self.begin_local_logout(Some(session_id)).await? {
            self.retry_remote_signout().await?;
            let pending = load_state(&self.secrets)?
                .logouts
                .iter()
                .any(|logout| logout.id == session_id);
            return Ok(if !pending {
                AccountSessionState::Revoked
            } else {
                AccountSessionState::Pending
            });
        }
        let credential = self.access().await?;
        match self
            .account_api()?
            .revoke_session(&credential, session_id)
            .await
        {
            Ok(state) => Ok(state),
            Err(AccountError::Unauthorized) => {
                self.discard_active(&credential).await?;
                Err(CoreError::AuthenticationRequired)
            }
            Err(error) => Err(self.account_error(error)),
        }
    }

    /// Rotate the Noise key of this client installation while preserving its
    /// client id. The Cloud rotation is one atomic, idempotent operation: it
    /// ends every linked App session except the caller's, revokes every Host
    /// grant, replaces the key and clears the Device revocation fences.
    pub(crate) async fn rotate_client_installation(
        &self,
        client_id: &str,
        operation_id: &str,
        public_key: &[u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN],
    ) -> CoreResult<String> {
        #[derive(Deserialize)]
        struct Status {
            state: String,
        }
        let credential = self.access().await?;
        let response = self
            .http
            .post(self.endpoint(&format!("clients/{client_id}/keys"))?)
            .bearer_auth(&credential)
            .json(&serde_json::json!({
                "operationId": operation_id,
                "deviceIdentityKey": URL_SAFE_NO_PAD.encode(public_key),
            }))
            .send()
            .await
            .map_err(request_error)?;
        // Rotation follows the same native authentication boundary as every
        // other App-session route: a 401 means this credential is dead, so
        // discard it before returning reauthentication-required. The caller's
        // pending rotation record stays persisted for replay after sign-in.
        let response = self.check_active(response, &credential).await?;
        let status: Status = decode_scoped(response).await?;
        Ok(status.state)
    }

    pub(crate) async fn revoke_all_sessions(&self) -> CoreResult<AccountSessionState> {
        let credential = self.access().await?;
        let response = self
            .http
            .post(self.endpoint("session-revocations")?)
            .bearer_auth(&credential)
            .timeout(Duration::from_secs(5))
            .send()
            .await;
        let rejected = response
            .as_ref()
            .is_ok_and(|response| response.status().is_client_error());
        let unauthorized = response
            .as_ref()
            .is_ok_and(|response| response.status() == StatusCode::UNAUTHORIZED);
        let result = match response {
            Ok(response) => decode_scoped::<RevocationStatus>(response)
                .await
                .map(|value| value.state),
            Err(error) => Err(request_error(error)),
        };
        if unauthorized {
            // A 401 is not a refusal of this bulk request while the App session
            // stays valid: Cloud no longer accepts the retained credential
            // (expired/revoked session or disabled account). Keeping it would
            // make every retry replay the same refusal.
            self.discard_active(&credential).await?;
            return Err(CoreError::AuthenticationRequired);
        }
        if rejected {
            return result;
        }
        // An ambiguous result can mean Cloud committed the account-wide
        // revocation. End the initiating login locally and reconcile its
        // exact ID with the separate revocation credential.
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        if let Some(mut active) = state
            .active
            .take_if(|active| active.credential == credential)
        {
            if !matches!(result, Ok(AccountSessionState::Revoked)) {
                let session_id = std::mem::take(&mut active.id);
                let revocation = std::mem::take(&mut active.revocation);
                push_logout(&mut state, &session_id, revocation);
            }
            self.save(&state)?;
        }
        result.map_err(|_| CoreError::Unavailable(
            "Account-wide sign-out could not be confirmed. Check your other app sessions from the console.".into(),
        ))
    }

    pub async fn logout(&self) -> CoreResult<bool> {
        self.begin_local_logout(None).await?;
        self.retry_remote_signout().await?;
        Ok(!Self::local_logout_pending(&self.secrets)?)
    }

    /// End the local App session after Cloud revoked this client installation.
    ///
    /// A client revocation ends every App session linked to the installation.
    /// Recording the active session in the durable sign-out journal also covers
    /// a session that was not linked to the installation and keeps the remote
    /// revocation retryable when Cloud has not confirmed it.
    pub(crate) async fn end_session_after_installation_revocation(&self) -> CoreResult<()> {
        let active = load_state(&self.secrets)?
            .active
            .map(|session| session.id.clone());
        if let Some(session_id) = active {
            if self.begin_local_logout(Some(&session_id)).await? {
                self.retry_remote_signout().await?;
            }
        }
        Ok(())
    }

    async fn begin_local_logout(&self, expected: Option<&str>) -> CoreResult<bool> {
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        if expected.is_some_and(|id| state.active.as_ref().is_none_or(|active| active.id != id)) {
            return Ok(false);
        }
        if let Some(mut session) = state.active.take() {
            let session_id = std::mem::take(&mut session.id);
            let revocation = std::mem::take(&mut session.revocation);
            push_logout(&mut state, &session_id, revocation);
        }
        state.attempt = None;
        if expected.is_none() {
            state.ios = None;
            state.native_start = None;
        }
        self.save(&state)?;
        Ok(true)
    }

    pub(crate) async fn retry_remote_signout(&self) -> CoreResult<()> {
        let logouts = load_state(&self.secrets)?.logouts;
        for logout in logouts {
            if !valid_session_id(&logout.id) {
                let _lock = self.lock("account.lock").await?;
                let mut state = load_state(&self.secrets)?;
                state.logouts.retain(|pending| pending.id != logout.id);
                self.save(&state)?;
                continue;
            }
            let url = self.endpoint(&format!("sessions/{}/revoke", logout.id))?;
            let response = self
                .http
                .post(url)
                .bearer_auth(&logout.revocation)
                .timeout(Duration::from_secs(1))
                .send()
                .await;
            let complete = match response {
                // Mirror the shared account client contract: both 200 and 202
                // decode a RevocationStatus body. Only an explicit "revoked"
                // state retires the pending local logout; "pending", an empty
                // 202 body, and server failures remain retryable.
                Ok(response)
                    if matches!(response.status(), StatusCode::OK | StatusCode::ACCEPTED) =>
                {
                    decode::<RevocationStatus>(response)
                        .await
                        .is_ok_and(|status| status.state == AccountSessionState::Revoked)
                }
                // Mirror the shared account client: only a 404 carrying the
                // documented `session_not_found` problem proves the session
                // row is already gone. An unlabelled 404 (wrong base path or a
                // proxy error page) must keep the only revocation credential,
                // or the remote App session would stay live with nothing left
                // to retry.
                Ok(response) if response.status() == StatusCode::NOT_FOUND => {
                    let (_, code, _) = rejection(response).await;
                    code.as_deref() == Some("session_not_found")
                }
                // A rejected revocation credential can never succeed on retry,
                // and Gone is a definitive "no longer exists" answer.
                Ok(response)
                    if matches!(
                        response.status(),
                        StatusCode::UNAUTHORIZED | StatusCode::GONE
                    ) =>
                {
                    true
                }
                _ => false,
            };
            if complete {
                let _lock = self.lock("account.lock").await?;
                let mut state = load_state(&self.secrets)?;
                state.logouts.retain(|pending| pending.id != logout.id);
                self.save(&state)?;
            }
        }
        Ok(())
    }

    async fn poll(&self, attempt: &str, mut interval: u64) -> CoreResult<ActiveSession> {
        loop {
            sleep(Duration::from_secs(interval.clamp(1, MAX_LOGIN))).await;
            let response = self
                .http
                .post(self.endpoint("login/poll")?)
                .bearer_auth(attempt)
                .send()
                .await
                .map_err(request_error)?;
            match response.status() {
                StatusCode::ACCEPTED => {
                    #[derive(Deserialize)]
                    #[serde(rename_all = "camelCase")]
                    struct Pending {
                        interval_seconds: u64,
                    }
                    interval = decode::<Pending>(response).await?.interval_seconds;
                }
                StatusCode::GONE => return Err(CoreError::Timeout),
                _ => return decode_scoped(response).await,
            }
        }
    }

    fn validate_active(&self, active: &ActiveSession) -> CoreResult<()> {
        whalerein_cloud_account::validate_session(&active.session_id, active.expires_at, unix_now())
            .map_err(|_| CoreError::ProtocolIncompatible)
    }

    async fn access(&self) -> CoreResult<String> {
        self.active_credential(None).await
    }

    async fn active_credential(&self, expected: Option<&str>) -> CoreResult<String> {
        self.retry_remote_signout().await?;
        let mut session = load_state(&self.secrets)?
            .active
            .ok_or(CoreError::AuthenticationRequired)?;
        verify_bound_scope(&self.instance, &session.verified)?;
        if session.proof_key.is_empty() || expected.is_some_and(|id| id != session.id) {
            return Err(CoreError::AuthenticationRequired);
        }
        if session.expires <= unix_now() {
            let _ = self.status().await;
            session = load_state(&self.secrets)?
                .active
                .ok_or(CoreError::AuthenticationRequired)?;
            verify_bound_scope(&self.instance, &session.verified)?;
            if session.expires <= unix_now()
                || session.proof_key.is_empty()
                || expected.is_some_and(|id| id != session.id)
            {
                return Err(CoreError::AuthenticationRequired);
            }
        }
        Ok(std::mem::take(&mut session.credential))
    }

    fn save(&self, state: &AccountState) -> CoreResult<()> {
        let bytes = Zeroizing::new(
            serde_json::to_vec(state)
                .map_err(|_| CoreError::Internal("could not encode account state".into()))?,
        );
        self.secrets.save(ACCOUNT_SESSION, &bytes)?;
        Ok(())
    }

    async fn check_active(&self, response: Response, credential: &str) -> CoreResult<Response> {
        let state = load_state(&self.secrets)?;
        let current = state
            .active
            .as_ref()
            .is_some_and(|active| active.credential == credential);
        if !current {
            return Err(CoreError::AuthenticationRequired);
        }
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        let _lock = self.lock("account.lock").await?;
        let mut state = load_state(&self.secrets)?;
        if let Some(mut session) = state
            .active
            .take_if(|active| active.credential == credential)
        {
            let session_id = std::mem::take(&mut session.id);
            let revocation = std::mem::take(&mut session.revocation);
            push_logout(&mut state, &session_id, revocation);
            self.save(&state)?;
        }
        Err(CoreError::AuthenticationRequired)
    }

    fn endpoint(&self, relative: &str) -> CoreResult<Url> {
        self.api
            .join(&format!("api/v1/client/{relative}"))
            .map_err(|_| CoreError::ProtocolIncompatible)
    }
}

fn valid_session_id(value: &str) -> bool {
    whalerein_cloud_account::valid_session_id(value)
}

fn new_token() -> String {
    URL_SAFE_NO_PAD.encode(crate::util::random_bytes(32))
}

fn new_proof_key() -> String {
    let document = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
        .expect("system randomness must produce an Ed25519 key");
    URL_SAFE_NO_PAD.encode(document.as_ref())
}

fn session_proof_public_key(proof_key: &str) -> Option<String> {
    let document = Zeroizing::new(URL_SAFE_NO_PAD.decode(proof_key).ok()?);
    let pair = Ed25519KeyPair::from_pkcs8(&document).ok()?;
    Some(URL_SAFE_NO_PAD.encode(pair.public_key().as_ref()))
}

fn token_digest(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

/// Constant-time comparison of two callback/attempt values. Length differences
/// are not secret for the fixed-format state and attempt values.
fn same_secret(first: &str, second: &str) -> bool {
    if first.len() != second.len() {
        return false;
    }
    first
        .bytes()
        .zip(second.bytes())
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}

/// Reads one query value, rejecting duplicates so an ambiguous callback cannot
/// smuggle two different `state` or `code` values past validation.
fn single_query_value(url: &Url, name: &str) -> Option<String> {
    let mut value = None;
    for (key, candidate) in url.query_pairs() {
        if key != name {
            continue;
        }
        if value.is_some() || candidate.chars().any(char::is_control) {
            return None;
        }
        value = Some(candidate.into_owned());
    }
    value
}

/// Decodes a Cloud `201 Created` response. Other statuses map to the same
/// stable families the native device flow uses.
async fn decode_created<T: DeserializeOwned>(response: Response) -> CoreResult<T> {
    if response.status() == StatusCode::CREATED {
        return decode(response).await;
    }
    let (status, code, _) = rejection(response).await;
    if let Some(error) = shared_rejection(status, code.as_deref()) {
        return Err(error);
    }
    match status {
        // The attempts route is fixed; a peer that does not serve it cannot
        // complete this client's sign-in contract, so retrying cannot help.
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => {
            Err(CoreError::ProtocolIncompatible)
        }
        StatusCode::BAD_REQUEST => Err(CoreError::InvalidInput(
            "the Cloud sign-in request was rejected".into(),
        )),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(CoreError::Unauthorized),
        _ => Err(unavailable()),
    }
}

pub(crate) fn local_session_proof(
    secrets: &Arc<dyn SecretStore>,
) -> CoreResult<Option<(String, String)>> {
    let state = load_state(secrets)?;
    let Some(mut active) = state.active else {
        return Ok(None);
    };
    if active.id.is_empty() || active.proof_key.is_empty() {
        return Ok(None);
    }
    Ok(Some((
        active.id.clone(),
        std::mem::take(&mut active.proof_key),
    )))
}

fn load_state(secrets: &Arc<dyn SecretStore>) -> CoreResult<AccountState> {
    secrets
        .load(ACCOUNT_SESSION)?
        .map(|bytes| {
            let bytes = Zeroizing::new(bytes);
            serde_json::from_slice(&bytes)
                .map_err(|_| CoreError::Security("stored account state is invalid".into()))
        })
        .transpose()
        .map(Option::unwrap_or_default)
}

/// Core-owned view of the account scope a session is bound to.
pub(crate) trait AccountScopeExt {
    fn scope(&self) -> AccountScope;
}

impl AccountScopeExt for SignedInAccount {
    fn scope(&self) -> AccountScope {
        AccountScope {
            issuer: self.account.issuer.clone(),
            subject: self.account.subject.clone(),
            workspace: self.workspace.id.clone(),
        }
    }
}

fn verify_bound_scope(instance: &Instance, account: &SignedInAccount) -> CoreResult<()> {
    if instance
        .manifest()?
        .and_then(|manifest| manifest.account)
        .as_ref()
        != Some(&account.scope())
    {
        return Err(CoreError::Conflict(
            "this instance belongs to another account or workspace; choose a fresh data_dir".into(),
        ));
    }
    Ok(())
}

fn configured_url(value: Option<&str>) -> CoreResult<Url> {
    let value = value
        .filter(|value| !value.is_empty())
        .ok_or_else(|| CoreError::Config("select an account environment to sign in".into()))?;
    let url = whalerein_cloud_account::parse_api_origin(value)
        .map_err(|_| CoreError::Config("account environment URL is invalid".into()))?;
    if url.scheme() != "https" {
        return Err(CoreError::Config("account sign-in requires HTTPS".into()));
    }
    Ok(url)
}

fn same_authority(url: &Url, issuer: &Url) -> bool {
    url.origin() == issuer.origin()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

const PERMISSION_CHALLENGE_EXPIRED: &str = "permission challenge expired";

fn permission_challenge_expired(error: &CoreError) -> bool {
    matches!(error, CoreError::Conflict(message) if message == PERMISSION_CHALLENGE_EXPIRED)
}

async fn decode_scoped<T: DeserializeOwned>(response: Response) -> CoreResult<T> {
    if matches!(response.status(), StatusCode::OK | StatusCode::ACCEPTED) {
        return decode(response).await;
    }
    let (status, code, scope) = rejection(response).await;
    if let Some(error) = shared_rejection(status, code.as_deref()) {
        return Err(error);
    }
    let error = match code.as_deref() {
        Some("device_revoked") => CoreError::Revoked,
        // Cloud `POST /api/v1/client/hosts/{id}/authority` rejections.
        //
        // `device_revoked` is a global device-installation revocation and maps
        // to `Revoked` above.
        //
        // A `scope_revoked` problem carrying `scope: "session"` means the App
        // session expired or was revoked (or its account was disabled while
        // this request raced): it requires re-authentication, not global
        // Device `Revoked`. `AuthenticationRequired` is the existing
        // re-auth/Unauthorized-class outcome and does not set the shell's
        // global `AccessState::Revoked`.
        //
        // `scope: "host"` revokes only one Host grant: it must not set global
        // `AccessState::Revoked` or discard sibling Hosts. `HostRejected` is
        // the existing non-global Host-scoped outcome (action `refresh`, exit
        // 6, AppError `HostRejected`), and it does not trigger
        // `record_access_failure`.
        //
        // Older Cloud responses omit `scope` on a global revocation; any other
        // scope keeps the global `Revoked` outcome for compatibility.
        Some("scope_revoked") if scope.as_deref() == Some("session") => {
            CoreError::AuthenticationRequired
        }
        Some("scope_revoked") if scope.as_deref() == Some("host") => CoreError::HostRejected,
        Some("scope_revoked") => CoreError::Revoked,
        // Identity/binding mismatches need a fresh sign-in, a wrong Host or
        // missing grant is not-found, and readiness codes stay retryable so
        // the caller does not re-auth a healthy session for a transient
        // issuance delay.
        Some("device_unbound" | "device_mismatch" | "proof_key_changed") => {
            CoreError::AuthenticationRequired
        }
        Some("device_not_ready") => {
            CoreError::Unavailable("Device is not ready for Host authority".into())
        }
        Some("wrong_host") => CoreError::NotFound("Host is not in this session's scope".into()),
        Some("authority_not_ready") => CoreError::Unavailable("Host authority is not ready".into()),
        Some("authority_too_long") => {
            CoreError::InvalidInput("authority lifetime exceeds policy".into())
        }
        Some("challenge_expired") => CoreError::Conflict(PERMISSION_CHALLENGE_EXPIRED.into()),
        Some("authorization_expired") => CoreError::AuthorizationExpired,
        Some("step_up_required") => CoreError::AuthenticationRequired,
        Some("device_conflict") => {
            CoreError::Conflict("session Device or credential differs".into())
        }
        Some("intent_conflict") => {
            CoreError::Conflict("the operation belongs to a different pairing intent".into())
        }
        Some("host_ineligible") => CoreError::Conflict("Host is not eligible for pairing".into()),
        Some("enrollment_paused") => {
            CoreError::Conflict("new enrollment is currently paused".into())
        }
        Some("device_quota_exceeded") => CoreError::DeviceQuotaExceeded,
        // Native Host-removal target refusals. None can be resolved by
        // repeating the request: the Host's enrollment or regional target must
        // be reviewed before removal can be admitted.
        Some("target_verification_required") => CoreError::RemovalReviewRequired(
            "Host removal requires a verified enrollment; review this computer in the console"
                .into(),
        ),
        Some("binding_mismatch") => CoreError::RemovalReviewRequired(
            "Host removal target does not match the approved enrollment; review this computer in the console"
                .into(),
        ),
        Some("target_mismatch") => CoreError::RemovalReviewRequired(
            "Host removal target changed since it was approved; review this computer in the console"
                .into(),
        ),
        _ if status == StatusCode::NOT_FOUND => {
            CoreError::NotFound("Host or Device identity".into())
        }
        _ if status == StatusCode::BAD_REQUEST => {
            CoreError::InvalidInput("invalid Host or Device intent".into())
        }
        _ if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
            CoreError::Unauthorized
        }
        _ => unavailable(),
    };
    Err(error)
}

async fn decode_success<T: DeserializeOwned>(response: Response) -> CoreResult<T> {
    if response.status() == StatusCode::OK {
        return decode(response).await;
    }
    let (status, code, _) = rejection(response).await;
    if let Some(error) = shared_rejection(status, code.as_deref()) {
        return Err(error);
    }
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(CoreError::Unauthorized),
        _ => Err(unavailable()),
    }
}

/// Shared Cloud account outcomes that every account call keeps distinct.
///
/// The shared account client maps an upgrade requirement and a request or
/// gateway timeout for every call. A native endpoint must not flatten those
/// into a generic retryable outage.
fn shared_rejection(status: StatusCode, code: Option<&str>) -> Option<CoreError> {
    match code {
        Some("client_upgrade_required") => Some(CoreError::ProtocolIncompatible),
        Some("device_revoked") => Some(CoreError::Revoked),
        _ if status == StatusCode::UPGRADE_REQUIRED => Some(CoreError::ProtocolIncompatible),
        _ if matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT
        ) =>
        {
            Some(CoreError::Timeout)
        }
        _ => None,
    }
}

/// Read the error status and optional problem code/scope without losing any.
async fn rejection(response: Response) -> (StatusCode, Option<String>, Option<String>) {
    #[derive(Deserialize)]
    struct Problem {
        code: String,
        #[serde(default)]
        scope: Option<String>,
    }
    let status = response.status();
    let problem = decode::<Problem>(response).await.ok();
    let code = problem.as_ref().map(|problem| problem.code.clone());
    let scope = problem.and_then(|problem| problem.scope);
    (status, code, scope)
}

async fn decode<T: DeserializeOwned>(mut response: Response) -> CoreResult<T> {
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if body.len().saturating_add(chunk.len()) > MAX_BODY {
            return Err(CoreError::ProtocolIncompatible);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| CoreError::ProtocolIncompatible)
}

fn request_error(error: reqwest::Error) -> CoreError {
    if error.is_timeout() {
        CoreError::Timeout
    } else {
        unavailable()
    }
}

fn unavailable() -> CoreError {
    CoreError::Unavailable("account service request failed".into())
}

/// Queue the remote revocation of an App Session Cloud issued but this client
/// did not adopt.
///
/// Cloud can commit a session even when the local client refuses to install it
/// (a non-active exchange state, an unverifiable account binding, a session
/// already expired at arrival, or a concurrent cancellation). The attempt holds
/// the only revocation credential that can sign that session out, so dropping
/// the attempt without a journal entry would leak a live App Session until it
/// expires. Skip ids that cannot be a Cloud session id, that are already
/// queued, or that are still the active session.
/// Upper bound for queued remote session revocations stored inside the local
/// account secret blob (which lives in Keychain/Keystore with tight size limits).
const MAX_PENDING_LOGOUTS: usize = 32;

/// Append one remote sign-out to the bounded account journal.
///
/// The account state blob lives in Keychain/Keystore with tight size limits
/// and `retry_remote_signout` walks it serially on every authenticated call,
/// so every path that retires the active session must enforce the bound.
/// Oldest entries are retired first so the newest sign-out is kept. Returns
/// false when the same session is already queued.
fn push_logout(state: &mut AccountState, session_id: &str, revocation: String) -> bool {
    if state.logouts.iter().any(|logout| logout.id == session_id) {
        return false;
    }
    if state.logouts.len() >= MAX_PENDING_LOGOUTS {
        let overflow = state.logouts.len() - MAX_PENDING_LOGOUTS + 1;
        state.logouts.drain(..overflow);
    }
    state.logouts.push(Logout {
        id: session_id.to_owned(),
        revocation,
    });
    true
}

fn queue_session_revocation(
    state: &mut AccountState,
    session_id: &str,
    revocation: String,
) -> bool {
    valid_session_id(session_id)
        && state
            .active
            .as_ref()
            .is_none_or(|session| session.id != session_id)
        && push_logout(state, session_id, revocation)
}

mod platform;
mod push;

pub(crate) use push::clear_push_state_now;

#[cfg(test)]
mod tests;
