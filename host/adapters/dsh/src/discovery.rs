//! Probe per-incarnation endpoints inside the owner-only runtime directory.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::{stream, StreamExt};
use whalerein_hub::AdapterError;

use crate::paths::{valid_profile_id, valid_profile_name};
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

#[cfg(not(unix))]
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
    let (rpc, hello) = Transport::initialize(socket).await?;
    validate_initialize(&hello)?;
    Ok(Instance {
        endpoint: endpoint.into(),
        hello,
        rpc,
    })
}

#[cfg(not(unix))]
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
        || hello.profile_dir.canonicalize().ok().as_ref() != Some(&hello.profile_dir)
    {
        return Err(AdapterError::Protocol(
            "invalid DSH App Server identity".into(),
        ));
    }
    Ok(())
}
