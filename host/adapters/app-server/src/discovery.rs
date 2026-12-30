//! Probe per-incarnation endpoints inside the owner-only runtime directory.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::{stream, StreamExt};
use whalerein_hub::AdapterError;

use crate::paths::{canonical_profile_path, valid_profile_id, valid_profile_name};

/// Windows named-pipe ownership helper. The crate keeps its historical
/// product-branded package name; the pipe prefix and executable name used by
/// the engine come from `ProductSpec`.
use crate::protocol::{Initialize, PROTOCOL_VERSION};
use crate::spec::ProductSpec;
use crate::transport::Transport;

pub(crate) struct Instance {
    pub endpoint: String,
    pub hello: Initialize,
    pub rpc: Arc<Transport>,
}

#[cfg(unix)]
pub(crate) async fn instances(
    spec: &ProductSpec,
    runtime: Option<&Path>,
) -> Result<Vec<Instance>, AdapterError> {
    let Some(runtime) = runtime else {
        return Ok(Vec::new());
    };
    match private_path(runtime, 0o700, |file| file.is_dir()) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(unsafe_runtime(spec.display_name)),
    }
    let entries = std::fs::read_dir(runtime).map_err(|_| unsafe_runtime(spec.display_name))?;
    let sockets: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sock"))
        .collect();
    Ok(stream::iter(sockets)
        .filter_map(|path| async move { path.to_str().map(|path| format!("unix://{path}")) })
        .map(|endpoint| async move { connect(spec, runtime, &endpoint).await.ok() })
        .buffer_unordered(16)
        .filter_map(std::future::ready)
        .collect()
        .await)
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn instances(
    _spec: &ProductSpec,
    _runtime: Option<&Path>,
) -> Result<Vec<Instance>, AdapterError> {
    Ok(Vec::new())
}

#[cfg(unix)]
fn unsafe_runtime(display_name: &str) -> AdapterError {
    AdapterError::AttachmentRejected(format!(
        "{display_name} App Server runtime directory must be owned by this user with mode 0700"
    ))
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
            "unsafe App Server endpoint",
        ))
    }
}

#[cfg(unix)]
pub(crate) async fn connect_any(
    spec: &ProductSpec,
    runtimes: &[PathBuf],
    endpoint: &str,
) -> Result<Instance, AdapterError> {
    let display = spec.display_name;
    let path = endpoint.strip_prefix("unix://").map(Path::new);
    if let Some(runtime) = path.and_then(|path| {
        runtimes
            .iter()
            .find(|runtime| path.parent() == Some(runtime.as_path()))
    }) {
        return connect(spec, runtime, endpoint).await;
    }
    Err(AdapterError::AttachmentRejected(format!(
        "invalid {display} App Server endpoint"
    )))
}

#[cfg(unix)]
pub(crate) async fn connect(
    spec: &ProductSpec,
    runtime: &Path,
    endpoint: &str,
) -> Result<Instance, AdapterError> {
    use std::os::unix::fs::FileTypeExt;
    let display = spec.display_name;
    let path = endpoint
        .strip_prefix("unix://")
        .map(Path::new)
        .filter(|path| {
            path.is_absolute()
                && path.parent() == Some(runtime)
                && path.extension().is_some_and(|ext| ext == "sock")
        })
        .ok_or_else(|| {
            AdapterError::AttachmentRejected(format!("invalid {display} App Server endpoint"))
        })?;
    private_path(runtime, 0o700, |file| file.is_dir()).map_err(|_| unsafe_runtime(display))?;
    private_path(path, 0o600, |file| file.is_socket()).map_err(|_| {
        AdapterError::AttachmentRejected(format!(
            "{display} App Server socket is unavailable or unsafe"
        ))
    })?;
    let socket = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        tokio::net::UnixStream::connect(path),
    )
    .await
    .map_err(|_| AdapterError::Transport("App Server connection timed out".into()))?
    .map_err(|_| {
        AdapterError::Transport("App Server socket is not accepting connections".into())
    })?;
    if socket.peer_cred().ok().map(|peer| peer.uid()) != Some(rustix::process::getuid().as_raw()) {
        return Err(AdapterError::AttachmentRejected(format!(
            "{display} App Server runs as another user"
        )));
    }
    initialize(spec, socket, endpoint).await
}

#[cfg(windows)]
pub(crate) async fn instances(
    spec: &ProductSpec,
    runtime: Option<&Path>,
) -> Result<Vec<Instance>, AdapterError> {
    let Some(runtime) = runtime else {
        return Ok(Vec::new());
    };
    match dsh_app_server_pipe::OwnerAccess::current()
        .and_then(|owner| owner.check_directory(runtime))
    {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(unsafe_windows_runtime(spec.display_name)),
    }
    let endpoints: Vec<_> = std::fs::read_dir(runtime)
        .map_err(|_| unsafe_windows_runtime(spec.display_name))?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let id = name.to_str()?.strip_suffix(".pipe")?;
            dsh_app_server_pipe::valid_endpoint_id(id).then(|| format!("pipe://{id}"))
        })
        .collect();
    Ok(stream::iter(endpoints)
        .map(|endpoint| async move { connect(spec, runtime, &endpoint).await.ok() })
        .buffer_unordered(16)
        .filter_map(std::future::ready)
        .collect()
        .await)
}

#[cfg(windows)]
fn unsafe_windows_runtime(display_name: &str) -> AdapterError {
    AdapterError::AttachmentRejected(format!(
        "{display_name} App Server runtime directory must be private to this Windows user"
    ))
}

#[cfg(windows)]
pub(crate) async fn connect_any(
    spec: &ProductSpec,
    runtimes: &[PathBuf],
    endpoint: &str,
) -> Result<Instance, AdapterError> {
    use dsh_app_server_pipe::valid_endpoint_id;
    let display = spec.display_name;
    let id = endpoint
        .strip_prefix("pipe://")
        .filter(|id| valid_endpoint_id(id))
        .ok_or_else(|| {
            AdapterError::AttachmentRejected(format!("invalid {display} App Server pipe endpoint"))
        })?;
    let pointer_name = format!("{id}.pipe");
    if let Some(runtime) = runtimes
        .iter()
        .find(|runtime| runtime.join(&pointer_name).exists())
    {
        return connect(spec, runtime, endpoint).await;
    }
    let primary = runtimes.first().ok_or(AdapterError::Unsupported)?;
    connect(spec, primary, endpoint).await
}

#[cfg(windows)]
pub(crate) async fn connect(
    spec: &ProductSpec,
    runtime: &Path,
    endpoint: &str,
) -> Result<Instance, AdapterError> {
    use dsh_app_server_pipe::{valid_endpoint_id, OwnerAccess};
    use tokio::net::windows::named_pipe::ClientOptions;
    let display = spec.display_name;
    let id = endpoint
        .strip_prefix("pipe://")
        .filter(|id| valid_endpoint_id(id))
        .ok_or_else(|| {
            AdapterError::AttachmentRejected(format!("invalid {display} App Server pipe endpoint"))
        })?;
    let name = format!("{}{id}", spec.pipe_base);
    let socket = {
        let owner = OwnerAccess::current().map_err(|_| unsafe_windows_runtime(display))?;
        owner
            .check_directory(runtime)
            .map_err(|_| unsafe_windows_runtime(display))?;
        let pointer = owner
            .read_pointer(&runtime.join(format!("{id}.pipe")))
            .map_err(|_| {
                AdapterError::AttachmentRejected(format!(
                    "{display} App Server pipe pointer is unavailable or unsafe"
                ))
            })?;
        if pointer != name {
            return Err(AdapterError::AttachmentRejected(format!(
                "invalid {display} App Server pipe pointer"
            )));
        }
        let socket = ClientOptions::new().open(&name).map_err(|_| {
            AdapterError::Transport("App Server pipe is not accepting connections".into())
        })?;
        owner.check_pipe(&socket).map_err(|_| {
            AdapterError::AttachmentRejected(format!(
                "{display} App Server pipe is not private to this Windows user"
            ))
        })?;
        socket
    };
    initialize(spec, socket, endpoint).await
}

async fn initialize(
    spec: &ProductSpec,
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    endpoint: &str,
) -> Result<Instance, AdapterError> {
    let (rpc, hello) = Transport::initialize(stream).await?;
    validate_initialize(spec, &hello)?;
    Ok(Instance {
        endpoint: endpoint.into(),
        hello,
        rpc,
    })
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn connect_any(
    _spec: &ProductSpec,
    _runtimes: &[PathBuf],
    _endpoint: &str,
) -> Result<Instance, AdapterError> {
    Err(AdapterError::Unsupported)
}

fn validate_initialize(spec: &ProductSpec, hello: &Initialize) -> Result<(), AdapterError> {
    // Stale App Servers are rejected here: a pre-v1 handshake cannot even
    // deserialize into `Initialize`, and a v1-era payload from another product
    // (or another wire projection) must not be attached to this adapter.
    if hello.protocol_version != PROTOCOL_VERSION
        || hello.product != spec.product
        || hello.projection != spec.projection
    {
        return Err(AdapterError::Protocol(
            "App Server protocol mismatch".into(),
        ));
    }
    if hello.display_name.trim().is_empty() || hello.product_version.as_deref() == Some("") {
        return Err(AdapterError::Protocol("invalid App Server identity".into()));
    }
    if !valid_profile_name(spec, &hello.profile)
        || !valid_profile_id(spec, &hello.profile_id)
        || hello.incarnation_id.len() != 32
        || !hello
            .incarnation_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        || !hello.home_dir.is_absolute()
        || !hello.profile_dir.is_absolute()
        || canonical_profile_path(&hello.profile_dir).ok().as_ref() != Some(&hello.profile_dir)
        || canonical_profile_path(&hello.home_dir).ok().as_ref() != Some(&hello.home_dir)
    {
        return Err(AdapterError::Protocol("invalid App Server identity".into()));
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod windows_pipe_tests {
    use super::*;
    use crate::adapter::{AppServerAdapter, AppServerConfig};
    use dsh_app_server_pipe::OwnerAccess;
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
        let spec = crate::tests::test_spec();
        let base = tempfile::tempdir().unwrap();
        let home = base.path().join("product");
        let profile = home.join(spec.profiles_dir).join("test");
        std::fs::create_dir_all(&profile).unwrap();
        let profile = dunce::canonicalize(&profile).unwrap();
        let canonical_home = dunce::canonicalize(&home).unwrap();
        let runtime = base.path().join("run");
        let owner = OwnerAccess::current().unwrap();
        owner.ensure_directory(&runtime).unwrap();
        let id = endpoint_id(&runtime);
        let pipe_name = format!("{}{id}", spec.pipe_base);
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
                    "protocol_version": 1, "server_version": "1.0.0",
                    "product": spec.product, "display_name": spec.display_name,
                    "projection": spec.projection, "profile": "test",
                    "profile_id": "12345678901234567890123456789012", "profile_dir": profile,
                    "home_dir": canonical_home, "incarnation_id": "0123abcd123456789012345678901234",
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

        let adapter = AppServerAdapter::with_runtime(
            AppServerConfig::new(spec, base.path()).with_product_home(home),
            Some(runtime.clone()),
        )
        .unwrap();
        let found = adapter.discover().await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].endpoint.descriptor, format!("pipe://{id}"));
        assert_eq!(found[0].agent_key, "12345678901234567890123456789012");
        server.await.unwrap();
        assert!(instances(spec, Some(&runtime)).await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn windows_pipe_refuses_unprotected_endpoint_and_mismatched_pointer() {
        let spec = crate::tests::test_spec();
        let base = tempfile::tempdir().unwrap();
        let runtime = base.path().join("run");
        let owner = OwnerAccess::current().unwrap();
        owner.ensure_directory(&runtime).unwrap();
        let id = endpoint_id(&runtime);
        let pipe_name = format!("{}{id}", spec.pipe_base);
        // This instance has the documented Windows default DACL.
        let _unprotected = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)
            .unwrap();
        owner
            .publish_pointer(&runtime.join(format!("{id}.pipe")), &pipe_name)
            .unwrap();
        assert!(matches!(
            connect(spec, &runtime, &format!("pipe://{id}")).await,
            Err(AdapterError::AttachmentRejected(_))
        ));
        let other_id = "1234abcd-11111111";
        owner
            .publish_pointer(&runtime.join(format!("{other_id}.pipe")), &pipe_name)
            .unwrap();
        assert!(matches!(
            connect(spec, &runtime, &format!("pipe://{other_id}")).await,
            Err(AdapterError::AttachmentRejected(_))
        ));
    }
}
