//! Probe per-incarnation endpoints inside the owner-only runtime directory.

use std::io;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::{stream, StreamExt};
use whalerein_hub::AdapterError;

use crate::paths::{canonical_profile_path, valid_profile_id, valid_profile_name};
use crate::protocol::Initialize;
use crate::transport::Transport;

pub(crate) struct Instance {
    pub endpoint: String,
    pub hello: Initialize,
    pub rpc: Arc<Transport>,
}

#[cfg(unix)]
pub(crate) async fn instances(runtime: Option<&Path>) -> Result<Vec<Instance>, AdapterError> {
    let Some(runtime) = runtime else {
        return Ok(Vec::new());
    };
    match private_path(runtime, 0o700, |file| file.is_dir()) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(unsafe_runtime()),
    }
    let entries = std::fs::read_dir(runtime).map_err(|_| unsafe_runtime())?;
    let sockets: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sock"))
        .collect();
    Ok(stream::iter(sockets)
        .filter_map(|path| async move { path.to_str().map(|path| format!("unix://{path}")) })
        .map(|endpoint| async move { connect(runtime, &endpoint).await.ok() })
        .buffer_unordered(16)
        .filter_map(std::future::ready)
        .collect()
        .await)
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn instances(_runtime: Option<&Path>) -> Result<Vec<Instance>, AdapterError> {
    Ok(Vec::new())
}

#[cfg(unix)]
fn unsafe_runtime() -> AdapterError {
    AdapterError::AttachmentRejected(
        "DSH App Server runtime directory must be owned by this user with mode 0700".into(),
    )
}

#[cfg(unix)]
fn private_path(
    path: &Path,
    mode: u32,
    valid_type: impl FnOnce(std::fs::FileType) -> bool,
) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = path.symlink_metadata()?;
    if metadata.uid() == rustix::process::getuid().as_raw()
        && metadata.mode() & 0o7777 == mode
        && valid_type(metadata.file_type())
    {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe DSH endpoint",
        ))
    }
}

#[cfg(unix)]
pub(crate) async fn connect(runtime: &Path, endpoint: &str) -> Result<Instance, AdapterError> {
    use std::os::unix::fs::FileTypeExt;
    let path = endpoint
        .strip_prefix("unix://")
        .map(Path::new)
        .filter(|path| {
            path.is_absolute()
                && path.parent() == Some(runtime)
                && path.extension().is_some_and(|ext| ext == "sock")
        })
        .ok_or_else(|| {
            AdapterError::AttachmentRejected("invalid DSH App Server endpoint".into())
        })?;
    private_path(runtime, 0o700, |file| file.is_dir()).map_err(|_| unsafe_runtime())?;
    private_path(path, 0o600, |file| file.is_socket()).map_err(|_| {
        AdapterError::AttachmentRejected("DSH App Server socket is unavailable or unsafe".into())
    })?;
    let socket = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        tokio::net::UnixStream::connect(path),
    )
    .await
    .map_err(|_| AdapterError::Transport("DSH App Server connection timed out".into()))?
    .map_err(|_| {
        AdapterError::Transport("DSH App Server socket is not accepting connections".into())
    })?;
    if socket.peer_cred().ok().map(|peer| peer.uid()) != Some(rustix::process::getuid().as_raw()) {
        return Err(AdapterError::AttachmentRejected(
            "DSH App Server runs as another user".into(),
        ));
    }
    initialize(socket, endpoint).await
}

#[cfg(windows)]
pub(crate) async fn instances(runtime: Option<&Path>) -> Result<Vec<Instance>, AdapterError> {
    let Some(runtime) = runtime else {
        return Ok(Vec::new());
    };
    match dsh_app_server_pipe::OwnerAccess::current()
        .and_then(|owner| owner.check_directory(runtime))
    {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(unsafe_windows_runtime()),
    }
    let endpoints: Vec<_> = std::fs::read_dir(runtime)
        .map_err(|_| unsafe_windows_runtime())?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let id = name.to_str()?.strip_suffix(".pipe")?;
            dsh_app_server_pipe::valid_endpoint_id(id).then(|| format!("pipe://{id}"))
        })
        .collect();
    Ok(stream::iter(endpoints)
        .map(|endpoint| async move { connect(runtime, &endpoint).await.ok() })
        .buffer_unordered(16)
        .filter_map(std::future::ready)
        .collect()
        .await)
}

#[cfg(windows)]
fn unsafe_windows_runtime() -> AdapterError {
    AdapterError::AttachmentRejected(
        "DSH App Server runtime directory must be private to this Windows user".into(),
    )
}

#[cfg(windows)]
pub(crate) async fn connect(runtime: &Path, endpoint: &str) -> Result<Instance, AdapterError> {
    use dsh_app_server_pipe::{valid_endpoint_id, OwnerAccess, PIPE_BASE};
    use tokio::net::windows::named_pipe::ClientOptions;
    let id = endpoint
        .strip_prefix("pipe://")
        .filter(|id| valid_endpoint_id(id))
        .ok_or_else(|| {
            AdapterError::AttachmentRejected("invalid DSH App Server pipe endpoint".into())
        })?;
    let name = format!("{PIPE_BASE}{id}");
    let socket = {
        let owner = OwnerAccess::current().map_err(|_| unsafe_windows_runtime())?;
        owner
            .check_directory(runtime)
            .map_err(|_| unsafe_windows_runtime())?;
        let pointer = owner
            .read_pointer(&runtime.join(format!("{id}.pipe")))
            .map_err(|_| {
                AdapterError::AttachmentRejected(
                    "DSH App Server pipe pointer is unavailable or unsafe".into(),
                )
            })?;
        if pointer != name {
            return Err(AdapterError::AttachmentRejected(
                "invalid DSH App Server pipe pointer".into(),
            ));
        }
        let socket = ClientOptions::new().open(&name).map_err(|_| {
            AdapterError::Transport("DSH App Server pipe is not accepting connections".into())
        })?;
        owner.check_pipe(&socket).map_err(|_| {
            AdapterError::AttachmentRejected(
                "DSH App Server pipe is not private to this Windows user".into(),
            )
        })?;
        socket
    };
    initialize(socket, endpoint).await
}

async fn initialize(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    endpoint: &str,
) -> Result<Instance, AdapterError> {
    let (rpc, hello) = Transport::initialize(stream).await?;
    validate_initialize(&hello)?;
    Ok(Instance {
        endpoint: endpoint.into(),
        hello,
        rpc,
    })
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn connect(_runtime: &Path, _endpoint: &str) -> Result<Instance, AdapterError> {
    Err(AdapterError::Unsupported)
}

fn validate_initialize(hello: &Initialize) -> Result<(), AdapterError> {
    if !valid_profile_name(&hello.profile)
        || !valid_profile_id(&hello.profile_id)
        || hello.incarnation_id.len() != 32
        || !hello
            .incarnation_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        || !hello.dsh_home.is_absolute()
        || !hello.profile_dir.is_absolute()
        || canonical_profile_path(&hello.profile_dir).ok().as_ref() != Some(&hello.profile_dir)
    {
        return Err(AdapterError::Protocol(
            "invalid DSH App Server identity".into(),
        ));
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod windows_pipe_tests {
    use super::*;
    use crate::adapter::{DshAdapter, DshConfig};
    use dsh_app_server_pipe::{OwnerAccess, PIPE_BASE};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ServerOptions;
    use whalerein_hub::AgentAdapter;

    fn endpoint_id(path: &Path) -> String {
        let hash = hex::encode(Sha256::digest(path.as_os_str().as_encoded_bytes()));
        format!("{}-{}", &hash[..8], &hash[8..16])
    }

    #[tokio::test(flavor = "current_thread")]
    async fn windows_pipe_discovery_validates_pointer_acl_and_handshake() {
        let base = tempfile::tempdir().unwrap();
        let home = base.path().join("dsh");
        let profile = home.join("profiles").join("test");
        std::fs::create_dir_all(&profile).unwrap();
        let profile = dunce::canonicalize(&profile).unwrap();
        let canonical_home = dunce::canonicalize(&home).unwrap();
        let runtime = base.path().join("run");
        let owner = OwnerAccess::current().unwrap();
        owner.ensure_directory(&runtime).unwrap();
        let id = endpoint_id(&runtime);
        let pipe_name = format!("{PIPE_BASE}{id}");
        let listener = owner.create_pipe(&pipe_name, true).unwrap();
        owner
            .publish_pointer(&runtime.join(format!("{id}.pipe")), &pipe_name)
            .unwrap();
        let server = tokio::spawn(async move {
            listener.connect().await.unwrap();
            let mut wire = BufReader::new(listener);
            let mut request = String::new();
            wire.read_line(&mut request).await.unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["method"], "initialize");
            let response = json!({
                "jsonrpc": "2.0", "id": request["id"], "result": {
                    "protocol_version": 1, "server_version": "1.0.0", "profile": "test",
                    "profile_id": "12345678901234567890123456789012", "profile_dir": profile,
                    "dsh_home": canonical_home, "incarnation_id": "0123abcd123456789012345678901234",
                    "capabilities": ["session.list"],
                    "features": {"live_text": false, "live_reasoning": false, "tool_activity": false,
                      "conversation_notices": false, "attachments": false},
                },
            });
            wire.get_mut()
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        });

        let adapter = DshAdapter::with_runtime(
            DshConfig::new(base.path()).with_dsh_home(home),
            Some(runtime.clone()),
        )
        .unwrap();
        let found = adapter.discover().await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].endpoint.descriptor, format!("pipe://{id}"));
        assert_eq!(found[0].agent_key, "12345678901234567890123456789012");
        server.await.unwrap();
        assert!(instances(Some(&runtime)).await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn windows_pipe_refuses_unprotected_endpoint_and_mismatched_pointer() {
        let base = tempfile::tempdir().unwrap();
        let runtime = base.path().join("run");
        let owner = OwnerAccess::current().unwrap();
        owner.ensure_directory(&runtime).unwrap();
        let id = endpoint_id(&runtime);
        let pipe_name = format!("{PIPE_BASE}{id}");
        // This instance has the documented Windows default DACL.
        let _unprotected = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)
            .unwrap();
        owner
            .publish_pointer(&runtime.join(format!("{id}.pipe")), &pipe_name)
            .unwrap();
        assert!(matches!(
            connect(&runtime, &format!("pipe://{id}")).await,
            Err(AdapterError::AttachmentRejected(_))
        ));
        let other_id = "1234abcd-11111111";
        owner
            .publish_pointer(&runtime.join(format!("{other_id}.pipe")), &pipe_name)
            .unwrap();
        assert!(matches!(
            connect(&runtime, &format!("pipe://{other_id}")).await,
            Err(AdapterError::AttachmentRejected(_))
        ));
    }
}
