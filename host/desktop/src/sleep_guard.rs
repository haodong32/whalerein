//! Idle system sleep assertion controller.
//!
//! The Hub holds one OS assertion only while the owner opted in *and* at least
//! one Agent is shared. The assertion prevents idle *system* sleep only: the
//! display still sleeps, and the owner can still put the machine to sleep, so
//! locking a phone or closing the lid never leaves the Host pretending to be
//! awake. Every path (toggle off, sign-out, unshare, unenroll, quit) converges
//! to "no assertion": transitions are idempotent and release is best effort.

use std::sync::{Arc, Mutex};

/// The user-visible reason the OS records for the assertion.
#[cfg(any(target_os = "macos", target_os = "windows"))]
const REASON: &str = "WhaleRein Hub keeping host awake while sharing";

/// The OS power-management operations the guard needs.
///
/// Implementations must be thread-safe: the tray listener, a config toggle and
/// shutdown can all reach the guard from different threads.
pub(crate) trait SleepBackend: Send + Sync {
    /// Acquire one idle-system-sleep assertion and return its opaque token.
    fn acquire(&self) -> Result<u64, String>;
    /// Release a token previously returned by [`SleepBackend::acquire`].
    fn release(&self, token: u64) -> Result<(), String>;
}

/// The backend that matches the running desktop platform.
pub(crate) fn platform_backend() -> Arc<dyn SleepBackend> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(macos::MacOsBackend)
    }
    #[cfg(target_os = "windows")]
    {
        Arc::new(windows::WindowsBackend)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Arc::new(NoopBackend)
    }
}

/// Controller for one process-wide idle-sleep assertion.
///
/// `transitions` serializes acquire/release decisions. The `held` token is
/// only ever locked briefly: a reader (the tray tooltip) never waits for the
/// OS call, and only another transition queues behind it. The backend never
/// calls back into the guard, so holding `transitions` across the OS call
/// cannot deadlock.
pub(crate) struct SleepGuard {
    backend: Arc<dyn SleepBackend>,
    transitions: Mutex<()>,
    held: Mutex<Option<u64>>,
}

impl SleepGuard {
    pub(crate) fn new(backend: Arc<dyn SleepBackend>) -> Self {
        Self {
            backend,
            transitions: Mutex::new(()),
            held: Mutex::new(None),
        }
    }

    /// Guard wired to this platform's power API.
    pub(crate) fn platform() -> Self {
        Self::new(platform_backend())
    }

    /// Apply the keep-awake contract and report whether an assertion is held.
    ///
    /// The assertion is held exactly while `enabled && sharing_active`. A
    /// successful acquire is remembered; repeating the same active state is a
    /// no-op, and any state that becomes false releases the assertion once. An
    /// acquire error leaves the guard inactive, so a later active sync retries
    /// cleanly.
    pub fn sync(&self, enabled: bool, sharing_active: bool) -> bool {
        let want = enabled && sharing_active;
        let _transition = self.lock_transitions();
        if want {
            if self.read_held().is_some() {
                return true;
            }
            match self.backend.acquire() {
                Ok(token) => {
                    self.write_held(Some(token));
                    true
                }
                // The guard stays inactive; a later sync retries the OS call.
                Err(_) => false,
            }
        } else {
            if self.read_held().is_none() {
                return false;
            }
            self.take_and_release();
            false
        }
    }

    /// Release any held assertion. Idempotent and best effort.
    ///
    /// The token is dropped before the OS call: a failed release may mean the
    /// assertion is already gone, and keeping the token would make every later
    /// [`SleepGuard::sync`] believe the guard still holds it, wedging the
    /// toggle forever. Process exit reclaims an assertion the OS refused to
    /// release, and the next active sync acquires a fresh one.
    pub fn release(&self) {
        let _transition = self.lock_transitions();
        self.take_and_release();
    }

    /// Whether an assertion is currently held.
    pub(crate) fn is_held(&self) -> bool {
        self.read_held().is_some()
    }

    fn take_and_release(&self) {
        let Some(token) = self.take_held() else {
            return;
        };
        // A release error is intentionally swallowed: see `release`.
        let _ = self.backend.release(token);
    }

    fn lock_transitions(&self) -> std::sync::MutexGuard<'_, ()> {
        self.transitions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn read_held(&self) -> Option<u64> {
        *self
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write_held(&self, token: Option<u64>) {
        *self
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = token;
    }

    fn take_held(&self) -> Option<u64> {
        self.held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

impl Drop for SleepGuard {
    fn drop(&mut self) {
        // No assertion may outlive its owner, even when shutdown never ran.
        self.release();
    }
}

#[cfg(target_os = "macos")]
mod macos {
    //! Direct IOKit FFI: no crate carries a power-assertion binding, and the
    //! call surface is one create/release pair.
    //!
    //! Only `kIOPMAssertionTypePreventUserIdleSystemSleep` is used. Display
    //! sleep is deliberately left alone.

    use std::ffi::{c_char, c_void};

    use super::{SleepBackend, REASON};

    type CfAllocatorRef = *const c_void;
    type CfStringRef = *const c_void;
    type CfStringEncoding = u32;
    type IoReturn = i32;
    type IoPmAssertionId = u32;
    type IoPmAssertionLevel = u32;

    /// `kCFStringEncodingUTF8`.
    const CF_STRING_ENCODING_UTF8: CfStringEncoding = 0x0800_0100;
    /// `kIOReturnSuccess`.
    const IO_RETURN_SUCCESS: IoReturn = 0;
    /// `kIOPMAssertionLevelOn`.
    const IO_PM_ASSERTION_LEVEL_ON: IoPmAssertionLevel = 255;
    /// The SDK defines `kIOPMAssertionTypePreventUserIdleSystemSleep` as
    /// `CFSTR("PreventUserIdleSystemSleep")`; it is not a linkable symbol, so
    /// the same string is built at runtime.
    const PREVENT_USER_IDLE_SYSTEM_SLEEP: &str = "PreventUserIdleSystemSleep";

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(
            allocator: CfAllocatorRef,
            c_str: *const c_char,
            encoding: CfStringEncoding,
        ) -> CfStringRef;
        fn CFRelease(value: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CfStringRef,
            assertion_level: IoPmAssertionLevel,
            assertion_name: CfStringRef,
            assertion_id: *mut IoPmAssertionId,
        ) -> IoReturn;
        fn IOPMAssertionRelease(assertion_id: IoPmAssertionId) -> IoReturn;
    }

    pub(super) struct MacOsBackend;

    /// Build one CFString from a Rust string.
    fn cf_string(value: &str) -> Result<CfStringRef, String> {
        let bytes = std::ffi::CString::new(value)
            .map_err(|_| "the sleep assertion string contains a NUL byte".to_string())?;
        // SAFETY: `bytes` outlives this call and the null allocator is
        // `kCFAllocatorDefault`. A null return means no string was created, so
        // there is nothing to release.
        let string = unsafe {
            CFStringCreateWithCString(std::ptr::null(), bytes.as_ptr(), CF_STRING_ENCODING_UTF8)
        };
        if string.is_null() {
            return Err("macOS could not allocate a sleep assertion string".to_string());
        }
        Ok(string)
    }

    impl SleepBackend for MacOsBackend {
        fn acquire(&self) -> Result<u64, String> {
            let reason = cf_string(REASON)?;
            let assertion_type = match cf_string(PREVENT_USER_IDLE_SYSTEM_SLEEP) {
                Ok(assertion_type) => assertion_type,
                Err(error) => {
                    // SAFETY: `reason` is the non-null CFString created above.
                    unsafe { CFRelease(reason) };
                    return Err(error);
                }
            };
            let mut id: IoPmAssertionId = 0;
            // SAFETY: both CFStrings are live and outlive the call, and `id`
            // points at writable stack storage.
            let status = unsafe {
                IOPMAssertionCreateWithName(
                    assertion_type,
                    IO_PM_ASSERTION_LEVEL_ON,
                    reason,
                    &mut id,
                )
            };
            // IOKit copies the type and name, so both references are ours to
            // release on the success and the failure path.
            // SAFETY: both values are non-null CFStrings created above.
            unsafe {
                CFRelease(assertion_type);
                CFRelease(reason);
            };
            if status != IO_RETURN_SUCCESS {
                return Err(format!(
                    "macOS refused the idle sleep assertion (IOReturn {status})"
                ));
            }
            Ok(u64::from(id))
        }

        fn release(&self, token: u64) -> Result<(), String> {
            let id = IoPmAssertionId::try_from(token)
                .map_err(|_| "invalid idle sleep assertion id".to_string())?;
            // SAFETY: the id came from IOPMAssertionCreateWithName in this
            // process and is not used again after this release attempt.
            let status = unsafe { IOPMAssertionRelease(id) };
            if status != IO_RETURN_SUCCESS {
                return Err(format!(
                    "macOS refused to release the idle sleep assertion (IOReturn {status})"
                ));
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    //! Process-scoped power request via `PowerCreateRequest` /
    //! `PowerSetRequest(PowerRequestSystemRequired)` / `PowerClearRequest`.
    //!
    //! Unlike `SetThreadExecutionState` (which is thread-local and leaks if
    //! acquire and release run on different worker threads), a power request
    //! handle is process-scoped and safe to acquire on one thread and release on
    //! another. Display sleep is left untouched.

    use std::ffi::c_void;

    use super::{SleepBackend, REASON};

    type Handle = *mut c_void;
    type Bool = i32;

    const POWER_REQUEST_CONTEXT_VERSION: u32 = 0;
    const POWER_REQUEST_CONTEXT_SIMPLE_STRING: u32 = 0x0000_0001;
    /// `PowerRequestSystemRequired`: prevents idle system sleep without waking
    /// or holding the display.
    const POWER_REQUEST_SYSTEM_REQUIRED: i32 = 1;
    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ReasonContextDetailed {
        localized_reason_module: Handle,
        localized_reason_id: u32,
        reason_string_count: u32,
        reason_strings: *const *const u16,
    }

    #[repr(C)]
    union ReasonContextReason {
        detailed: ReasonContextDetailed,
        simple_reason_string: *const u16,
    }

    #[repr(C)]
    struct ReasonContext {
        version: u32,
        flags: u32,
        reason: ReasonContextReason,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn PowerCreateRequest(context: *const ReasonContext) -> Handle;
        fn PowerSetRequest(power_request: Handle, request_type: i32) -> Bool;
        fn PowerClearRequest(power_request: Handle, request_type: i32) -> Bool;
        fn CloseHandle(object: Handle) -> Bool;
    }

    pub(super) struct WindowsBackend;

    impl SleepBackend for WindowsBackend {
        fn acquire(&self) -> Result<u64, String> {
            let reason_utf16: Vec<u16> = REASON.encode_utf16().chain(std::iter::once(0)).collect();
            let context = ReasonContext {
                version: POWER_REQUEST_CONTEXT_VERSION,
                flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                reason: ReasonContextReason {
                    simple_reason_string: reason_utf16.as_ptr(),
                },
            };
            // SAFETY: `reason_utf16` is NUL-terminated and outlives the call.
            let handle = unsafe { PowerCreateRequest(&context) };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return Err("Windows could not create the idle sleep power request".to_string());
            }
            // SAFETY: `handle` is a valid power request handle created above.
            let ok = unsafe { PowerSetRequest(handle, POWER_REQUEST_SYSTEM_REQUIRED) };
            if ok == 0 {
                // SAFETY: `handle` is valid and not retained after this error.
                unsafe { CloseHandle(handle) };
                return Err("Windows refused the idle sleep assertion".to_string());
            }
            Ok(handle as usize as u64)
        }

        fn release(&self, token: u64) -> Result<(), String> {
            let handle = token as usize as Handle;
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return Err("invalid Windows idle sleep power request handle".to_string());
            }
            // SAFETY: `handle` came from `PowerCreateRequest` in this process
            // and is closed immediately after clearing the request.
            let cleared = unsafe { PowerClearRequest(handle, POWER_REQUEST_SYSTEM_REQUIRED) };
            let closed = unsafe { CloseHandle(handle) };
            if cleared == 0 || closed == 0 {
                return Err("Windows refused to clear the idle sleep assertion".to_string());
            }
            Ok(())
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
struct NoopBackend;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl SleepBackend for NoopBackend {
    fn acquire(&self) -> Result<u64, String> {
        Ok(0)
    }

    fn release(&self, _token: u64) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! Deterministic backend for tests: counts real transitions and injects
    //! one-shot OS failures without touching a power API.

    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use super::SleepBackend;

    #[derive(Default)]
    pub(crate) struct FakeSleepBackend {
        acquires: AtomicUsize,
        releases: AtomicUsize,
        acquire_failures: AtomicUsize,
        release_failures: AtomicUsize,
        next_token: AtomicU64,
    }

    impl FakeSleepBackend {
        pub(crate) fn acquire_count(&self) -> usize {
            self.acquires.load(Ordering::SeqCst)
        }

        pub(crate) fn release_count(&self) -> usize {
            self.releases.load(Ordering::SeqCst)
        }

        pub(crate) fn fail_next_acquire(&self) {
            self.acquire_failures.fetch_add(1, Ordering::SeqCst);
        }

        pub(crate) fn fail_next_release(&self) {
            self.release_failures.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl SleepBackend for FakeSleepBackend {
        fn acquire(&self) -> Result<u64, String> {
            if self.acquire_failures.load(Ordering::SeqCst) > 0 {
                self.acquire_failures.fetch_sub(1, Ordering::SeqCst);
                return Err("injected acquire failure".to_string());
            }
            self.acquires.fetch_add(1, Ordering::SeqCst);
            Ok(self.next_token.fetch_add(1, Ordering::SeqCst) + 1)
        }

        fn release(&self, _token: u64) -> Result<(), String> {
            if self.release_failures.load(Ordering::SeqCst) > 0 {
                self.release_failures.fetch_sub(1, Ordering::SeqCst);
                return Err("injected release failure".to_string());
            }
            self.releases.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::fake::FakeSleepBackend;
    use super::SleepGuard;

    fn guard() -> (SleepGuard, Arc<FakeSleepBackend>) {
        let backend = Arc::new(FakeSleepBackend::default());
        (SleepGuard::new(backend.clone()), backend)
    }

    #[test]
    fn disabled_guard_never_acquires() {
        let (guard, backend) = guard();
        assert!(!guard.sync(false, true));
        assert!(!guard.sync(false, false));
        assert!(!guard.is_held());
        assert_eq!(backend.acquire_count(), 0);
        assert_eq!(backend.release_count(), 0);
    }

    #[test]
    fn repeated_active_sync_acquires_exactly_once() {
        let (guard, backend) = guard();
        assert!(guard.sync(true, true));
        for _ in 0..3 {
            assert!(guard.sync(true, true));
        }
        assert!(guard.is_held());
        assert_eq!(backend.acquire_count(), 1);
        assert_eq!(backend.release_count(), 0);
    }

    #[test]
    fn disabling_or_unsharing_releases_exactly_once_and_reacquires() {
        let (guard, backend) = guard();
        assert!(guard.sync(true, true));

        assert!(!guard.sync(true, false));
        assert!(!guard.is_held());
        assert_eq!(backend.release_count(), 1);
        // A repeated inactive sync must not release again.
        assert!(!guard.sync(true, false));
        assert!(!guard.sync(false, true));
        assert_eq!(backend.release_count(), 1);

        assert!(guard.sync(true, true), "a later active sync reacquires");
        assert_eq!(backend.acquire_count(), 2);
        assert!(!guard.sync(false, true));
        assert_eq!(backend.release_count(), 2);
    }

    #[test]
    fn explicit_release_is_idempotent() {
        let (guard, backend) = guard();
        assert!(guard.sync(true, true));
        guard.release();
        guard.release();
        assert!(!guard.is_held());
        assert_eq!(backend.release_count(), 1);
    }

    #[test]
    fn drop_releases_a_held_assertion() {
        let backend = Arc::new(FakeSleepBackend::default());
        {
            let guard = SleepGuard::new(backend.clone());
            assert!(guard.sync(true, true));
        }
        assert_eq!(backend.release_count(), 1);
    }

    #[test]
    fn acquire_error_leaves_the_guard_inactive_and_a_later_sync_retries() {
        let (guard, backend) = guard();
        backend.fail_next_acquire();
        assert!(!guard.sync(true, true));
        assert!(!guard.is_held());
        assert_eq!(backend.acquire_count(), 0);

        assert!(guard.sync(true, true), "the retry acquires cleanly");
        assert!(guard.is_held());
        assert_eq!(backend.acquire_count(), 1);
    }

    #[test]
    fn release_error_clears_the_token_and_allows_a_clean_recovery() {
        let (guard, backend) = guard();
        assert!(guard.sync(true, true));

        backend.fail_next_release();
        assert!(!guard.sync(false, false));
        assert!(
            !guard.is_held(),
            "a failed release must not wedge the guard as held"
        );
        assert_eq!(backend.release_count(), 0);

        // The next active sync acquires again instead of believing it is held.
        assert!(guard.sync(true, true));
        assert_eq!(backend.acquire_count(), 2);
        assert!(!guard.sync(false, false));
        assert_eq!(backend.release_count(), 1);
        assert!(!guard.is_held());
    }
}
