//! Forward each public named pipe to a private stream in the spawning plugin.

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use dsh_app_server_pipe::{valid_endpoint_id, OwnerAccess, PIPE_BASE};
use tokio::io::{copy, split, AsyncWriteExt};
use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

const MAX_CLIENTS: usize = 32;
const PRIVATE_TIMEOUT: Duration = Duration::from_secs(5);

struct Pointer(PathBuf);

impl Drop for Pointer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(crate) fn run() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let directory = args
        .next()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let id = args.next().and_then(|value| value.into_string().ok());
    let instance = args.next().and_then(|value| value.into_string().ok());
    let (Some(directory), Some(id), Some(instance)) = (directory, id, instance) else {
        return Err(io::Error::other("invalid DSH App Server pipe arguments"));
    };
    if args.next().is_some()
        || !valid_endpoint_id(&id)
        || instance.len() != 32
        || !instance
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        || !id.ends_with(&instance[..8])
    {
        return Err(io::Error::other("invalid DSH App Server pipe identity"));
    }

    let mut key = [0u8; 32];
    io::stdin().read_exact(&mut key)?;
    let (parent_done, parent_closed) = oneshot::channel();
    // The inherited stdin handle closes even if the DSH process is killed.
    std::thread::spawn(move || {
        let _ = io::stdin().read(&mut [0]);
        let _ = parent_done.send(());
    });

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(listen(directory, id, instance, key, parent_closed))
}

async fn listen(
    directory: PathBuf,
    id: String,
    instance: String,
    key: [u8; 32],
    mut parent_closed: oneshot::Receiver<()>,
) -> io::Result<()> {
    let access = OwnerAccess::current()?;
    access.ensure_directory(&directory)?;
    let public_name = format!("{PIPE_BASE}{id}");
    let mut listener = access.create_pipe(&public_name, true)?;
    let pointer = directory.join(format!("{id}.pipe"));
    access.publish_pointer(&pointer, &public_name)?;
    let _pointer = Pointer(pointer);
    announce("ready")?;

    let mut tasks = JoinSet::new();
    let mut next_slot = 0_u64;
    loop {
        tokio::select! {
            _ = &mut parent_closed => return Ok(()),
            _ = tasks.join_next(), if !tasks.is_empty() => (),
            result = listener.connect(), if tasks.len() < MAX_CLIENTS => {
                result?;
                let public = std::mem::replace(&mut listener, access.create_pipe(&public_name, false)?);
                next_slot = next_slot.checked_add(1).ok_or_else(|| io::Error::other("pipe slot exhausted"))?;
                let slot = format!("{next_slot:016x}");
                let private = access.create_pipe(&format!("{PIPE_BASE}internal-{instance}-{slot}"), true)?;
                announce(&format!("connect {slot}"))?;
                tasks.spawn(forward(public, private, key));
            }
        }
    }
}

fn announce(line: &str) -> io::Result<()> {
    let mut output = io::stdout().lock();
    writeln!(output, "{line}")?;
    output.flush()
}

async fn forward(
    public: NamedPipeServer,
    mut private: NamedPipeServer,
    key: [u8; 32],
) -> io::Result<()> {
    tokio::time::timeout(PRIVATE_TIMEOUT, private.connect()).await??;
    // The plugin only accepts streams vouched for by its own child.
    private.write_all(&key).await?;
    let (mut public_read, mut public_write) = split(public);
    let (mut private_read, mut private_write) = split(private);
    // Named pipes have no half-close. Close both streams when either end disconnects.
    tokio::select! {
        result = copy(&mut public_read, &mut private_write) => result?,
        result = copy(&mut private_read, &mut public_write) => result?,
    };
    Ok(())
}
