//! Checks `streamcore_input_windows::ipc` across two processes: a server only this user can open
//! and that this user owns, a client in a second process that the server finds is its own user and
//! that finds the server is its own user's, a message exchanged, and a second first instance of
//! the same name refused:
//!
//! ```text
//! cargo run -p streamcore-input-windows --features ipc --example pipe -- --out pipe.txt
//! ```
//!
//! It changes nothing outside itself: the pipe has a name of its own (with this process's ID) and
//! goes when the example ends. Each check prints `PASS` or `FAIL`, the last line is
//! `PIPE <n> passed, <m> failed`, and the exit code is 1 when anything failed. `--out <path>`
//! writes the same lines to a file, for a launch with no console.

#[cfg(not(windows))]
fn main() {
    println!("pipe: this example checks Windows named pipes; nothing was run");
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let code = match args.iter().position(|arg| arg == "--client") {
        Some(at) => runtime.block_on(pipe::client(args.get(at + 1).cloned().unwrap_or_default())),
        None => runtime.block_on(pipe::server(&args)),
    };
    std::process::exit(code);
}

#[cfg(windows)]
mod pipe {
    use std::fs::File;
    use std::io::Write;
    use std::time::Duration;

    use streamcore_input_windows::ipc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ClientOptions;
    use tokio::time::timeout;

    const LIMIT: Duration = Duration::from_secs(10);

    struct Out {
        file: Option<File>,
        passed: u32,
        failed: u32,
    }

    impl Out {
        fn line(&mut self, text: &str) {
            println!("{text}");
            if let Some(file) = &mut self.file {
                let _ = writeln!(file, "{text}");
            }
        }

        fn check(&mut self, pass: bool, what: &str) {
            if pass {
                self.passed += 1;
            } else {
                self.failed += 1;
            }
            self.line(&format!("{} {what}", if pass { "PASS" } else { "FAIL" }));
        }
    }

    /// The second process: connects, checks whose the server is, says hello, reads the answer.
    /// Exit code 0 only when all of that worked.
    pub async fn client(name: String) -> i32 {
        let run = async {
            let mut pipe = ClientOptions::new().open(&name)?;
            if !ipc::pipe_server_is_same_user(&pipe)? {
                return Err(std::io::Error::other("the server is another user's"));
            }
            pipe.write_all(b"hello").await?;
            let mut answer = [0u8; 2];
            pipe.read_exact(&mut answer).await?;
            Ok::<_, std::io::Error>(&answer == b"ok")
        };
        match timeout(LIMIT, run).await {
            Ok(Ok(true)) => 0,
            Ok(Ok(false)) => {
                eprintln!("client: wrong answer");
                2
            }
            Ok(Err(error)) => {
                eprintln!("client: {error}");
                3
            }
            Err(_) => {
                eprintln!("client: timed out");
                4
            }
        }
    }

    pub async fn server(args: &[String]) -> i32 {
        let file = args
            .iter()
            .position(|arg| arg == "--out")
            .and_then(|at| args.get(at + 1))
            .and_then(|path| File::create(path).ok());
        let mut out = Out {
            file,
            passed: 0,
            failed: 0,
        };
        let name = format!(r"\\.\pipe\streamcore-ipc-example-{}", std::process::id());

        out.check(
            ipc::same_user_sddl("S-1-5-18").is_some() && ipc::same_user_sddl("WD").is_none(),
            "the descriptor takes plain SIDs only",
        );

        let server = match ipc::same_user_pipe_server(&name, true) {
            Ok(server) => server,
            Err(error) => {
                out.check(false, &format!("create the first instance: {error}"));
                return finish(&mut out);
            }
        };
        out.check(true, "create the first instance");
        let second = ipc::same_user_pipe_server(&name, true);
        out.check(
            second.is_err(),
            &format!(
                "a second first instance is refused: {:?}",
                second.as_ref().err().map(|error| error.kind())
            ),
        );
        let further = ipc::same_user_pipe_server(&name, false);
        out.check(
            further.is_ok(),
            &format!(
                "a further instance is allowed: {:?}",
                further.as_ref().err().map(ToString::to_string)
            ),
        );
        drop(further);

        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(error) => {
                out.check(false, &format!("find this example: {error}"));
                return finish(&mut out);
            }
        };
        let mut child = match std::process::Command::new(exe)
            .arg("--client")
            .arg(&name)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                out.check(false, &format!("start the client: {error}"));
                return finish(&mut out);
            }
        };

        let mut server = server;
        let exchange = async {
            ipc::connect_same_user(&server).await?;
            let mut hello = [0u8; 5];
            server.read_exact(&mut hello).await?;
            server.write_all(b"ok").await?;
            server.flush().await?;
            Ok::<_, std::io::Error>(hello)
        };
        match timeout(LIMIT, exchange).await {
            Ok(Ok(hello)) => out.check(
                &hello == b"hello",
                "the server finds the client is its own user and reads its hello",
            ),
            Ok(Err(error)) => out.check(false, &format!("the exchange: {error}")),
            Err(_) => out.check(false, "the exchange: timed out"),
        }
        let waited = timeout(LIMIT, async {
            loop {
                match child.try_wait() {
                    Ok(None) => tokio::time::sleep(Duration::from_millis(20)).await,
                    done => return done,
                }
            }
        })
        .await;
        match waited {
            Ok(Ok(Some(status))) => out.check(
                status.success(),
                &format!("the client found the server is its own user's ({status})"),
            ),
            Ok(Ok(None)) => unreachable!("the wait returns only once the client has exited"),
            Ok(Err(error)) => out.check(false, &format!("the client: {error}")),
            Err(_) => {
                let _ = child.kill();
                out.check(false, "the client: timed out");
            }
        }
        finish(&mut out)
    }

    fn finish(out: &mut Out) -> i32 {
        let line = format!("PIPE {} passed, {} failed", out.passed, out.failed);
        out.line(&line);
        i32::from(out.failed > 0)
    }
}
