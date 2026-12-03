//! Same-user local channel to the thin bridge plugin.
//!
//! Transport: loopback TCP announced in an owner-only file, authenticated with
//! a shared HMAC secret from a sibling owner-only file. Discovery never grants
//! authority; the handshake does. Every request opens its own short connection
//! so either side may restart without a stale socket, except an approvals
//! subscription, which is explicitly long-lived.

use std::path::Path;
use std::time::Duration;

use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

use crate::announce::{read_channel_secret, Announcement};
use crate::protocol::{
    ApprovalNotice, BridgeFeature, ChannelEvent, ChannelMessage, ChannelOp, ChannelRequest,
    DecisionResult, DecisionWire, WebPeer, BRIDGE_HMAC_DOMAIN, MAX_CHANNEL_FRAME,
};

type HmacSha256 = Hmac<Sha256>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Idle window for one transport read. For a subscription this is a keepalive
/// poll, not a failure: an approval stream legitimately stays silent.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, thiserror::Error)]
pub enum ChannelError {
    #[error("local bridge is unavailable")]
    Unavailable,
    #[error("local bridge rejected the binding: {0}")]
    Rejected(String),
    #[error("local bridge protocol mismatch")]
    ProtocolMismatch,
    #[error("local bridge transport failed")]
    Transport,
    #[error("local bridge returned an invalid frame")]
    InvalidFrame,
    #[error("local bridge is not authorized to hand over a Web peer")]
    Unauthorized,
}

impl ChannelError {
    /// Stable code for the adapter error mapping; never includes wire payloads.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Rejected(_) => "rejected",
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::Transport => "transport",
            Self::InvalidFrame => "invalid_frame",
            Self::Unauthorized => "unauthorized",
        }
    }
}

pub fn hello_mac(secret: &[u8], protocol: u32, hub_id: &str, nonce: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(format!("{BRIDGE_HMAC_DOMAIN}|hello|{protocol}|{hub_id}|{nonce}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

pub fn hello_ok_mac(
    secret: &[u8],
    protocol: u32,
    hub_id: &str,
    nonce: &str,
    registration_id: &str,
    instance_id: &str,
) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(
        format!(
            "{BRIDGE_HMAC_DOMAIN}|hello_ok|{protocol}|{hub_id}|{nonce}|{registration_id}|{instance_id}"
        )
        .as_bytes(),
    );
    hex::encode(mac.finalize().into_bytes())
}

/// Verified live bridge identity for one incarnation.
#[derive(Clone, Debug)]
pub struct HelloOk {
    pub protocol: u32,
    pub registration_id: String,
    pub instance_id: String,
    pub profile: String,
    pub bridge_version: String,
    pub dsh_version: String,
    pub pid: u32,
    pub started_at_unix_ms: i64,
    pub features: Vec<BridgeFeature>,
    pub enrolled: bool,
}

impl HelloOk {
    pub fn has(&self, feature: BridgeFeature) -> bool {
        self.features.contains(&feature)
    }
}

pub struct LocalChannel {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    hello: HelloOk,
    next_id: u64,
}

impl LocalChannel {
    /// Open and authenticate one channel for `hub_id`. The announcement and its
    /// secret must live inside the owner-only instances directory.
    pub async fn connect(
        home: &Path,
        announcement: &Announcement,
        hub_id: &str,
    ) -> Result<Self, ChannelError> {
        if !announcement.is_protocol_compatible() {
            return Err(ChannelError::ProtocolMismatch);
        }
        let secret = read_channel_secret(announcement, home).ok_or(ChannelError::Unauthorized)?;
        let addr = announcement
            .addr
            .parse::<std::net::SocketAddr>()
            .map_err(|_| ChannelError::InvalidFrame)?;
        if !addr.ip().is_loopback() {
            return Err(ChannelError::Unauthorized);
        }
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| ChannelError::Unavailable)?
            .map_err(|_| ChannelError::Unavailable)?;
        stream.set_nodelay(true).ok();
        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let mut nonce_bytes = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rng(), &mut nonce_bytes);
        let nonce = hex::encode(nonce_bytes);
        let mac = hello_mac(&secret, announcement.protocol, hub_id, &nonce);
        let hello = ChannelRequest::Hello {
            protocol: announcement.protocol,
            hub_id: hub_id.to_string(),
            nonce: nonce.clone(),
            mac,
        };
        write_frame(&mut writer, &hello).await?;

        let reply = read_frame(&mut reader).await?;
        match reply {
            ChannelMessage::HelloOk {
                protocol,
                server_mac,
                registration_id,
                instance_id,
                profile,
                bridge_version,
                dsh_version,
                pid,
                started_at_unix_ms,
                features,
                enrolled,
            } => {
                if protocol != crate::protocol::BRIDGE_PROTOCOL {
                    return Err(ChannelError::ProtocolMismatch);
                }
                if profile != announcement.profile
                    || registration_id != announcement.registration_id
                    || instance_id != announcement.instance_id
                {
                    return Err(ChannelError::Rejected(
                        "announcement and live handshake disagree".into(),
                    ));
                }
                let expected = hello_ok_mac(
                    &secret,
                    protocol,
                    hub_id,
                    &nonce,
                    &registration_id,
                    &instance_id,
                );
                if !constant_time_eq(expected.as_bytes(), server_mac.as_bytes()) {
                    return Err(ChannelError::Unauthorized);
                }
                Ok(Self {
                    reader,
                    writer,
                    hello: HelloOk {
                        protocol,
                        registration_id,
                        instance_id,
                        profile,
                        bridge_version,
                        dsh_version,
                        pid,
                        started_at_unix_ms,
                        features,
                        enrolled,
                    },
                    next_id: 1,
                })
            }
            ChannelMessage::Error { code, message } => Err(ChannelError::Rejected(format!(
                "{code}: {}",
                sanitize(&message)
            ))),
            _ => Err(ChannelError::InvalidFrame),
        }
    }

    /// Verify the running build without enrolling a new Hub or exposing a Web peer.
    pub async fn probe_health(
        home: &Path,
        announcement: &Announcement,
        hub_id: &str,
        build_id: &str,
    ) -> bool {
        async fn probe(
            home: &Path,
            announcement: &Announcement,
            hub_id: &str,
            build_id: &str,
        ) -> Option<bool> {
            let secret = read_channel_secret(announcement, home)?;
            let address: std::net::SocketAddr = announcement.addr.parse().ok()?;
            if !address.ip().is_loopback() || !announcement.is_protocol_compatible() {
                return None;
            }
            let stream = TcpStream::connect(address).await.ok()?;
            let (reader, mut writer) = stream.into_split();
            let nonce = hex::encode(rand::random::<[u8; 32]>());
            let protocol = announcement.protocol;
            let mac = hello_mac(&secret, protocol, hub_id, &format!("health:{nonce}"));
            let request = serde_json::json!({
                "type": "health", "hub_id": hub_id, "protocol": protocol, "nonce": nonce, "mac": mac,
            });
            write_frame(&mut writer, &request).await.ok()?;
            let ChannelMessage::HealthOk {
                build_id: actual,
                ready,
                server_mac,
            } = read_frame(&mut BufReader::new(reader)).await.ok()?
            else {
                return None;
            };
            let expected = hello_ok_mac(
                &secret,
                protocol,
                hub_id,
                &format!("health:{nonce}:{build_id}:{ready}"),
                &announcement.registration_id,
                &announcement.instance_id,
            );
            Some(
                ready
                    && actual == build_id
                    && constant_time_eq(expected.as_bytes(), server_mac.as_bytes()),
            )
        }
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            probe(home, announcement, hub_id, build_id),
        )
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
    }

    pub fn hello(&self) -> &HelloOk {
        &self.hello
    }

    pub async fn request(&mut self, op: ChannelOp) -> Result<serde_json::Value, ChannelError> {
        let id = self.next_id;
        self.next_id += 1;
        write_frame(&mut self.writer, &ChannelRequest::Request { id, op }).await?;
        loop {
            match read_frame(&mut self.reader).await? {
                ChannelMessage::Response {
                    id: response_id,
                    ok,
                    result,
                    error,
                } if response_id == id => {
                    if ok {
                        return Ok(result.unwrap_or(serde_json::Value::Null));
                    }
                    let error = error.ok_or(ChannelError::InvalidFrame)?;
                    return Err(ChannelError::Rejected(format!(
                        "{}: {}",
                        error.code,
                        sanitize(&error.message)
                    )));
                }
                // An event may interleave with a response; a short request does
                // not consume the subscription, so ignore it here.
                ChannelMessage::Event { .. } => continue,
                ChannelMessage::Error { code, message } => {
                    return Err(ChannelError::Rejected(format!(
                        "{code}: {}",
                        sanitize(&message)
                    )))
                }
                _ => return Err(ChannelError::InvalidFrame),
            }
        }
    }

    pub async fn web_peer(&mut self) -> Result<WebPeer, ChannelError> {
        let value = self.request(ChannelOp::WebPeer).await?;
        let peer: WebPeer =
            serde_json::from_value(value).map_err(|_| ChannelError::InvalidFrame)?;
        if peer.url.len() > 4096
            || peer.origin.len() > 2048
            || !peer.url.starts_with("http://") && !peer.url.starts_with("https://")
        {
            return Err(ChannelError::InvalidFrame);
        }
        // A peer handoff may only name this exact live incarnation.
        if peer.instance_id != self.hello.instance_id
            || peer.registration_id != self.hello.registration_id
            || peer.profile != self.hello.profile
        {
            return Err(ChannelError::Rejected(
                "Web peer does not belong to this live bridge".into(),
            ));
        }
        Ok(peer)
    }

    pub async fn approvals(&mut self) -> Result<Vec<ApprovalNotice>, ChannelError> {
        let value = self.request(ChannelOp::ApprovalsList).await?;
        serde_json::from_value(value).map_err(|_| ChannelError::InvalidFrame)
    }

    pub async fn decide(
        &mut self,
        native_id: &str,
        native_guard: &str,
        version: i64,
        decision: DecisionWire,
    ) -> Result<DecisionResult, ChannelError> {
        let value = self
            .request(ChannelOp::ApprovalsDecide {
                native_id: native_id.to_string(),
                native_guard: native_guard.to_string(),
                version,
                decision,
            })
            .await?;
        serde_json::from_value(value).map_err(|_| ChannelError::InvalidFrame)
    }

    pub async fn revoke(&mut self) -> Result<(), ChannelError> {
        self.request(ChannelOp::Revoke).await.map(|_| ())
    }

    /// Turn this channel into an approvals subscription. The plugin replies
    /// first, then streams `ApprovalRequested`/`ApprovalResolved` events.
    pub async fn subscribe(mut self) -> Result<ApprovalSubscription, ChannelError> {
        self.request(ChannelOp::SubscribeApprovals).await?;
        Ok(ApprovalSubscription {
            reader: self.reader,
            // Keep the write half alive for the lifetime of the subscription.
            // Dropping it half-closes the socket and lets a bridge that watches
            // for client disconnects drop the long-lived approval stream.
            _writer: self.writer,
            hello: self.hello,
            pending: String::new(),
        })
    }
}

/// One poll of an approval subscription.
#[derive(Clone, Debug)]
pub enum SubscriptionPoll {
    /// One approval event.
    Event(ChannelEvent),
    /// The idle window elapsed with the channel still open. Approvals are
    /// silent until a tool asks; this is a keepalive, not a close.
    Idle,
    /// The bridge closed the subscription. The caller must resubscribe.
    Closed,
}

pub struct ApprovalSubscription {
    reader: BufReader<OwnedReadHalf>,
    _writer: OwnedWriteHalf,
    hello: HelloOk,
    /// Bytes of a frame already read. A timeout may interrupt a frame in the
    /// middle of a line; buffering here keeps the next poll framed correctly.
    pending: String,
}

impl ApprovalSubscription {
    pub fn hello(&self) -> &HelloOk {
        &self.hello
    }

    /// Poll the subscription once. An idle period is reported as
    /// [`SubscriptionPoll::Idle`] because approvals legitimately stay silent
    /// for a long time; only a closed socket ends the subscription.
    pub async fn next_event(&mut self) -> Result<SubscriptionPoll, ChannelError> {
        loop {
            if let Some(index) = self.pending.find('\n') {
                let line: String = self.pending.drain(..=index).collect();
                return decode_subscription_frame(&line);
            }
            if self.pending.len() > MAX_CHANNEL_FRAME {
                return Err(ChannelError::InvalidFrame);
            }
            match tokio::time::timeout(READ_TIMEOUT, self.reader.read_line(&mut self.pending)).await
            {
                // The window elapsed with nothing to read. The socket is still
                // open; report an idle poll instead of a channel close so a
                // quiet approval stream is not torn down.
                Err(_elapsed) => return Ok(SubscriptionPoll::Idle),
                // A dead or reset socket ends the subscription; the caller
                // resubscribes to the same live incarnation.
                Ok(Err(_error)) => return Ok(SubscriptionPoll::Closed),
                Ok(Ok(0)) => {
                    return if self.pending.is_empty() {
                        Ok(SubscriptionPoll::Closed)
                    } else {
                        Err(ChannelError::InvalidFrame)
                    }
                }
                Ok(Ok(_read)) => continue,
            }
        }
    }
}

fn decode_subscription_frame(line: &str) -> Result<SubscriptionPoll, ChannelError> {
    if line.len() > MAX_CHANNEL_FRAME {
        return Err(ChannelError::InvalidFrame);
    }
    let message: ChannelMessage =
        serde_json::from_str(line).map_err(|_| ChannelError::InvalidFrame)?;
    match message {
        ChannelMessage::Event { event } => Ok(SubscriptionPoll::Event(event)),
        ChannelMessage::Error { code, message } => Err(ChannelError::Rejected(format!(
            "{code}: {}",
            sanitize(&message)
        ))),
        // A response or any other frame is not an approval event and does not
        // mean the bridge closed the stream; keep polling.
        _ => Ok(SubscriptionPoll::Idle),
    }
}

async fn write_frame<W: tokio::io::AsyncWrite + Unpin, T: serde::Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<(), ChannelError> {
    let mut line = serde_json::to_vec(value).map_err(|_| ChannelError::InvalidFrame)?;
    if line.len() > MAX_CHANNEL_FRAME {
        return Err(ChannelError::InvalidFrame);
    }
    line.push(b'\n');
    writer
        .write_all(&line)
        .await
        .map_err(|_| ChannelError::Transport)?;
    writer.flush().await.map_err(|_| ChannelError::Transport)
}

async fn read_frame<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<ChannelMessage, ChannelError> {
    let mut line = String::new();
    let read = tokio::time::timeout(READ_TIMEOUT, reader.read_line(&mut line))
        .await
        .map_err(|_| ChannelError::Transport)?
        .map_err(|_| ChannelError::Transport)?;
    if read == 0 {
        return Err(ChannelError::Transport);
    }
    if line.len() > MAX_CHANNEL_FRAME {
        return Err(ChannelError::InvalidFrame);
    }
    serde_json::from_str(&line).map_err(|_| ChannelError::InvalidFrame)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut different = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        different |= a ^ b;
    }
    different == 0
}

/// Remove likely credential material before a plugin-supplied message reaches a
/// diagnostic. The adapter never puts a URL or cookie in an error by itself.
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(240));
    let mut after_cookie_marker = false;
    for token in text.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        let sensitive = token.contains("token=")
            || lower.starts_with("cookie:")
            || after_cookie_marker
            || lower.starts_with("session=")
            || lower.starts_with("authorization:");
        after_cookie_marker = lower.starts_with("cookie:");
        if sensitive {
            out.push_str("[redacted]");
        } else {
            out.push_str(token);
        }
        out.push(' ');
        if out.len() >= 240 {
            break;
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_macs_change_with_every_field() {
        let secret = b"0123456789abcdef";
        let base = hello_mac(secret, 1, "hub", "nonce");
        assert_ne!(base, hello_mac(secret, 2, "hub", "nonce"));
        assert_ne!(base, hello_mac(secret, 1, "other", "nonce"));
        assert_eq!(base.len(), 64);
        let ok = hello_ok_mac(secret, 1, "hub", "nonce", "reg", "inst");
        assert_ne!(ok, base);
    }

    #[test]
    fn sanitize_removes_tokens_and_cookies() {
        let text = "connect http://127.0.0.1:1/?token=SECRET Cookie: session=SECRET";
        let clean = sanitize(text);
        assert!(!clean.contains("SECRET"));
        assert!(clean.contains("[redacted]"));
    }

    #[test]
    fn constant_time_eq_is_strict() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    const SECRET_HEX: &str = "abababababababababababababababababababababababababababababababab";

    fn secret_bytes() -> Vec<u8> {
        hex::decode(SECRET_HEX).unwrap()
    }

    fn announcement(addr: std::net::SocketAddr, protocol: u32) -> Announcement {
        Announcement {
            protocol,
            bridge_version: "1.0.0".into(),
            build_id: None,
            dsh_version: "0.2.2-rc.1".into(),
            profile: "web".into(),
            registration_id: "reg".into(),
            instance_id: "inst".into(),
            pid: 7,
            started_at_unix_ms: 1,
            addr: addr.to_string(),
            features: vec![],
        }
    }

    fn write_state(home: &Path, announcement: &Announcement) {
        crate::paths::write_private_file(
            announcement.announce_path(home).unwrap().as_path(),
            &serde_json::to_vec(announcement).unwrap(),
        )
        .unwrap();
        crate::paths::write_private_file(
            announcement.secret_path(home).unwrap().as_path(),
            SECRET_HEX.as_bytes(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn health_probe_requires_the_expected_authenticated_running_build() {
        let home = tempfile::tempdir().unwrap();
        for (build, ready, valid_mac, expected) in [
            ("expected", true, true, true),
            ("stale", true, true, false),
            ("expected", false, true, false),
            ("expected", true, false, false),
        ] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let announcement = announcement(
                listener.local_addr().unwrap(),
                crate::protocol::BRIDGE_PROTOCOL,
            );
            write_state(home.path(), &announcement);
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let mut request = String::new();
                BufReader::new(reader)
                    .read_line(&mut request)
                    .await
                    .unwrap();
                let request: serde_json::Value = serde_json::from_str(&request).unwrap();
                assert_eq!(request["type"], "health");
                assert_eq!(request["hub_id"], "hub");
                let nonce = request["nonce"].as_str().unwrap();
                let protocol = crate::protocol::BRIDGE_PROTOCOL;
                let secret = secret_bytes();
                assert_eq!(
                    request["mac"],
                    hello_mac(&secret, protocol, "hub", &format!("health:{nonce}"))
                );
                let mac = if valid_mac {
                    hello_ok_mac(
                        &secret,
                        protocol,
                        "hub",
                        &format!("health:{nonce}:{build}:{ready}"),
                        "reg",
                        "inst",
                    )
                } else {
                    "invalid".to_string()
                };
                write_frame(
                    &mut writer,
                    &ChannelMessage::HealthOk {
                        build_id: build.into(),
                        ready,
                        server_mac: mac,
                    },
                )
                .await
                .unwrap();
            });
            assert_eq!(
                LocalChannel::probe_health(home.path(), &announcement, "hub", "expected").await,
                expected
            );
            peer.await.unwrap();
        }
        let remote = announcement(
            "192.0.2.1:9999".parse().unwrap(),
            crate::protocol::BRIDGE_PROTOCOL,
        );
        write_state(home.path(), &remote);
        assert!(!LocalChannel::probe_health(home.path(), &remote, "hub", "expected").await);
    }

    enum Mode {
        Ok(Vec<String>),
        ErrorReply,
        BadMac,
        WrongProtocol,
        WrongIdentity,
        Close,
        Garbage,
        Huge,
    }

    async fn fake_bridge(mode: Mode) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            let hello: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
            let hub = hello
                .get("hub_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let nonce = hello
                .get("nonce")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let secret = secret_bytes();
            let hello_ok = |protocol: u32, mac: String, profile: &str| {
                format!(
                    "{}\n",
                    serde_json::json!({
                        "type": "hello_ok",
                        "protocol": protocol,
                        "server_mac": mac,
                        "registration_id": "reg",
                        "instance_id": "inst",
                        "profile": profile,
                        "bridge_version": "1.0.0",
                        "dsh_version": "0.2.2-rc.1",
                        "pid": 7,
                        "started_at_unix_ms": 1,
                        "features": [],
                        "enrolled": true,
                    })
                )
            };
            match mode {
                Mode::Close => {}
                Mode::Garbage => {
                    let _ = write_half.write_all(b"not json\n").await;
                }
                Mode::Huge => {
                    let _ = write_half
                        .write_all(format!("{}\n", "x".repeat(MAX_CHANNEL_FRAME + 1)).as_bytes())
                        .await;
                }
                Mode::ErrorReply => {
                    let _ = write_half
                        .write_all(b"{\"type\":\"error\",\"code\":\"denied\",\"message\":\"no\"}\n")
                        .await;
                }
                Mode::BadMac => {
                    let text = hello_ok(1, "00".repeat(32), "web");
                    let _ = write_half.write_all(text.as_bytes()).await;
                }
                Mode::WrongProtocol => {
                    let mac = hello_ok_mac(&secret, 0, hub, nonce, "reg", "inst");
                    let text = hello_ok(0, mac, "web");
                    let _ = write_half.write_all(text.as_bytes()).await;
                }
                Mode::WrongIdentity => {
                    let mac = hello_ok_mac(&secret, 1, hub, nonce, "reg", "inst");
                    let text = hello_ok(1, mac, "other");
                    let _ = write_half.write_all(text.as_bytes()).await;
                }
                Mode::Ok(lines) => {
                    let mac = hello_ok_mac(&secret, 1, hub, nonce, "reg", "inst");
                    let text = hello_ok(1, mac, "web");
                    let _ = write_half.write_all(text.as_bytes()).await;
                    for line in lines {
                        let _ = write_half.write_all(line.as_bytes()).await;
                    }
                }
            }
        });
        addr
    }

    async fn connect_error(mode: Mode) -> ChannelError {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let addr = fake_bridge(mode).await;
        let announcement = announcement(addr, crate::protocol::BRIDGE_PROTOCOL);
        write_state(home, &announcement);
        LocalChannel::connect(home, &announcement, "hub")
            .await
            .err()
            .unwrap()
    }

    async fn channel_with(lines: Vec<String>) -> (tempfile::TempDir, LocalChannel) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let addr = fake_bridge(Mode::Ok(lines)).await;
        let announcement = announcement(addr, crate::protocol::BRIDGE_PROTOCOL);
        write_state(home, &announcement);
        let channel = LocalChannel::connect(home, &announcement, "hub")
            .await
            .unwrap();
        (temp, channel)
    }

    fn response(id: u64, result: serde_json::Value) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "response", "id": id, "ok": true, "result": result})
        )
    }

    fn web_peer(profile: &str, registration: &str, instance: &str) -> serde_json::Value {
        serde_json::json!({
            "url": "http://127.0.0.1:9/?token=t",
            "origin": "http://127.0.0.1:9",
            "profile": profile,
            "instance_id": instance,
            "registration_id": registration,
            "bridge_version": "1.0.0",
            "dsh_version": "0.2.2-rc.1",
        })
    }

    #[tokio::test]
    async fn connect_rejects_protocol_secret_address_and_transport_failures() {
        let temp = tempfile::tempdir().unwrap();
        let incompatible = announcement("127.0.0.1:9".parse().unwrap(), 0);
        assert!(matches!(
            LocalChannel::connect(temp.path(), &incompatible, "hub")
                .await
                .err()
                .unwrap(),
            ChannelError::ProtocolMismatch
        ));

        let mut announcement = announcement("127.0.0.1:9".parse().unwrap(), 1);
        assert!(matches!(
            LocalChannel::connect(temp.path(), &announcement, "hub")
                .await
                .err()
                .unwrap(),
            ChannelError::Unauthorized
        ));

        announcement.addr = "not-an-address".into();
        crate::paths::write_private_file(
            announcement.secret_path(temp.path()).unwrap().as_path(),
            SECRET_HEX.as_bytes(),
        )
        .unwrap();
        assert!(matches!(
            LocalChannel::connect(temp.path(), &announcement, "hub")
                .await
                .err()
                .unwrap(),
            ChannelError::InvalidFrame
        ));

        announcement.addr = "0.0.0.0:9".into();
        assert!(matches!(
            LocalChannel::connect(temp.path(), &announcement, "hub")
                .await
                .err()
                .unwrap(),
            ChannelError::Unauthorized
        ));

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        announcement.addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        assert!(matches!(
            LocalChannel::connect(temp.path(), &announcement, "hub")
                .await
                .err()
                .unwrap(),
            ChannelError::Unavailable
        ));
    }

    #[tokio::test]
    async fn connect_maps_bad_replies_to_stable_errors() {
        assert!(matches!(
            connect_error(Mode::Close).await,
            ChannelError::Transport
        ));
        assert!(matches!(
            connect_error(Mode::Garbage).await,
            ChannelError::InvalidFrame
        ));
        assert!(matches!(
            connect_error(Mode::Huge).await,
            ChannelError::InvalidFrame
        ));
        match connect_error(Mode::ErrorReply).await {
            ChannelError::Rejected(detail) => assert!(detail.contains("denied")),
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            connect_error(Mode::BadMac).await,
            ChannelError::Unauthorized
        ));
        assert!(matches!(
            connect_error(Mode::WrongProtocol).await,
            ChannelError::ProtocolMismatch
        ));
        assert!(matches!(
            connect_error(Mode::WrongIdentity).await,
            ChannelError::Rejected(_)
        ));
    }

    #[tokio::test]
    async fn connect_returns_the_verified_identity() {
        let (_temp, channel) = channel_with(vec![]).await;
        assert_eq!(channel.hello().registration_id, "reg");
        assert_eq!(channel.hello().instance_id, "inst");
        assert_eq!(channel.hello().profile, "web");
        assert_eq!(channel.hello().pid, 7);
        assert_eq!(channel.hello().bridge_version, "1.0.0");
    }

    #[tokio::test]
    async fn requests_ignore_interleaved_events_and_map_errors() {
        let event = format!(
            "{}\n",
            serde_json::json!({"type": "event", "event": {"event": "approval_resolved", "native_id": "n"}})
        );
        let mut channel = {
            let (_temp, channel) =
                channel_with(vec![event, response(1, serde_json::json!({"x": 1}))]).await;
            channel
        };
        let value = channel.request(ChannelOp::Ping).await.unwrap();
        assert_eq!(value["x"], 1);

        let error = format!(
            "{}\n",
            serde_json::json!({"type": "error", "code": "denied", "message": "no"})
        );
        let (_temp, mut channel) = channel_with(vec![error]).await;
        match channel.request(ChannelOp::Ping).await.unwrap_err() {
            ChannelError::Rejected(detail) => assert!(detail.contains("denied")),
            other => panic!("unexpected {other:?}"),
        }

        let failed = format!(
            "{}\n",
            serde_json::json!({"type": "response", "id": 1, "ok": false, "error": {"code": "x", "message": "y"}})
        );
        let (_temp, mut channel) = channel_with(vec![failed]).await;
        assert!(matches!(
            channel.request(ChannelOp::Ping).await.unwrap_err(),
            ChannelError::Rejected(_)
        ));

        let missing_error = format!(
            "{}\n",
            serde_json::json!({"type": "response", "id": 1, "ok": false})
        );
        let (_temp, mut channel) = channel_with(vec![missing_error]).await;
        assert!(matches!(
            channel.request(ChannelOp::Ping).await.unwrap_err(),
            ChannelError::InvalidFrame
        ));

        let (_temp, mut channel) = channel_with(vec![response(9, serde_json::json!(null))]).await;
        assert!(matches!(
            channel.request(ChannelOp::Ping).await.unwrap_err(),
            ChannelError::InvalidFrame
        ));

        let (_temp, mut channel) = channel_with(vec!["not json\n".into()]).await;
        assert!(matches!(
            channel.request(ChannelOp::Ping).await.unwrap_err(),
            ChannelError::InvalidFrame
        ));
    }

    #[tokio::test]
    async fn web_peer_accepts_only_the_live_incarnation() {
        let good = web_peer("web", "reg", "inst");
        let (_temp, mut channel) = channel_with(vec![response(1, good.clone())]).await;
        let peer = channel.web_peer().await.unwrap();
        assert_eq!(peer.instance_id, "inst");

        for bad in [
            web_peer("other", "reg", "inst"),
            web_peer("web", "other", "inst"),
            web_peer("web", "reg", "other"),
        ] {
            let (_temp, mut channel) = channel_with(vec![response(1, bad)]).await;
            assert!(matches!(
                channel.web_peer().await.unwrap_err(),
                ChannelError::Rejected(_)
            ));
        }

        let mut too_long = good.clone();
        too_long["url"] = serde_json::Value::String(format!("http://x/{}", "a".repeat(4096)));
        let (_temp, mut channel) = channel_with(vec![response(1, too_long)]).await;
        assert!(matches!(
            channel.web_peer().await.unwrap_err(),
            ChannelError::InvalidFrame
        ));

        let mut long_origin = good.clone();
        long_origin["origin"] = serde_json::Value::String("o".repeat(2049));
        let (_temp, mut channel) = channel_with(vec![response(1, long_origin)]).await;
        assert!(matches!(
            channel.web_peer().await.unwrap_err(),
            ChannelError::InvalidFrame
        ));

        let mut wrong_scheme = good;
        wrong_scheme["url"] = serde_json::Value::String("ftp://127.0.0.1/".into());
        let (_temp, mut channel) = channel_with(vec![response(1, wrong_scheme)]).await;
        assert!(matches!(
            channel.web_peer().await.unwrap_err(),
            ChannelError::InvalidFrame
        ));
    }

    #[tokio::test]
    async fn approvals_decide_and_revoke_parse_their_results() {
        let notice = serde_json::json!({
            "native_id": "n", "session_id": "s", "tool_name": "bash",
            "call_id": "c", "reason": "r", "version": 1,
            "expires_at_unix_ms": 1, "native_guard": "g",
        });
        let (_temp, mut channel) =
            channel_with(vec![response(1, serde_json::json!([notice]))]).await;
        let approvals = channel.approvals().await.unwrap();
        assert_eq!(approvals.len(), 1);
        assert_eq!(approvals[0].native_id, "n");

        let (_temp, mut channel) = channel_with(vec![response(1, serde_json::json!(5))]).await;
        assert!(matches!(
            channel.approvals().await.unwrap_err(),
            ChannelError::InvalidFrame
        ));

        let receipt = serde_json::json!({
            "native_id": "n", "decision": "approve", "winner": "phone",
            "settled_at_unix_ms": 1, "request_version": 1, "request_guard": "g",
            "plugin_instance": "inst", "audit_id": "a1", "receipt_id": "r1",
        });
        let (_temp, mut channel) = channel_with(vec![response(
            1,
            serde_json::json!({"outcome": "confirmed", "receipt": receipt}),
        )])
        .await;
        let result = channel
            .decide("n", "g", 1, DecisionWire::Approve)
            .await
            .unwrap();
        assert!(matches!(
            result,
            crate::protocol::DecisionResult::Confirmed { .. }
        ));

        let (_temp, mut channel) = channel_with(vec![response(1, serde_json::json!("bad"))]).await;
        assert!(matches!(
            channel
                .decide("n", "g", 1, DecisionWire::Approve)
                .await
                .unwrap_err(),
            ChannelError::InvalidFrame
        ));

        let (_temp, mut channel) = channel_with(vec![response(1, serde_json::json!({}))]).await;
        channel.revoke().await.unwrap();
    }

    #[tokio::test]
    async fn subscriptions_surface_events_and_close_cleanly() {
        let subscribe = response(1, serde_json::json!({"subscribed": true}));
        let event = format!(
            "{}\n",
            serde_json::json!({"type": "event", "event": {"event": "approval_resolved", "native_id": "n"}})
        );
        let (_temp, channel) = channel_with(vec![subscribe.clone(), event]).await;
        let mut subscription = channel.subscribe().await.unwrap();
        assert_eq!(subscription.hello().instance_id, "inst");
        assert!(matches!(
            subscription.next_event().await.unwrap(),
            SubscriptionPoll::Event(ChannelEvent::ApprovalResolved { native_id }) if native_id == "n"
        ));
        assert!(matches!(
            subscription.next_event().await.unwrap(),
            SubscriptionPoll::Closed
        ));

        let error = format!(
            "{}\n",
            serde_json::json!({"type": "error", "code": "x", "message": "y"})
        );
        let (_temp, channel) = channel_with(vec![subscribe.clone(), error]).await;
        let mut subscription = channel.subscribe().await.unwrap();
        assert!(matches!(
            subscription.next_event().await.unwrap_err(),
            ChannelError::Rejected(_)
        ));

        // An unexpected frame is not a close: a subscription stays pollable.
        let (_temp, channel) = channel_with(vec![
            subscribe.clone(),
            response(2, serde_json::json!(null)),
        ])
        .await;
        let mut subscription = channel.subscribe().await.unwrap();
        assert!(matches!(
            subscription.next_event().await.unwrap(),
            SubscriptionPoll::Idle
        ));

        let (_temp, channel) = channel_with(vec![subscribe, "not json\n".into()]).await;
        let mut subscription = channel.subscribe().await.unwrap();
        assert!(matches!(
            subscription.next_event().await.unwrap_err(),
            ChannelError::InvalidFrame
        ));
    }

    #[tokio::test]
    async fn oversized_frames_and_empty_input_are_rejected() {
        let mut sink = Vec::new();
        assert!(matches!(
            write_frame(&mut sink, &"x".repeat(MAX_CHANNEL_FRAME + 1))
                .await
                .unwrap_err(),
            ChannelError::InvalidFrame
        ));

        let empty = b"";
        let mut reader = BufReader::new(&empty[..]);
        assert!(matches!(
            read_frame(&mut reader).await.unwrap_err(),
            ChannelError::Transport
        ));

        let huge = format!("{}\n", "x".repeat(MAX_CHANNEL_FRAME + 1));
        let bytes = huge.as_bytes();
        let mut reader = BufReader::new(bytes);
        assert!(matches!(
            read_frame(&mut reader).await.unwrap_err(),
            ChannelError::InvalidFrame
        ));
    }

    #[test]
    fn channel_error_codes_are_stable() {
        assert_eq!(ChannelError::Unavailable.code(), "unavailable");
        assert_eq!(ChannelError::Rejected("x".into()).code(), "rejected");
        assert_eq!(ChannelError::ProtocolMismatch.code(), "protocol_mismatch");
        assert_eq!(ChannelError::Transport.code(), "transport");
        assert_eq!(ChannelError::InvalidFrame.code(), "invalid_frame");
        assert_eq!(ChannelError::Unauthorized.code(), "unauthorized");
    }

    #[test]
    fn sanitize_truncates_and_redacts_credential_shapes() {
        let long = std::iter::repeat_n("token=xxxxxxxxxx", 100)
            .collect::<Vec<_>>()
            .join(" ");
        let clean = sanitize(&long);
        assert!(clean.len() <= 250);
        assert!(!clean.contains('x'));
        assert!(sanitize("Authorization: y").contains("[redacted]"));
        assert!(!sanitize("cookie: a=1").contains("a=1"));
    }
}
