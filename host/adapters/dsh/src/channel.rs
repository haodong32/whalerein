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
const READ_TIMEOUT: Duration = Duration::from_secs(10);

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
            hello: self.hello,
        })
    }
}

pub struct ApprovalSubscription {
    reader: BufReader<OwnedReadHalf>,
    hello: HelloOk,
}

impl ApprovalSubscription {
    pub fn hello(&self) -> &HelloOk {
        &self.hello
    }

    /// Next approval event, or `None` when the plugin closed the channel.
    pub async fn next_event(&mut self) -> Result<Option<ChannelEvent>, ChannelError> {
        let frame = tokio::time::timeout(READ_TIMEOUT, read_frame(&mut self.reader)).await;
        match frame {
            Err(_) => Ok(None),
            Ok(Err(ChannelError::Transport)) => Ok(None),
            Ok(Err(error)) => Err(error),
            Ok(Ok(ChannelMessage::Event { event })) => Ok(Some(event)),
            Ok(Ok(ChannelMessage::Error { code, message })) => Err(ChannelError::Rejected(
                format!("{code}: {}", sanitize(&message)),
            )),
            Ok(Ok(_)) => Ok(None),
        }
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
}
