//! Owner-only Windows objects used by the local DSH transport.

use std::ffi::{c_void, OsStr};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Component, Path, Prefix};
use std::ptr::{null_mut, NonNull};

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{
    LocalFree, ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SE_FILE_OBJECT, SE_KERNEL_OBJECT, SE_OBJECT_TYPE,
};
use windows_sys::Win32::Security::{
    EqualSid, GetAce, GetSecurityDescriptorControl, GetTokenInformation, TokenUser,
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PSID, SECURITY_ATTRIBUTES, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
    FILE_READ_ATTRIBUTES, READ_CONTROL,
};
use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

struct LocalAllocation(NonNull<c_void>);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // The Win32 routines below allocate these objects with LocalAlloc.
        unsafe { LocalFree(self.0.as_ptr()) };
    }
}

fn widestring(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "DSH endpoint is not private",
    )
}

/// Uses the current process's user SID even when its token is elevated.
pub struct OwnerAccess {
    token_user: Vec<usize>,
    pipe: LocalAllocation,
}

impl OwnerAccess {
    pub fn current() -> io::Result<Self> {
        let mut token = null_mut();
        // The process handle is a pseudo-handle. OpenProcessToken returns an owned handle.
        check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut bytes = 0;
        let result = unsafe {
            GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut bytes)
        };
        if result != 0
            || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
            || (bytes as usize) < size_of::<TOKEN_USER>()
        {
            return Err(io::Error::other(
                "could not determine the Windows user SID size",
            ));
        }
        let mut token_user = vec![0; (bytes as usize).div_ceil(size_of::<usize>())];
        check(unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                token_user.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
            )
        })?;
        let sid = unsafe { (*token_user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let mut string = null_mut();
        check(unsafe { ConvertSidToStringSidW(sid, &mut string) })?;
        let string = LocalAllocation(NonNull::new(string.cast()).ok_or_else(denied)?);
        // ConvertSidToStringSidW guarantees that its allocation is NUL-terminated.
        let mut end = string.0.as_ptr().cast::<u16>();
        while unsafe { *end } != 0 {
            end = unsafe { end.add(1) };
        }
        let start = string.0.as_ptr().cast::<u16>();
        let sid_text = String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(start, end.offset_from(start) as usize)
        });
        let pipe = Self::descriptor(&format!("O:{sid_text}D:P(A;;GA;;;{sid_text})"))?;
        Ok(Self { token_user, pipe })
    }

    fn descriptor(sddl: &str) -> io::Result<LocalAllocation> {
        let wide = widestring(OsStr::new(sddl));
        let mut descriptor = null_mut();
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        })?;
        Ok(LocalAllocation(
            NonNull::new(descriptor).ok_or_else(denied)?,
        ))
    }

    fn attributes(descriptor: &LocalAllocation) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.as_ptr(),
            bInheritHandle: 0,
        }
    }

    fn verify(&self, handle: RawHandle, kind: SE_OBJECT_TYPE, protected: bool) -> io::Result<()> {
        let mut owner = null_mut();
        let mut acl: *mut ACL = null_mut();
        let mut descriptor = null_mut();
        // All returned pointers are borrowed from the descriptor allocation.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                kind,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let descriptor = LocalAllocation(NonNull::new(descriptor).ok_or_else(denied)?);
        let sid: PSID = unsafe { (*self.token_user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        if owner.is_null()
            || acl.is_null()
            || unsafe { EqualSid(owner, sid) } == 0
            || unsafe { (*acl).AceCount } != 1
        {
            return Err(denied());
        }
        if protected {
            let (mut control, mut revision) = (0, 0);
            check(unsafe {
                GetSecurityDescriptorControl(descriptor.0.as_ptr(), &mut control, &mut revision)
            })?;
            if control & SE_DACL_PROTECTED == 0 {
                return Err(denied());
            }
        }
        let mut ace = null_mut();
        check(unsafe { GetAce(acl, 0, &mut ace) })?;
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
            || usize::from(header.AceSize) < size_of::<ACCESS_ALLOWED_ACE>()
        {
            return Err(denied());
        }
        let trustee = unsafe {
            ace.cast::<u8>()
                .add(offset_of!(ACCESS_ALLOWED_ACE, SidStart))
                .cast()
        };
        if unsafe { EqualSid(trustee, sid) } == 0 {
            return Err(denied());
        }
        Ok(())
    }

    fn open_local(&self, path: &Path, directory: bool) -> io::Result<File> {
        let file = OpenOptions::new()
            .access_mode(if directory {
                READ_CONTROL | FILE_READ_ATTRIBUTES
            } else {
                FILE_GENERIC_READ
            })
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let metadata = file.metadata()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || if directory {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            }
        {
            return Err(denied());
        }
        self.verify(file.as_raw_handle(), SE_FILE_OBJECT, true)?;
        Ok(file)
    }

    pub fn ensure_directory(&self, directory: &Path) -> io::Result<()> {
        Self::check_local_path(directory)?;
        let parent = directory.parent().ok_or_else(denied)?;
        std::fs::create_dir_all(parent)?;
        let wide = widestring(directory.as_os_str());
        if let Err(error) =
            check(unsafe { CreateDirectoryW(wide.as_ptr(), &Self::attributes(&self.pipe)) })
        {
            if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
                return Err(error);
            }
        }
        self.check_directory(directory)
    }

    fn check_local_path(path: &Path) -> io::Result<()> {
        match path.components().next() {
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
                    && path.is_absolute() =>
            {
                Ok(())
            }
            _ => Err(denied()),
        }
    }

    pub fn check_directory(&self, directory: &Path) -> io::Result<()> {
        Self::check_local_path(directory)?;
        self.open_local(directory, true).map(drop)
    }

    pub fn publish_pointer(&self, path: &Path, pipe_name: &str) -> io::Result<()> {
        let name = widestring(path.as_os_str());
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_WRITE,
                0,
                &Self::attributes(&self.pipe),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let result = unsafe { File::from_raw_handle(handle) }.write_all(pipe_name.as_bytes());
        if result.is_err() {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    pub fn read_pointer(&self, path: &Path) -> io::Result<String> {
        let mut name = String::new();
        self.open_local(path, false)?
            .take(128)
            .read_to_string(&mut name)?;
        Ok(name)
    }

    pub fn create_pipe(&self, name: &str, first: bool) -> io::Result<NamedPipeServer> {
        // Tokio copies SECURITY_ATTRIBUTES during the synchronous Win32 call.
        let mut attributes = Self::attributes(&self.pipe);
        unsafe {
            ServerOptions::new()
                .reject_remote_clients(true)
                .first_pipe_instance(first)
                .create_with_security_attributes_raw(
                    name,
                    (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
                )
        }
    }

    pub fn check_pipe(&self, handle: &impl AsRawHandle) -> io::Result<()> {
        self.verify(handle.as_raw_handle(), SE_KERNEL_OBJECT, false)
    }
}
