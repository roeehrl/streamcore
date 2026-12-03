//! Named-pipe security for [`crate::ipc`]: the current user's SID, a security descriptor from
//! SDDL, creating a tokio pipe server with it, and the user a pipe's server process runs as.

use std::ffi::{OsStr, c_void};
use std::io;
use std::os::windows::io::RawHandle;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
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
    let mut text = PWSTR::null();
    // SAFETY: the SID is valid (see above); the call allocates the string, freed below.
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) }.map_err(io_error)?;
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
