//! A Tokio runtime hosted on a dedicated thread for synchronous FFI calls.
//!
//! Swift and Kotlin call the exported methods synchronously. The runtime lives
//! on its own thread so `Drop` can join it without blocking on the caller's
//! executor, and a shutdown signal lets the thread exit before the handle is
//! released.

use std::thread::JoinHandle;

use tokio::runtime::Handle;

use super::FfiError;

/// Owns a multi-thread runtime on a dedicated thread.
///
/// FFI calls use `Handle::block_on`; the thread that built the runtime keeps it
/// alive and drops it after shutdown, so dropping the owning object joins
/// cleanly.
pub(crate) struct RuntimeHost {
    handle: Handle,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl RuntimeHost {
    /// Start a two-worker runtime and wait until its handle is available.
    pub(crate) fn start() -> Result<Self, FfiError> {
        let (handle_tx, handle_rx) = std::sync::mpsc::channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("whalerein-mobile-runtime".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(_) => {
                        let _ = handle_tx.send(None);
                        return;
                    }
                };
                if handle_tx.send(Some(runtime.handle().clone())).is_err() {
                    return;
                }
                runtime.block_on(async move {
                    let _ = shutdown_rx.await;
                });
            })
            .map_err(|_| FfiError::internal())?;
        let Some(handle) = handle_rx.recv().ok().flatten() else {
            let _ = thread.join();
            return Err(FfiError::internal());
        };
        Ok(Self {
            handle,
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
        })
    }

    /// Runtime handle used by every synchronous export.
    pub(crate) fn handle(&self) -> &Handle {
        &self.handle
    }

    fn shutdown(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for RuntimeHost {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_host_runs_futures_and_shuts_down() {
        let host = RuntimeHost::start().expect("runtime");
        let value = host.handle().block_on(async { 7 });
        assert_eq!(value, 7);
    }
}
