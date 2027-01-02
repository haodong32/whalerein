//! Interrupt handling shared by every command.
//!
//! SIGINT and SIGTERM are equivalent. The process never dies from the default
//! handler: dispatch races the signal and reports a stable envelope instead.
//! A signal that arrives before a command was submitted is a local
//! cancellation (exit 2). A signal after submission is an unresolved outcome
//! (exit 7 with the retained command identity) because the Host may have
//! accepted work whose result was not observed.

use std::collections::BTreeSet;

use whalerein_core::api::PendingCommand;

use crate::cli::{AppCommand, Command, ModelAction, QueueCommand};
use crate::output::CliOutcome;

/// Why a bounded stdin read stopped before EOF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StdinReadError {
    #[cfg_attr(not(unix), allow(dead_code))]
    Interrupted,
    Io,
    TooLarge,
}

/// Prompt input is bounded like other stdin reads. A pasted line above this
/// limit is refused rather than accumulated without bound.
#[cfg(unix)]
pub(crate) const MAX_PROMPT_LINE_BYTES: u64 = 1024 * 1024;

#[cfg(unix)]
pub(crate) mod sync_interrupt {
    use std::sync::atomic::{AtomicBool, Ordering};

    // Entry-window limit: a signal delivered to the tokio handler before
    // `Guard::install` swaps handlers (for example during synchronous Core
    // work just before a prompt) remains queued only in tokio's async signal
    // stream. This module cannot observe that pending readiness while the
    // synchronous prompt poll is blocking; a second signal or input is needed
    // to wake it. Signals delivered after install use the temporary handler.
    static INTERRUPTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn mark_interrupted(_: libc::c_int) {
        INTERRUPTED.store(true, Ordering::SeqCst);
    }

    /// Temporary synchronous SIGINT/SIGTERM handler for blocking stdin reads.
    /// Dropping the guard restores the async handler registered by
    /// `registered_interrupt`.
    pub(crate) struct Guard {
        previous_int: libc::sigaction,
        previous_term: libc::sigaction,
        restored: bool,
    }

    impl Guard {
        pub(crate) fn install() -> Self {
            // Do not clear INTERRUPTED here: a late temporary-handler store
            // from a previous guard must survive into this guard's first read
            // rather than being silently lost.
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = mark_interrupted as *const () as usize;
            action.sa_flags = 0;
            unsafe {
                libc::sigemptyset(&mut action.sa_mask);
            }
            let mut previous_int: libc::sigaction = unsafe { std::mem::zeroed() };
            let mut previous_term: libc::sigaction = unsafe { std::mem::zeroed() };
            unsafe {
                libc::sigaction(libc::SIGINT, &action, &mut previous_int);
                libc::sigaction(libc::SIGTERM, &action, &mut previous_term);
            }
            Self {
                previous_int,
                previous_term,
                restored: false,
            }
        }

        pub(crate) fn take_interrupted(&self) -> bool {
            INTERRUPTED.swap(false, Ordering::SeqCst)
        }

        /// Restore the previous handlers with SIGINT/SIGTERM blocked on this
        /// thread, taking the temporary flag both before and after restore.
        /// Another thread may still run the temporary handler between the
        /// first read and the restore; the second read catches that boundary
        /// store. A signal delivered while blocked on this thread stays pending
        /// for the restored async handler instead of being consumed by the
        /// temporary handler after the final check.
        pub(crate) fn restore_and_take_interrupt(&mut self) -> bool {
            self.restore_and_take_interrupt_with(|| {})
        }

        fn restore_and_take_interrupt_with(&mut self, before_restore: impl FnOnce()) -> bool {
            if self.restored {
                return false;
            }
            let mut blocked: libc::sigset_t = unsafe { std::mem::zeroed() };
            let mut previous_mask: libc::sigset_t = unsafe { std::mem::zeroed() };
            unsafe {
                libc::sigemptyset(&mut blocked);
                libc::sigaddset(&mut blocked, libc::SIGINT);
                libc::sigaddset(&mut blocked, libc::SIGTERM);
                libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, &mut previous_mask);
            }
            let first = INTERRUPTED.swap(false, Ordering::SeqCst);
            // Another thread may run the temporary handler between this read
            // and the handler restore; a second read after restore closes that
            // window.
            before_restore();
            unsafe {
                libc::sigaction(libc::SIGINT, &self.previous_int, std::ptr::null_mut());
                libc::sigaction(libc::SIGTERM, &self.previous_term, std::ptr::null_mut());
            }
            let second = INTERRUPTED.swap(false, Ordering::SeqCst);
            self.restored = true;
            unsafe {
                libc::pthread_sigmask(libc::SIG_SETMASK, &previous_mask, std::ptr::null_mut());
            }
            first || second
        }

        #[cfg(test)]
        pub(crate) fn restore_with_late_flag_for_test(&mut self, late: bool) -> bool {
            self.restore_and_take_interrupt_with(|| {
                if late {
                    INTERRUPTED.store(true, Ordering::SeqCst);
                }
            })
        }

        #[cfg(test)]
        pub(crate) fn mark_interrupted_for_test() {
            INTERRUPTED.store(true, Ordering::SeqCst);
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.restored {
                let _ = self.restore_and_take_interrupt();
            }
        }
    }
}

#[cfg(all(test, unix))]
mod stdin_tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// The temporary handlers are process-wide; keep Guard-based tests serial.
    static GUARD_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn pipe() -> (libc::c_int, libc::c_int) {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    fn write_all(fd: libc::c_int, bytes: &[u8]) {
        let mut offset = 0;
        while offset < bytes.len() {
            let count = unsafe {
                libc::write(
                    fd,
                    bytes[offset..].as_ptr().cast::<libc::c_void>(),
                    bytes.len() - offset,
                )
            };
            assert!(count > 0);
            offset += count as usize;
        }
    }

    #[test]
    fn bounded_stdin_read_stops_promptly_on_interrupt_without_eof() {
        let (read_fd, write_fd) = pipe();
        let interrupted = Arc::new(AtomicBool::new(false));
        let setter = interrupted.clone();
        let signal = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            setter.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let result =
            read_fd_bounded_interruptible(read_fd, 1024, || interrupted.load(Ordering::SeqCst));
        let elapsed = started.elapsed();
        signal.join().unwrap();
        unsafe {
            libc::close(read_fd);
            libc::close(write_fd);
        }
        assert_eq!(result, Err(StdinReadError::Interrupted));
        assert!(
            elapsed < Duration::from_secs(1),
            "slow interrupt: {elapsed:?}"
        );
    }

    #[test]
    fn bounded_stdin_read_collects_until_eof_and_enforces_bound() {
        let (read_fd, write_fd) = pipe();
        write_all(write_fd, b"hello");
        unsafe { libc::close(write_fd) };
        let result = read_fd_bounded_interruptible(read_fd, 1024, || false);
        unsafe { libc::close(read_fd) };
        assert_eq!(result, Ok(b"hello".to_vec()));

        let (read_fd, write_fd) = pipe();
        write_all(write_fd, b"hello");
        unsafe { libc::close(write_fd) };
        let result = read_fd_bounded_interruptible(read_fd, 3, || false);
        unsafe { libc::close(read_fd) };
        assert_eq!(result, Err(StdinReadError::TooLarge));
    }

    #[test]
    fn bounded_stdin_read_prefers_boundary_interrupt_at_eof_and_too_large() {
        let (read_fd, write_fd) = pipe();
        write_all(write_fd, b"hello");
        unsafe { libc::close(write_fd) };
        let calls = Cell::new(0_u32);
        let result = read_fd_bounded_interruptible(read_fd, 1024, || {
            calls.set(calls.get() + 1);
            calls.get() >= 3
        });
        unsafe { libc::close(read_fd) };
        assert_eq!(result, Err(StdinReadError::Interrupted));

        let (read_fd, write_fd) = pipe();
        write_all(write_fd, b"hello");
        unsafe { libc::close(write_fd) };
        let calls = Cell::new(0_u32);
        let result = read_fd_bounded_interruptible(read_fd, 3, || {
            calls.set(calls.get() + 1);
            calls.get() >= 2
        });
        unsafe { libc::close(read_fd) };
        assert_eq!(result, Err(StdinReadError::Interrupted));
    }

    #[test]
    fn prompt_read_stops_promptly_on_partial_line_interrupt() {
        let (read_fd, write_fd) = pipe();
        write_all(write_fd, b"y"); // partial line: no newline, writer stays open
        let interrupted = Arc::new(AtomicBool::new(false));
        let setter = interrupted.clone();
        let signal = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            setter.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let result =
            read_fd_line_interruptible(read_fd, 1024, || interrupted.load(Ordering::SeqCst));
        let elapsed = started.elapsed();
        signal.join().unwrap();
        unsafe {
            libc::close(read_fd);
            libc::close(write_fd);
        }
        assert_eq!(result, None);
        assert!(
            elapsed < Duration::from_secs(1),
            "slow partial-line interrupt: {elapsed:?}"
        );
    }

    #[test]
    fn prompt_read_preserves_newline_remainder_and_partial_eof() {
        let (read_fd, write_fd) = pipe();
        write_all(write_fd, b"first\nsecond\n");
        unsafe { libc::close(write_fd) };
        assert_eq!(
            read_fd_line_interruptible(read_fd, 1024, || false),
            Some("first\n".to_owned())
        );
        assert_eq!(
            read_fd_line_interruptible(read_fd, 1024, || false),
            Some("second\n".to_owned())
        );
        unsafe { libc::close(read_fd) };

        let (read_fd, write_fd) = pipe();
        write_all(write_fd, b"partial");
        unsafe { libc::close(write_fd) };
        assert_eq!(
            read_fd_line_interruptible(read_fd, 1024, || false),
            Some("partial".to_owned())
        );
        unsafe { libc::close(read_fd) };
    }

    #[test]
    fn prompt_read_prefers_boundary_interrupt_after_eof() {
        let (read_fd, write_fd) = pipe();
        write_all(write_fd, b"y");
        unsafe { libc::close(write_fd) };
        let calls = Cell::new(0_u32);
        let result = read_fd_line_interruptible(read_fd, 1024, || {
            calls.set(calls.get() + 1);
            calls.get() >= 3
        });
        unsafe { libc::close(read_fd) };
        assert_eq!(result, None);
    }

    #[test]
    fn sync_guard_restores_handlers_and_takes_real_boundary_signal() {
        let _lock = GUARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut before_int: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut before_term: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigaction(libc::SIGINT, std::ptr::null(), &mut before_int);
            libc::sigaction(libc::SIGTERM, std::ptr::null(), &mut before_term);
        }

        let mut guard = sync_interrupt::Guard::install();
        let mut installed: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe { libc::sigaction(libc::SIGINT, std::ptr::null(), &mut installed) };
        assert_ne!(
            installed.sa_sigaction, before_int.sa_sigaction,
            "temporary handler must be installed"
        );

        assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
        assert!(
            guard.restore_and_take_interrupt(),
            "signal delivered to the temporary handler must be observed at the boundary"
        );

        let mut after_int: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut after_term: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigaction(libc::SIGINT, std::ptr::null(), &mut after_int);
            libc::sigaction(libc::SIGTERM, std::ptr::null(), &mut after_term);
        }
        assert_eq!(after_int.sa_sigaction, before_int.sa_sigaction);
        assert_eq!(after_term.sa_sigaction, before_term.sa_sigaction);
    }

    #[test]
    fn sync_guard_captures_late_flag_and_does_not_clear_pending_flag_on_install() {
        let _lock = GUARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());

        // Simulate another thread running the temporary handler after the
        // first flag read and before the handler restore.
        let mut guard = sync_interrupt::Guard::install();
        assert!(guard.restore_with_late_flag_for_test(true));
        assert!(!guard.take_interrupted(), "late flag must be consumed once");

        // Simulate a temporary-handler store that lands after the boundary
        // read. The next install must not clear it, or the interrupt is lost.
        sync_interrupt::Guard::mark_interrupted_for_test();
        let mut next = sync_interrupt::Guard::install();
        assert!(
            next.restore_and_take_interrupt(),
            "a late boundary flag must survive into the next guard"
        );
        assert!(!next.take_interrupted());

        let mut clean = sync_interrupt::Guard::install();
        assert!(!clean.restore_and_take_interrupt());
    }
}

/// Read stdin until EOF, a byte bound, or SIGINT/SIGTERM.
///
/// The async signal future cannot be polled while dispatch blocks on stdin, so
/// this mirrors `prompt_line`: install a temporary synchronous handler, poll
/// stdin in short slices, and treat an interrupt as a cancellation.
#[cfg(unix)]
pub(crate) fn read_stdin_bounded(max_bytes: u64) -> Result<Vec<u8>, StdinReadError> {
    let mut guard = sync_interrupt::Guard::install();
    let result =
        read_fd_bounded_interruptible(libc::STDIN_FILENO, max_bytes, || guard.take_interrupted());
    if guard.restore_and_take_interrupt() {
        Err(StdinReadError::Interrupted)
    } else {
        result
    }
}

#[cfg(unix)]
pub(crate) fn read_fd_bounded_interruptible(
    fd: libc::c_int,
    max_bytes: u64,
    interrupted: impl Fn() -> bool,
) -> Result<Vec<u8>, StdinReadError> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        if interrupted() {
            return Err(StdinReadError::Interrupted);
        }
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut descriptor, 1, 100) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(StdinReadError::Io);
        }
        if ready == 0 {
            continue;
        }
        let count =
            unsafe { libc::read(fd, buffer.as_mut_ptr().cast::<libc::c_void>(), buffer.len()) };
        if count < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(StdinReadError::Io);
        }
        if count == 0 {
            // EOF can race a just-delivered interrupt (for example a closed
            // pipe); prefer the cancellation so nothing is treated as empty
            // input and submitted.
            if interrupted() {
                return Err(StdinReadError::Interrupted);
            }
            return Ok(bytes);
        }
        let count = count as usize;
        if bytes.len() as u64 + count as u64 > max_bytes {
            return if interrupted() {
                Err(StdinReadError::Interrupted)
            } else {
                Err(StdinReadError::TooLarge)
            };
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
}

/// Read stdin to EOF, a byte bound, or an interrupt while awaiting a signal
/// future that may be delivered asynchronously (the real process signal or a
/// caller-supplied future).
///
/// The blocking read runs on the blocking pool under the same temporary
/// synchronous handler used by prompts. Selecting the caller's signal future
/// sets a shared cancel flag, so the poll loop returns within one bounded
/// slice and restores the previous signal handlers before this returns.
#[cfg(unix)]
pub(crate) async fn read_stdin_bounded_interruptible<S>(
    max_bytes: u64,
    mut signal: std::pin::Pin<&mut S>,
) -> Result<Vec<u8>, StdinReadError>
where
    S: std::future::Future<Output = ()>,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = cancelled.clone();
    let mut reader = tokio::task::spawn_blocking(move || {
        let mut guard = sync_interrupt::Guard::install();
        let result = read_fd_bounded_interruptible(libc::STDIN_FILENO, max_bytes, || {
            worker_cancelled.load(Ordering::SeqCst) || guard.take_interrupted()
        });
        if guard.restore_and_take_interrupt() {
            Err(StdinReadError::Interrupted)
        } else {
            result
        }
    });
    let result = tokio::select! {
        biased;
        _ = signal.as_mut() => {
            cancelled.store(true, Ordering::SeqCst);
            // Wait for the worker to observe the flag and restore handlers so
            // no temporary signal disposition leaks past the cancellation.
            let _ = reader.await;
            Err(StdinReadError::Interrupted)
        }
        result = &mut reader => match result {
            Ok(result) => result,
            Err(_) => Err(StdinReadError::Io),
        },
    };
    // A signal that becomes ready while the reader is finishing still wins:
    // never submit input after an interrupt the caller already delivered.
    if result.is_ok() && signal_ready(signal.as_mut()).await {
        return Err(StdinReadError::Interrupted);
    }
    result
}

/// Observe an already-ready signal future without blocking.
///
/// Used before a journaled submission so a signal that landed while input or
/// confirmation was being prepared cannot race into a Host write.
pub(crate) async fn signal_pending<S>(signal: std::pin::Pin<&mut S>) -> bool
where
    S: std::future::Future<Output = ()>,
{
    signal_ready(signal).await
}

async fn signal_ready<S>(mut signal: std::pin::Pin<&mut S>) -> bool
where
    S: std::future::Future<Output = ()>,
{
    tokio::select! {
        biased;
        _ = signal.as_mut() => true,
        _ = std::future::ready(()) => false,
    }
}

/// Read one prompt line without blocking past a signal.
///
/// Reads exactly one byte at a time so bytes after the newline stay queued for
/// the next prompt (matching `read_line` over piped multi-line input), and
/// polls in short slices so a partial line remains interruptible. Returns the
/// line including its trailing newline, the partial line at EOF, or `None` for
/// an interrupt, read error, over-limit line or empty EOF. Callers trim as
/// before.
#[cfg(unix)]
pub(crate) fn read_fd_line_interruptible(
    fd: libc::c_int,
    max_bytes: u64,
    interrupted: impl Fn() -> bool,
) -> Option<String> {
    let mut bytes = Vec::new();
    loop {
        if interrupted() {
            return None;
        }
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut descriptor, 1, 100) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if ready == 0 {
            continue;
        }
        let mut byte = 0_u8;
        let count = unsafe { libc::read(fd, (&mut byte as *mut u8).cast::<libc::c_void>(), 1) };
        if count < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if count == 0 {
            if interrupted() || bytes.is_empty() {
                return None;
            }
            return String::from_utf8(bytes).ok();
        }
        if bytes.len() as u64 >= max_bytes {
            return None;
        }
        bytes.push(byte);
        if byte == b'\n' {
            if interrupted() {
                return None;
            }
            return String::from_utf8(bytes).ok();
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn read_stdin_bounded(max_bytes: u64) -> Result<Vec<u8>, StdinReadError> {
    use std::io::Read;

    let mut bytes = Vec::new();
    std::io::stdin()
        .lock()
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| StdinReadError::Io)?;
    if bytes.len() as u64 > max_bytes {
        Err(StdinReadError::TooLarge)
    } else {
        Ok(bytes)
    }
}

/// Non-Unix builds keep the blocking stdin read used by prompts.
#[cfg(not(unix))]
pub(crate) async fn read_stdin_bounded_interruptible<S>(
    max_bytes: u64,
    _signal: std::pin::Pin<&mut S>,
) -> Result<Vec<u8>, StdinReadError>
where
    S: std::future::Future<Output = ()>,
{
    read_stdin_bounded(max_bytes)
}

/// Register the OS signal handlers immediately and return a future that
/// resolves when either signal arrives.
///
/// Startup can take longer than the interval before a user's first Ctrl-C
/// (configuration parsing, profile resolution and cache opening). Registering
/// synchronously avoids the default process-killing disposition during that
/// window; the lazy `ctrl_c()` registration used by [`interrupt`] only happens
/// when the future is first polled.
pub fn registered_interrupt() -> impl std::future::Future<Output = ()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let interrupt = signal(SignalKind::interrupt()).ok();
        let terminate = signal(SignalKind::terminate()).ok();
        async move {
            match (interrupt, terminate) {
                (Some(mut interrupt), Some(mut terminate)) => {
                    tokio::select! {
                        _ = interrupt.recv() => {},
                        _ = terminate.recv() => {},
                    }
                }
                (Some(mut interrupt), None) => {
                    let _ = interrupt.recv().await;
                }
                (None, Some(mut terminate)) => {
                    let _ = terminate.recv().await;
                }
                (None, None) => {
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        async {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

/// Request identities that were still unfinished when a snapshot was taken.
pub fn pending_requests(commands: &[PendingCommand]) -> BTreeSet<String> {
    commands
        .iter()
        .map(|command| command.request_id.clone())
        .collect()
}

/// How an interrupt can observe whether a command already reached its effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptEffect {
    /// A submitted command leaves a pending journal identity that the
    /// before/after snapshot can compare.
    Journaled,
    /// The command may mutate remote or local state through a path with no
    /// pending-command snapshot (Cloud/account requests, local identity
    /// cleanup), so an interrupt cannot prove that nothing happened.
    Unobservable,
}

/// The one classification for a top-level CLI command: whether the dispatch
/// snapshots pending request identities before/after, and how an interrupt is
/// reported. The match is exhaustive so a new mutating command cannot silently
/// fall into a default classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommandSemantics {
    pub(crate) may_submit: bool,
    pub(crate) interrupt: InterruptEffect,
}

impl CommandSemantics {
    const SUBMITTED: Self = Self {
        may_submit: true,
        interrupt: InterruptEffect::Journaled,
    };
    const UNOBSERVABLE: Self = Self {
        may_submit: false,
        interrupt: InterruptEffect::Unobservable,
    };
    const READ_ONLY: Self = Self {
        may_submit: false,
        interrupt: InterruptEffect::Journaled,
    };
}

impl Command {
    pub(crate) fn semantics(&self) -> CommandSemantics {
        match self {
            Self::Approve { .. }
            | Self::Reject { .. }
            | Self::Interrupt { .. }
            | Self::SessionCreate { .. }
            | Self::SessionFork { .. }
            | Self::Answer { .. }
            | Self::Model {
                action: ModelAction::Set { .. },
            }
            | Self::Queue {
                action:
                    QueueCommand::Edit { .. } | QueueCommand::Remove { .. } | QueueCommand::Steer { .. },
            } => CommandSemantics::SUBMITTED,
            Self::Revoke
            | Self::Forget { .. }
            | Self::RotateDevice
            | Self::AccountRevokeAllSessions
            | Self::AccountRevokeSession { .. }
            | Self::QuestionCancel { .. }
            | Self::Recover { .. }
            | Self::Logout => CommandSemantics::UNOBSERVABLE,
            Self::Login { .. }
            | Self::AccountStatus
            | Self::AccountSessions
            | Self::UseProfile { .. }
            | Self::Hosts
            | Self::HostStatus { .. }
            | Self::HostShow
            | Self::AgentList
            | Self::AgentShow { .. }
            | Self::Sessions { .. }
            | Self::Models { .. }
            | Self::Model {
                action: ModelAction::Get { .. },
            }
            | Self::CommandsPending
            | Self::Tail { .. }
            | Self::Wait { .. }
            | Self::Sync { .. }
            | Self::History { .. }
            | Self::SessionDownload { .. }
            | Self::Send { .. }
            | Self::Approvals { .. }
            | Self::Questions { .. }
            | Self::Queue {
                action: QueueCommand::List { .. },
            }
            | Self::Doctor { .. }
            | Self::App { .. }
            | Self::Connect { .. }
            | Self::DefaultHost { .. }
            | Self::ListProfiles
            | Self::Completion { .. } => CommandSemantics::READ_ONLY,
        }
    }
}

impl AppCommand {
    /// Whether an app command may mutate Host or local state. Exhaustive so a
    /// new app mutation cannot inherit the read-only cancel contract.
    pub(crate) fn mutates(&self) -> bool {
        match self {
            Self::Send { .. }
            | Self::Create { .. }
            | Self::Fork
            | Self::Interrupt
            | Self::SelectModel { .. }
            | Self::Approve { .. }
            | Self::Reject { .. }
            | Self::Answer { .. }
            | Self::AckAlert { .. } => true,
            Self::Scenarios
            | Self::Snapshot { .. }
            | Self::Sessions
            | Self::Open { .. }
            | Self::Models
            | Self::OlderHistory
            | Self::Queue
            | Self::Watch { .. }
            | Self::Refresh => false,
        }
    }
}

fn unobservable_interrupt_hint(command: &Command) -> String {
    match command {
        Command::AccountRevokeSession { .. } | Command::AccountRevokeAllSessions => {
            "Inspect App sign-ins with `whalerein account sessions` and retry the revoke if the session is still listed.".to_owned()
        }
        Command::Logout => {
            "Inspect the signed-in state with `whalerein status`; retry `whalerein logout` if remote sign-out is still pending.".to_owned()
        }
        Command::Revoke => {
            "Inspect the pairing with `whalerein status` (and `whalerein host list` for Cloud) and retry the revoke if the grant is still present.".to_owned()
        }
        Command::RotateDevice => {
            "Inspect the device state with `whalerein status`; if rotation did not complete, retry `whalerein device rotate` or re-pair every Host.".to_owned()
        }
        Command::Forget { .. } => {
            "Inspect the local device state with `whalerein status`; local keys may be partially removed. Pair again or forget --local-only as appropriate.".to_owned()
        }
        Command::QuestionCancel { session, .. } => format!(
            "Inspect the question state with `whalerein session question list {}` and retry the cancellation only if it is still pending.",
            crate::output::sanitize_field(session),
        ),
        Command::Recover { request } => format!(
            "Inspect retained operations with `whalerein operation list`, then retry `whalerein operation recover {}`; the original operation may already have executed.",
            crate::output::sanitize_field(request),
        ),
        _ => "Inspect the command state before retrying.".to_owned(),
    }
}

/// Outcome for a signal observed before any command submission.
///
/// Dispatch has not started (or has not submitted anything), so the command
/// reports the documented local cancellation (exit 2) instead of claiming an
/// uncertain Host effect. Shared by the dispatch-time pending snapshot and the
/// pre-dispatch Host/Session resolution reads.
pub fn pre_submission_cancelled(command: &Command) -> CliOutcome {
    CliOutcome::local_failure(
        command,
        "cancelled",
        "Interrupted before the command was submitted. Nothing was sent to the Host.".to_owned(),
        2,
    )
}

/// Build the terminal envelope for an interrupt.
///
/// `before` and `after` are the unfinished request identities observed before
/// dispatch and after the signal. A new identity proves that a command reached
/// the local journal (and therefore Access) before the interrupt; its result is
/// unknown and the user must reconcile instead of retrying.
pub fn interruption_outcome(
    command: &Command,
    before: &[PendingCommand],
    after: &[PendingCommand],
    diagnostic_id: &str,
) -> CliOutcome {
    let known = pending_requests(before);
    let submitted: Vec<&PendingCommand> = after
        .iter()
        .filter(|pending| !known.contains(&pending.request_id))
        .collect();
    if submitted.is_empty() {
        if command.semantics().interrupt == InterruptEffect::Unobservable {
            let message = format!(
                "Interrupted after the command started; it may already have changed remote or local state. Do not resend blindly. {}",
                unobservable_interrupt_hint(command)
            );
            let mut outcome = CliOutcome::local_failure_with_diagnostic(
                command,
                "unknown",
                message,
                7,
                diagnostic_id,
            );
            outcome.data = Some(serde_json::json!({
                "interrupted": true,
                "effect": "unobservable",
                "retained_commands": [],
            }));
            return outcome;
        }
        return pre_submission_cancelled(command);
    }
    let retained: Vec<serde_json::Value> = submitted
        .iter()
        .map(|pending| {
            serde_json::json!({
                "request_id": pending.request_id,
                "command_id": pending.command_id,
            })
        })
        .collect();
    let described: Vec<String> = submitted
        .iter()
        .map(|pending| format!("{} (request {})", pending.command_id, pending.request_id))
        .collect();
    let hint = format!(
        "Interrupted after submission; command {} may have been accepted. Inspect retained identities with `whalerein operation list`, then read the result with `whalerein operation recover <request-id>`. Do not resend.",
        described.join(", ")
    );
    let mut outcome =
        CliOutcome::local_failure_with_diagnostic(command, "unknown", hint, 7, diagnostic_id);
    outcome.data = Some(serde_json::json!({
        "interrupted": true,
        "retained_commands": retained,
    }));
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(request: &str) -> PendingCommand {
        PendingCommand {
            request_id: request.to_owned(),
            command_id: format!("command-{request}"),
            host_id: "host-1".to_owned(),
            device_id: "device-1".to_owned(),
            access_url: "http://127.0.0.1:8080".to_owned(),
            host_fingerprint: String::new(),
            status: whalerein_core::api::OnlineStatus::HostAccepted,
        }
    }

    #[test]
    fn an_interrupt_before_submission_is_a_local_cancellation() {
        let command = Command::Wait {
            session: "session-1".to_owned(),
            timeout: Some("30".to_owned()),
            fail_on_timeout: false,
        };
        let outcome = interruption_outcome(&command, &[], &[], "trace");
        assert_eq!(outcome.exit, 2);
        assert_eq!(outcome.command, "session.wait");
        assert_eq!(outcome.to_json()["error"]["code"], "cancelled");
        let error = outcome.error.as_ref().unwrap();
        assert_eq!(error.code, "cancelled");
        assert!(error.message.contains("Nothing was sent"));
        assert!(error.diagnostic_id.is_none());
    }

    #[test]
    fn an_interrupt_after_submission_reports_unknown_and_the_retained_identity() {
        let command = Command::Send {
            session: "session-1".to_owned(),
            image: Vec::new(),
            text: "hello".to_owned(),
            stdin: false,
            file: None,
            delivery: crate::cli::Delivery::EnqueueAfterRun,
            detach: false,
            timeout: None,
            operation_id: None,
        };
        let before = [pending("request-old")];
        let after = [pending("request-old"), pending("request-new")];
        let outcome = interruption_outcome(&command, &before, &after, "trace-1");
        assert_eq!(outcome.exit, 7);
        let value = outcome.to_json();
        assert_eq!(value["error"]["code"], "unknown");
        assert_eq!(value["error"]["diagnostic_id"], "trace-1");
        assert_eq!(
            value["data"]["retained_commands"][0]["request_id"],
            "request-new"
        );
        assert_eq!(
            value["data"]["retained_commands"][0]["command_id"],
            "command-request-new"
        );
        let error = outcome.error.unwrap();
        assert!(error.message.contains("command-request-new"));
        assert!(error.message.contains("request-new"));
        assert!(error.message.contains("operation list"));
        assert!(error.message.contains("operation recover"));
        assert!(error.message.contains("Do not resend"));
        assert!(!error.message.contains("hello"));
        assert!(!error.message.contains("request-old"));
    }

    #[test]
    fn signal_snapshot_keeps_only_request_identities() {
        let snapshot = pending_requests(&[pending("r-1"), pending("r-2")]);
        assert_eq!(snapshot.len(), 2);
        assert!(snapshot.contains("r-1"));
    }

    #[test]
    fn an_interrupt_during_unobservable_commands_never_claims_nothing_was_sent() {
        for command in [
            Command::Revoke,
            Command::RotateDevice,
            Command::Forget { local_only: false },
            Command::AccountRevokeAllSessions,
            Command::AccountRevokeSession {
                id: "session-1".to_owned(),
            },
            Command::QuestionCancel {
                session: "session-1".to_owned(),
                command: "command-1".to_owned(),
            },
            Command::Logout,
        ] {
            let outcome = interruption_outcome(&command, &[], &[], "trace");
            assert_eq!(outcome.exit, 7, "{command:?}: {outcome:?}");
            let value = outcome.to_json();
            assert_eq!(value["error"]["code"], "unknown", "{command:?}");
            assert_eq!(value["error"]["action"], "refresh", "{command:?}");
            assert_eq!(value["error"]["diagnostic_id"], "trace", "{command:?}");
            let message = value["error"]["message"].as_str().unwrap();
            assert!(
                !message.contains("Nothing was sent"),
                "{command:?}: {message}"
            );
            assert!(message.contains("Do not resend"), "{command:?}: {message}");
        }
    }

    #[test]
    fn an_interrupt_during_question_cancel_reports_unknown_with_question_guidance() {
        // `session question cancel` submits a best-effort query rather than a
        // journaled command, so an interrupt cannot prove that nothing reached
        // the Host. It must not be classified as a pre-submission cancellation.
        let command = Command::QuestionCancel {
            session: "session-1".to_owned(),
            command: "command-1".to_owned(),
        };
        let outcome = interruption_outcome(&command, &[], &[], "trace");
        assert_eq!(outcome.exit, 7, "{outcome:?}");
        let value = outcome.to_json();
        assert_eq!(value["error"]["code"], "unknown");
        assert_eq!(value["error"]["action"], "refresh");
        assert_eq!(value["data"]["interrupted"], true);
        assert_eq!(value["data"]["effect"], "unobservable");
        assert_eq!(value["data"]["retained_commands"], serde_json::json!([]));
        let message = value["error"]["message"].as_str().unwrap();
        assert!(!message.contains("Nothing was sent"), "{message}");
        assert!(message.contains("Do not resend"), "{message}");
        assert!(
            message.contains("session question list session-1"),
            "the guidance must name the actual session: {message}"
        );
        assert!(!message.contains("<session-id>"), "{message}");
        assert!(message.contains("only if it is still pending"), "{message}");
    }

    #[test]
    fn an_interrupt_during_operation_recover_reports_unknown_with_retry_guidance() {
        // Recovery can send a pairing FINISH or retire an earlier command while
        // creating no new pending-command identity. An interrupt must not reuse
        // the pre-submission "Nothing was sent" cancellation.
        let command = Command::Recover {
            request: "operation-1234567890abcdef1234567890abcdef".to_owned(),
        };
        let outcome = interruption_outcome(&command, &[], &[], "trace");
        assert_eq!(outcome.exit, 7, "{outcome:?}");
        let value = outcome.to_json();
        assert_eq!(value["error"]["code"], "unknown");
        assert_eq!(value["data"]["interrupted"], true);
        assert_eq!(value["data"]["effect"], "unobservable");
        assert_eq!(value["data"]["retained_commands"], serde_json::json!([]));
        let message = value["error"]["message"].as_str().unwrap();
        assert!(!message.contains("Nothing was sent"), "{message}");
        assert!(message.contains("operation recover"), "{message}");
        assert!(
            message.contains("operation-1234567890abcdef1234567890abcdef"),
            "{message}"
        );
        assert!(message.contains("retry"), "{message}");
        assert!(message.contains("Do not resend"), "{message}");
    }
}
