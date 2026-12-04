//! A host's local IPC over a named pipe, for example the pipe a second launch uses to reach the
//! instance that runs: only the current user may open it, the server checks who each client is,
//! and a client checks that the pipe it reached is the current user's before it trusts it.
//!
//! **Why all three.** A pipe created with the default security can be opened by other users (the
//! default DACL lets everyone read, for one), and its name is a global name: another user's
//! process can create a pipe of that name first, with a DACL that lets anybody in, and wait for
//! this user's launches to connect to it. So:
//!
//! - The pipe gives other users no access at all and is owned by the current user
//!   ([`same_user_sddl`], [`same_user_pipe_server`]). Every instance of a name shares the first
//!   instance's security, so [`same_user_pipe_server`] also refuses an instance whose pipe is
//!   not the current user's: one that joined a pipe somebody else made.
//! - The server asks Windows who each client is ([`connect_same_user`],
//!   [`client_is_same_user`]) before it reads a request, so a client of another user is turned
//!   away even if the DACL let it in.
//! - A client checks that the pipe it opened is owned by the current user and served by a process
//!   of the current user ([`pipe_server_is_same_user`]) before it sends anything.
//!
//! **A single-instance host**, in outline:
//!
//! ```text
//! let mut server = same_user_pipe_server(NAME, true)?; // fails if the name is taken: stop
//! loop {
//!     match connect_same_user(&server).await {
//!         Ok(()) => {}
//!         Err(e) if e.kind() == PermissionDenied => continue, // another user's client, gone
//!         Err(e) => return Err(e),
//!     }
//!     // Make the next instance while the connected one still holds the name.
//!     let next = same_user_pipe_server(NAME, false)?;
//!     let client = std::mem::replace(&mut server, next);
//!     // ... answer `client` ...
//! }
//! ```
//!
//! While the host has an instance of the name, nobody else can create the pipe. Should it ever
//! have none (an error path dropped them all), it starts over with `first_instance: true`, and
//! stops if that fails. Were it to get that wrong, it still fails closed: a `first_instance:
//! false` instance that joined another user's pipe is refused at creation, and that user's
//! clients by [`connect_same_user`].
//!
//! The rule (the security descriptor) is portable and tested on every platform; the pipes are
//! tokio's, built on Windows with the `ipc` feature.

/// The security descriptor, in SDDL, of a pipe owned by `user_sid` that only `user_sid` and
/// LocalSystem may use: that owner, and a protected DACL (nothing inherited) with full access for
/// each and nothing for anybody else, administrators included. The owner is set rather than left
/// to the creator's default (which is the Administrators group for an elevated process), so a
/// client can check it ([`pipe_server_is_same_user`]); no other user's process, short of an
/// administrator's, can make a pipe it owns. `None` for a string that is not a plain SID ("S-1-5-21-..."), so nothing else can
/// reach the descriptor.
pub fn same_user_sddl(user_sid: &str) -> Option<String> {
    let mut parts = user_sid.split('-');
    let plain = parts.next() == Some("S")
        && parts.clone().count() >= 2
        && parts.all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    plain.then(|| format!("O:{user_sid}D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})"))
}

/// Creates a server end of the pipe `name` (`\\.\pipe\...`) that only the current user and
/// LocalSystem can open (see [`same_user_sddl`]), that refuses clients on other computers
/// (`PIPE_REJECT_REMOTE_CLIENTS`), and whose handle child processes do not inherit.
///
/// `first_instance`: create the pipe only if no instance of that name exists yet
/// (`FILE_FLAG_FIRST_PIPE_INSTANCE`); it fails with access denied when one does, whoever made
/// it. A single-instance host creates its first server with `true`, so it never joins a pipe
/// somebody else made first, and each further instance (to take the next client while it
/// answers one) with `false`, while an instance it made still exists (see the module docs).
///
/// Either way, the instance is refused ([`std::io::ErrorKind::PermissionDenied`]) when the pipe
/// it belongs to is not owned by the current user: a further instance shares the security of the
/// name's first instance, which another user's process may have made with a DACL that let this
/// one join. Accept clients with [`connect_same_user`], not `connect` alone.
///
/// Call it inside a tokio runtime with I/O enabled, as tokio's own `ServerOptions::create`.
#[cfg(all(windows, feature = "ipc"))]
pub fn same_user_pipe_server(
    name: impl AsRef<std::ffi::OsStr>,
    first_instance: bool,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use std::os::windows::io::AsRawHandle;

    use crate::win::sys::pipe;
    let user = pipe::current_user_sid()?;
    let sddl = same_user_sddl(&user)
        .ok_or_else(|| std::io::Error::other(format!("unexpected user SID {user:?}")))?;
    let descriptor = pipe::SecurityDescriptor::from_sddl(&sddl)?;
    let mut options = tokio::net::windows::named_pipe::ServerOptions::new();
    options
        .first_pipe_instance(first_instance)
        .reject_remote_clients(true);
    let server = pipe::create_server(&options, name.as_ref(), &descriptor)?;
    let owner = pipe::pipe_owner_sid(server.as_raw_handle())?;
    if owner != user {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("the pipe is owned by {owner}, not by this user"),
        ));
    }
    Ok(server)
}

/// Whether the client connected to `server` is the current user: the user of the token it opened
/// the pipe with, which Windows keeps for the pipe (impersonated for a moment on the calling
/// thread to read it; see `ImpersonateNamedPipeClient`). Unlike a process ID, it cannot come to
/// name another process. Call it after the connection is made and before reading a request;
/// [`connect_same_user`] does both.
///
/// An error means it could not be told: the client has gone, or it opened the pipe allowing only
/// anonymous impersonation (`SECURITY_ANONYMOUS`). Treat an error as false. A client opened with
/// tokio's `ClientOptions` defaults (identification level) can be told.
#[cfg(all(windows, feature = "ipc"))]
pub fn client_is_same_user(
    server: &tokio::net::windows::named_pipe::NamedPipeServer,
) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;

    use crate::win::sys::pipe;
    Ok(pipe::client_user_sid(server.as_raw_handle())? == pipe::current_user_sid()?)
}

/// Waits for a client to connect to `server`, then checks that it is the current user
/// ([`client_is_same_user`]). A client that is not, or cannot be told, is disconnected and the
/// answer is [`std::io::ErrorKind::PermissionDenied`]; `server` can then wait for the next one.
/// Other errors are `connect`'s.
#[cfg(all(windows, feature = "ipc"))]
pub async fn connect_same_user(
    server: &tokio::net::windows::named_pipe::NamedPipeServer,
) -> std::io::Result<()> {
    server.connect().await?;
    match client_is_same_user(server) {
        Ok(true) => Ok(()),
        answer => {
            let _ = server.disconnect();
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                match answer {
                    Ok(_) => "the client is another user".to_owned(),
                    Err(error) => format!("the client's user cannot be told: {error}"),
                },
            ))
        }
    }
}

/// Whether the pipe `client` is connected to is the current user's: its owner is the current
/// user (no other user's process can make a pipe that is), and the process serving it runs as the
/// current user (`GetNamedPipeServerProcessId`, then the user of that process's token). A client
/// calls it right after it connects and before it sends anything; false means somebody else
/// made the pipe, and the client disconnects.
///
/// The owner is the check that cannot be fooled: a process ID could be reused if the server
/// process exited while another process kept its end open. The server process is checked as well,
/// so a pipe made by a process that could set any owner (LocalSystem, an administrator) is not
/// taken for this user's.
///
/// An error means it could not be told: the server process is gone, or this process may not
/// query it, which another user's process usually forbids. Treat an error as false.
#[cfg(all(windows, feature = "ipc"))]
pub fn pipe_server_is_same_user(
    client: &tokio::net::windows::named_pipe::NamedPipeClient,
) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;

    use crate::win::sys::pipe;
    let user = pipe::current_user_sid()?;
    if pipe::pipe_owner_sid(client.as_raw_handle())? != user {
        return Ok(false);
    }
    let server = pipe::server_process_id(client.as_raw_handle())?;
    Ok(pipe::process_user_sid(server)? == user)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_descriptor_allows_the_user_and_local_system_only() {
        assert_eq!(
            same_user_sddl("S-1-5-21-1111111111-2222222222-3333333333-1001").as_deref(),
            Some(
                "O:S-1-5-21-1111111111-2222222222-3333333333-1001\
                 D:P(A;;GA;;;SY)(A;;GA;;;S-1-5-21-1111111111-2222222222-3333333333-1001)"
            )
        );
        assert_eq!(
            same_user_sddl("S-1-5-18").as_deref(),
            Some("O:S-1-5-18D:P(A;;GA;;;SY)(A;;GA;;;S-1-5-18)")
        );
    }

    #[test]
    fn anything_but_a_plain_sid_is_refused() {
        for bad in [
            "",
            "S",
            "S-1",
            "S-1-",
            "s-1-5-18",
            "WD",
            "S-1-5-18)(A;;GA;;;WD",
            "S-1-5-x",
            "S--5-18",
            "S-1-5-18 ",
        ] {
            assert_eq!(same_user_sddl(bad), None, "{bad:?}");
        }
    }

    /// On a real Windows computer, inside one process: a server only this user can open and
    /// that this user owns, a client the server finds is its own user, a client that finds the
    /// server is its own user's, a second first instance refused, a further instance allowed, and
    /// a client that allows only anonymous impersonation turned away. `examples/pipe.rs` does the
    /// same across two processes.
    #[cfg(all(windows, feature = "ipc"))]
    mod on_windows {
        use super::super::*;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::ClientOptions;

        /// `SECURITY_ANONYMOUS`: the server may not learn who the client is.
        const SECURITY_ANONYMOUS: u32 = 0;

        #[tokio::test]
        async fn a_same_user_pipe_round_trip() {
            let name = format!(r"\\.\pipe\streamcore-ipc-test-{}", std::process::id());
            let server = same_user_pipe_server(&name, true).expect("server");
            assert!(
                same_user_pipe_server(&name, true).is_err(),
                "a second first instance"
            );
            let further = same_user_pipe_server(&name, false).expect("a further instance");
            drop(further);
            let mut client = ClientOptions::new().open(&name).expect("client");
            connect_same_user(&server).await.expect("connect");
            assert!(client_is_same_user(&server).expect("client's user"));
            assert!(pipe_server_is_same_user(&client).expect("server's user"));
            client.write_all(b"hello").await.expect("write");
            let mut server = server;
            let mut read = [0u8; 5];
            server.read_exact(&mut read).await.expect("read");
            assert_eq!(&read, b"hello");
        }

        #[tokio::test]
        async fn a_client_that_cannot_be_told_is_turned_away() {
            let name = format!(r"\\.\pipe\streamcore-ipc-anonymous-{}", std::process::id());
            let server = same_user_pipe_server(&name, true).expect("server");
            let _client = ClientOptions::new()
                .security_qos_flags(SECURITY_ANONYMOUS)
                .open(&name)
                .expect("client");
            let refused = connect_same_user(&server).await.expect_err("refused");
            assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
        }
    }
}
