//! Private access control for Hub state directories and files.
//!
//! The state directory holds plaintext conversation history and the sealed
//! attachment keys, so the process umask or the inherited profile ACL is never
//! acceptable.
//!
//! On Unix the mode is narrowed to owner-only. On Windows the DACL is replaced
//! with one protected ACE that grants full control to the current user and
//! removes every inherited ACE, so a state directory created below a shared or
//! profile location is still private. Windows hardening is best effort: a
//! filesystem without ACL support (for example a FAT or network share) logs
//! the failure and lets the Hub start, because refusing to start would not make
//! that location private.

use std::path::Path;

use crate::store::StoreError;

/// Create (or tighten) the one directory that owns all Host state.
#[cfg(unix)]
pub(crate) fn secure_state_directory(path: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| StoreError::Corrupt(format!("state directory is not private: {error}")))
}

/// Tighten one SQLite file (main, WAL or SHM) to owner-only access.
///
/// Missing files are expected: SQLite creates WAL/SHM lazily. A permission
/// failure on an existing file is an opening error, never ignored.
#[cfg(unix)]
pub(crate) fn secure_state_file(path: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(StoreError::Corrupt(format!(
            "state file permissions could not be secured: {error}"
        ))),
    }
}

/// Windows hardening is best effort but real: replace the DACL rather than
/// silently accepting the inherited one.
#[cfg(windows)]
pub(crate) fn secure_state_directory(path: &Path) -> Result<(), StoreError> {
    if let Err(error) = windows_acl::restrict_to_current_user(path, true) {
        eprintln!("hub state directory ACL could not be tightened: {error}");
    }
    Ok(())
}

/// Tighten one SQLite file (main, WAL or SHM), or the lock file, to the
/// current user.
///
/// Missing files are expected: SQLite creates WAL/SHM lazily. A failure on an
/// existing file is logged rather than fatal for the same reason as the
/// directory.
#[cfg(windows)]
pub(crate) fn secure_state_file(path: &Path) -> Result<(), StoreError> {
    if !path.exists() {
        return Ok(());
    }
    if let Err(error) = windows_acl::restrict_to_current_user(path, false) {
        eprintln!("hub state file ACL could not be tightened: {error}");
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn secure_state_directory(_path: &Path) -> Result<(), StoreError> {
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn secure_state_file(_path: &Path) -> Result<(), StoreError> {
    Ok(())
}

#[cfg(windows)]
mod windows_acl {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, ERROR_SUCCESS, HANDLE};
    use windows_sys::Win32::Security::Authorization::{
        SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, SET_ACCESS, SE_FILE_OBJECT,
        TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        CopySid, GetLengthSid, GetTokenInformation, TokenUser, ACL, DACL_SECURITY_INFORMATION,
        NO_INHERITANCE, PROTECTED_DACL_SECURITY_INFORMATION, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // Only the DACL read-back used by the Windows unit test needs these.
    #[cfg(test)]
    use windows_sys::Win32::Security::Authorization::GetNamedSecurityInfoW;
    #[cfg(test)]
    use windows_sys::Win32::Security::{
        AclSizeInformation, GetAce, GetAclInformation, ACCESS_ALLOWED_ACE, ACE_HEADER,
        ACL_SIZE_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    };

    /// One DACL entry, used by the Windows unit test to prove the result.
    #[cfg(test)]
    pub(super) struct DaclAce {
        pub sid: Vec<u8>,
        pub ace_type: u8,
        pub flags: u8,
        pub mask: u32,
    }

    pub(super) fn restrict_to_current_user(path: &Path, directory: bool) -> io::Result<()> {
        let wide = wide_path(path);
        let (mut sid, _) = current_user_sid()?;
        let trustee = TRUSTEE_W {
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: sid.as_mut_ptr().cast(),
            ..Default::default()
        };
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS,
            grfAccessMode: SET_ACCESS,
            grfInheritance: if directory {
                SUB_CONTAINERS_AND_OBJECTS_INHERIT
            } else {
                NO_INHERITANCE
            },
            Trustee: trustee,
        };
        let mut acl: *mut ACL = ptr::null_mut();
        let status = unsafe { SetEntriesInAclW(1, &entry, ptr::null(), &mut acl) };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        // A protected DACL drops every inherited ACE, then the single explicit
        // ACE above grants the current user full control. Directories inherit
        // that ACE to the WAL/SHM files SQLite may recreate later.
        let status = unsafe {
            SetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                acl,
                ptr::null(),
            )
        };
        unsafe { LocalFree(acl.cast()) };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(())
    }

    /// Query the current user's token and copy its SID into a 4-byte-aligned
    /// buffer, because a SID's sub-authorities are `u32` aligned. The returned
    /// words are a private copy owned by this process.
    fn current_user_sid() -> io::Result<(Vec<u32>, usize)> {
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut needed = 0u32;
            // This first call is expected to fail with ERROR_INSUFFICIENT_BUFFER;
            // only the required length is used.
            GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
            if needed == 0 {
                let error = io::Error::last_os_error();
                CloseHandle(token);
                return Err(error);
            }
            // TOKEN_USER contains pointers, so the buffer must be pointer aligned.
            let mut buffer = vec![0usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
            let mut written = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut written,
            );
            CloseHandle(token);
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let token_user = &*buffer.as_ptr().cast::<TOKEN_USER>();
            let length = GetLengthSid(token_user.User.Sid) as usize;
            if length == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut sid = vec![0u32; length.div_ceil(std::mem::size_of::<u32>())];
            if CopySid(length as u32, sid.as_mut_ptr().cast(), token_user.User.Sid) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((sid, length))
        }
    }

    #[cfg(test)]
    pub(super) fn current_user_sid_bytes() -> io::Result<Vec<u8>> {
        let (words, length) = current_user_sid()?;
        let bytes = unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), length) };
        Ok(bytes.to_vec())
    }

    /// Read the DACL back so a test can prove exactly which SIDs remain.
    #[cfg(test)]
    pub(super) fn dacl_entries(path: &Path) -> io::Result<Vec<DaclAce>> {
        let wide = wide_path(path);
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut dacl,
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let result = (|| {
            if dacl.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "state path has no DACL",
                ));
            }
            let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
            let ok = unsafe {
                GetAclInformation(
                    dacl,
                    (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                    std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut entries = Vec::with_capacity(info.AceCount as usize);
            for index in 0..info.AceCount {
                let mut ace: *mut core::ffi::c_void = ptr::null_mut();
                if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                let header = unsafe { &*ace.cast::<ACE_HEADER>() };
                let allowed = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
                let sid_ptr = ptr::addr_of!(allowed.SidStart).cast::<u8>();
                let sid_len = unsafe { GetLengthSid(sid_ptr as PSID) } as usize;
                let sid = unsafe { std::slice::from_raw_parts(sid_ptr, sid_len) }.to_vec();
                entries.push(DaclAce {
                    sid,
                    ace_type: header.AceType,
                    flags: header.AceFlags,
                    mask: allowed.Mask,
                });
            }
            Ok(entries)
        })();
        unsafe { LocalFree(descriptor.cast()) };
        result
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        OsStr::new(path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::windows_acl::{current_user_sid_bytes, dacl_entries};
    use super::*;

    use windows_sys::Win32::Security::{INHERITED_ACE, SUB_CONTAINERS_AND_OBJECTS_INHERIT};
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;

    #[test]
    fn state_directory_and_state_files_grant_only_the_current_user() {
        let root = tempfile::tempdir().expect("temp dir");
        let state = root.path().join("state");
        std::fs::create_dir_all(&state).expect("create state directory");
        secure_state_directory(&state).expect("secure state directory");
        let lock = state.join("hub.lock");
        std::fs::write(&lock, b"lock").expect("write lock file");
        secure_state_file(&lock).expect("secure lock file");

        let expected = current_user_sid_bytes().expect("current user SID");
        for path in [&state, &lock] {
            let entries = dacl_entries(path).expect("read DACL");
            assert_eq!(
                entries.len(),
                1,
                "the protected DACL must contain only the current user: {path:?}"
            );
            let entry = &entries[0];
            assert_eq!(entry.sid, expected, "the only SID is the current user");
            assert_eq!(entry.ace_type as u32, ACCESS_ALLOWED_ACE_TYPE);
            assert_eq!(entry.flags & INHERITED_ACE as u8, 0, "no inherited ACE");
            assert_eq!(entry.mask, FILE_ALL_ACCESS);
            if path == &state {
                assert_eq!(
                    entry.flags & SUB_CONTAINERS_AND_OBJECTS_INHERIT as u8,
                    SUB_CONTAINERS_AND_OBJECTS_INHERIT as u8,
                    "children created later must inherit the private ACE"
                );
            }
        }
    }
}
