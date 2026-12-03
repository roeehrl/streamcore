//! Named-pipe security for [`crate::ipc`]: the current user's SID, a security descriptor from
//! SDDL, creating a tokio pipe server with it, the owner of a pipe, the user a pipe's server
//! process runs as, and the user a pipe's client is.

use std::ffi::{OsStr, c_void};
use std::io;
use std::os::windows::io::RawHandle;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, RevertToSelf,
    SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, ImpersonateNamedPipeClient};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcess, OpenProcessToken, OpenThreadToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::core::{HSTRING, PWSTR};

fn io_error(error: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(error.code().0 & 0xFFFF)
}

/// A kernel handle this module opened, closed when dropped.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by this module and is closed exactly once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The SID of the user a process token belongs to, as a string ("S-1-5-21-...").
fn token_user(token: &Owned) -> io::Result<String> {
    let mut needed = 0u32;
    // SAFETY: a size query: no buffer, and `needed` is a live u32 the call writes. It fails
    // with "insufficient buffer" by design, which is why the result is not checked.
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) };
    // u64s, so the TOKEN_USER at the start of the buffer is aligned for its pointer.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
    let size = u32::try_from(buffer.len() * 8).map_err(|_| io::Error::other("token too large"))?;
    // SAFETY: `buffer` is writable for `size` bytes, and `needed` is a live u32.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut needed,
        )
    }
    .map_err(io_error)?;
    // SAFETY: the call filled the buffer with a TOKEN_USER at its start (aligned, see above),
    // whose SID pointer points into the same buffer, alive until this function returns.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    sid_string(user.User.Sid)
}

/// A SID as a string ("S-1-5-21-..."). `sid` must point to a valid SID for the call.
fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: the caller passes a valid SID; the call allocates the string, freed below.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.map_err(io_error)?;
    // SAFETY: the call returned a NUL-terminated string it allocated.
    let sid = unsafe { text.to_string() };
    // SAFETY: frees the string ConvertSidToStringSidW allocated, once.
    let _ = unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    sid.map_err(|_| io::Error::other("the SID is not valid UTF-16"))
}

fn process_token(process: HANDLE) -> io::Result<Owned> {
    let mut token = HANDLE::default();
    // SAFETY: `process` is a process handle with query access; `token` is a live HANDLE the
    // call writes, closed by `Owned`.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.map_err(io_error)?;
    Ok(Owned(token))
}

/// The SID of the user this process runs as.
pub fn current_user_sid() -> io::Result<String> {
    // SAFETY: returns a pseudo handle to this process, which needs no closing.
    let process = unsafe { GetCurrentProcess() };
    token_user(&process_token(process)?)
}

/// The SID of the user a process runs as. Fails when the process is gone, or when this process
/// may not query it (another user's process, usually).
pub fn process_user_sid(pid: u32) -> io::Result<String> {
    // SAFETY: opens a process by ID with the least access that reads its token; closed by
    // `Owned`.
    let process =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.map_err(io_error)?;
    let process = Owned(process);
    token_user(&process_token(process.0)?)
}

/// The process at the server end of a pipe whose client end is `pipe`.
pub fn server_process_id(pipe: RawHandle) -> io::Result<u32> {
    let mut pid = 0u32;
    // SAFETY: `pipe` is the caller's open pipe handle, borrowed for the call; `pid` is a live
    // u32 the call writes.
    unsafe { GetNamedPipeServerProcessId(HANDLE(pipe), &mut pid) }.map_err(io_error)?;
    Ok(pid)
}

/// The owner of the pipe `pipe` is an end of (either end), as a SID string: the owner the pipe's
/// first instance was created with, which every later instance of the name shares. A process can
/// make itself or a group in its token the owner, never another user.
pub fn pipe_owner_sid(pipe: RawHandle) -> io::Result<String> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `pipe` is the caller's open pipe handle, borrowed for the call (both ends are
    // opened with read access, which includes READ_CONTROL); `owner` and `descriptor` are live
    // locals the call writes. The owner points into the descriptor, which the call allocates and
    // which is freed below, after the last use of the owner.
    let result = unsafe {
        GetSecurityInfo(
            HANDLE(pipe),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    };
    if result != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(result.0 as i32));
    }
    let sid = if owner.is_invalid() {
        Err(io::Error::other("the pipe has no owner"))
    } else {
        sid_string(owner)
    };
    // SAFETY: frees the descriptor GetSecurityInfo allocated, once; `owner` is not used after.
    let _ = unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    sid
}

/// The user the client at the other end of the server end `pipe` is, as a SID string: the user of
/// the token the client opened the pipe with, read by impersonating it on the calling thread for
/// the moment it takes (`ImpersonateNamedPipeClient`, the token, `RevertToSelf`). Unlike a process
/// ID, this cannot name another process later. Fails when the client allowed only anonymous
/// impersonation, or is gone.
///
/// Should the calling thread fail to stop impersonating, the process is aborted: carrying on
/// would run this process's code as the client.
pub fn client_user_sid(pipe: RawHandle) -> io::Result<String> {
    // SAFETY: `pipe` is the caller's server end of a connected pipe, borrowed for the call. A
    // success makes the calling thread impersonate the client, undone below on every path.
    unsafe { ImpersonateNamedPipeClient(HANDLE(pipe)) }.map_err(io_error)?;
    let user = (|| {
        let mut token = HANDLE::default();
        // SAFETY: a pseudo handle to the calling thread, and `token` a live HANDLE the call
        // writes, closed by `Owned`. "Open as self": the access check is made against this
        // process's token, which an identification-level client token could not pass.
        unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token) }
            .map_err(io_error)?;
        token_user(&Owned(token))
    })();
    // SAFETY: ends the impersonation started above; no arguments.
    if unsafe { RevertToSelf() }.is_err() {
        std::process::abort();
    }
    user
}

/// A security descriptor made from SDDL, freed when dropped.
pub struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl SecurityDescriptor {
    pub fn from_sddl(sddl: &str) -> io::Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the SDDL is a NUL-terminated string that outlives the call; the call
        // allocates the descriptor, freed in `drop`.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(io_error)?;
        Ok(Self(descriptor))
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: frees the descriptor the conversion allocated, once.
        let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// Creates a pipe server with `options`, whose pipe gets `descriptor`. The handle is not
/// inherited by child processes.
pub fn create_server(
    options: &ServerOptions,
    name: &OsStr,
    descriptor: &SecurityDescriptor,
) -> io::Result<NamedPipeServer> {
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: `attributes` is a valid SECURITY_ATTRIBUTES that lives through the call, and the
    // descriptor it points to is alive (borrowed) for as long; the pipe copies it.
    unsafe {
        options.create_with_security_attributes_raw(name, (&raw mut attributes).cast::<c_void>())
    }
}
