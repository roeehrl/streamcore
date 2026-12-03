//! A host's local IPC over a named pipe, for example the pipe a second launch uses to reach the
//! instance that runs: only the current user may open it, and a client checks that the server it
//! reached is the current user's before it trusts it.
//!
//! **Why both.** A pipe created with the default security can be opened by other users (the
//! default DACL lets everyone read, for one), and its name is a global name: another user's
//! process can create a pipe of that name first and wait for this user's launches to connect to
//! it. So the server gives other users no access at all ([`same_user_pipe_server`]), and a client
//! asks Windows which process serves the pipe it opened and whose it is
//! ([`pipe_server_is_same_user`]) before it sends anything.
//!
//! The rule (the security descriptor) is portable and tested on every platform; the pipes are
//! tokio's, built on Windows with the `ipc` feature.

/// The security descriptor, in SDDL, of a pipe only `user_sid` and LocalSystem may use: a
/// protected DACL (nothing inherited) with full access for each, and nothing for anybody else,
/// administrators included. `None` for a string that is not a plain SID ("S-1-5-21-..."), so
/// nothing else can reach the descriptor.
pub fn same_user_sddl(user_sid: &str) -> Option<String> {
    let mut parts = user_sid.split('-');
    let plain = parts.next() == Some("S")
        && parts.clone().count() >= 2
        && parts.all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    plain.then(|| format!("D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})"))
}

/// Creates a server end of the pipe `name` (`\\.\pipe\...`) that only the current user and
/// LocalSystem can open (see [`same_user_sddl`]), that refuses clients on other computers
/// (`PIPE_REJECT_REMOTE_CLIENTS`), and whose handle child processes do not inherit.
///
/// `first_instance`: create the pipe only if no instance of that name exists yet
/// (`FILE_FLAG_FIRST_PIPE_INSTANCE`); it fails with access denied when one does, whoever made
/// it. A single-instance host creates its first server with `true`, so it never joins a pipe
/// somebody else made first, and each further instance (to take the next client while it
/// answers one) with `false`.
///
/// Call it inside a tokio runtime with I/O enabled, as tokio's own `ServerOptions::create`.
#[cfg(all(windows, feature = "ipc"))]
pub fn same_user_pipe_server(
    name: impl AsRef<std::ffi::OsStr>,
    first_instance: bool,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use crate::win::sys::pipe;
    let user = pipe::current_user_sid()?;
    let sddl = same_user_sddl(&user)
        .ok_or_else(|| std::io::Error::other(format!("unexpected user SID {user:?}")))?;
    let descriptor = pipe::SecurityDescriptor::from_sddl(&sddl)?;
    let mut options = tokio::net::windows::named_pipe::ServerOptions::new();
    options
        .first_pipe_instance(first_instance)
        .reject_remote_clients(true);
    pipe::create_server(&options, name.as_ref(), &descriptor)
}

/// Whether the process serving the pipe `client` is connected to runs as the current user
/// (`GetNamedPipeServerProcessId`, then the user of that process's token). A client calls it
/// right after it connects and before it sends anything; false means somebody else's process
/// made the pipe, and the client disconnects.
///
/// An error means it could not be told: the server process is gone, or this process may not
/// query it, which another user's process usually forbids. Treat an error as false.
#[cfg(all(windows, feature = "ipc"))]
pub fn pipe_server_is_same_user(
    client: &tokio::net::windows::named_pipe::NamedPipeClient,
) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;

    use crate::win::sys::pipe;
    let server = pipe::server_process_id(client.as_raw_handle())?;
    Ok(pipe::process_user_sid(server)? == pipe::current_user_sid()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_descriptor_allows_the_user_and_local_system_only() {
        assert_eq!(
            same_user_sddl("S-1-5-21-1111111111-2222222222-3333333333-1001").as_deref(),
            Some("D:P(A;;GA;;;SY)(A;;GA;;;S-1-5-21-1111111111-2222222222-3333333333-1001)")
        );
        assert_eq!(
            same_user_sddl("S-1-5-18").as_deref(),
            Some("D:P(A;;GA;;;SY)(A;;GA;;;S-1-5-18)")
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

    /// On a real Windows computer, inside one process: a server only this user can open, a
    /// client that finds the server is its own user's, and a second first instance refused.
    /// `examples/pipe.rs` does the same across two processes.
    #[cfg(all(windows, feature = "ipc"))]
    mod on_windows {
        use super::super::*;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::ClientOptions;

        #[tokio::test]
        async fn a_same_user_pipe_round_trip() {
            let name = format!(r"\\.\pipe\streamcore-ipc-test-{}", std::process::id());
            let server = same_user_pipe_server(&name, true).expect("server");
            assert!(
                same_user_pipe_server(&name, true).is_err(),
                "a second first instance"
            );
            let mut client = ClientOptions::new().open(&name).expect("client");
            server.connect().await.expect("connect");
            assert!(pipe_server_is_same_user(&client).expect("server's user"));
            client.write_all(b"hello").await.expect("write");
            let mut server = server;
            let mut read = [0u8; 5];
            server.read_exact(&mut read).await.expect("read");
            assert_eq!(&read, b"hello");
        }
    }
}
