//! A check of [`Injector::bring_forward`](streamcore_input_windows::Injector::bring_forward) on a
//! real Windows PC, run in the interactive session:
//!
//! ```text
//! cargo run -p streamcore-input-windows --example bring_forward -- --out bring_forward.txt
//! ```
//!
//! It opens windows of its own (a target, a hidden one and one it closes again), and starts a
//! second copy of itself (`--front`) whose own window takes the foreground, so this process is in
//! the background and Windows' foreground lock applies to it. Then it brings its target forward:
//! from behind the other process's window, and again from minimized. It also checks that a closed
//! window is `Gone`; that a hidden one, a cloaked one (as on another virtual desktop) and one whose
//! thread has just stopped taking messages (too recently for `IsHungAppWindow`) are `Refused`,
//! the last within a second; that a stale lease is refused; and that no Alt is left down.
//!
//! Every check prints `PASS name`, `FAIL name: detail` or `SKIP name: reason` (an `INFO` line is
//! not a check); the last line is `BRING_FORWARD n passed, m failed`, and the exit code is 0 only
//! when nothing failed. `--out <path>` writes the same lines to a file, for a launch with no
//! console. It types nothing but the masked Alt taps `bring_forward` sends (Alt with an
//! unassigned key, which opens no menu), moves no pointer and changes no setting; its windows and
//! the second process are gone when it ends.

// The test windows are plain Win32, which is `unsafe` in windows-rs. The crate denies unsafe
// outside `src/win/sys`; this example allows it for itself.
#![allow(unsafe_code)]

#[cfg(not(windows))]
fn main() {
    println!(
        "bring_forward: this example brings windows forward and needs Windows; nothing was run"
    );
}

#[cfg(windows)]
fn main() {
    let front = std::env::args().any(|arg| arg == "--front");
    std::process::exit(if front { check::front() } else { check::run() });
}

#[cfg(windows)]
mod check {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::mpsc::{self, Receiver};
    use std::thread::{JoinHandle, sleep};
    use std::time::{Duration, Instant};

    use streamcore_input_windows::desktop::{self, SessionState, WindowId};
    use streamcore_input_windows::{Activation, InjectError, Injector, InputLease};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, IsIconic, IsWindow, MSG,
        PostMessageW, PostThreadMessageW, RegisterClassW, SW_MINIMIZE, ShowWindow,
        TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_QUIT, WNDCLASSW,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::{HSTRING, w};

    /// How long `bring_forward` may wait for its turn; nothing else is queued here.
    const TURN: Duration = Duration::from_secs(5);
    /// How long a check waits for Windows to show the outcome.
    const SETTLE: Duration = Duration::from_secs(3);
    const VK_MENU: i32 = 0x12;
    /// Posted to a test window, it keeps the window's thread from taking messages this long.
    const BUSY: u32 = WM_APP + 1;
    const BUSY_FOR: Duration = Duration::from_secs(3);

    fn hwnd(raw: isize) -> HWND {
        HWND(raw as *mut c_void)
    }

    fn id(raw: isize) -> WindowId {
        WindowId::from_native_id(raw as i64 as u64).expect("a window handle is not 0")
    }

    fn is_window(raw: isize) -> bool {
        // SAFETY: a query on any value; false for one that names no window.
        unsafe { IsWindow(Some(hwnd(raw))) }.as_bool()
    }

    fn is_minimized(raw: isize) -> bool {
        // SAFETY: a query on a window handle; false for one that names no window.
        unsafe { IsIconic(hwnd(raw)) }.as_bool()
    }

    fn foreground_is(raw: isize) -> bool {
        desktop::foreground_app().is_some_and(|app| app.window == id(raw))
    }

    /// Waits up to [`SETTLE`] for `done`.
    fn settles(done: impl Fn() -> bool) -> bool {
        let started = Instant::now();
        while !done() {
            if started.elapsed() > SETTLE {
                return false;
            }
            sleep(Duration::from_millis(20));
        }
        true
    }

    // The windows.

    extern "system" fn window_proc(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == BUSY {
            // The window's thread stops taking messages for a while, as a hanging app's does.
            sleep(BUSY_FOR);
            return LRESULT(0);
        }
        // SAFETY: the arguments are passed on exactly as the system delivered them; the default
        // handling of WM_CLOSE destroys the window.
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }

    /// A thread that owns windows and takes their messages, so none of them stops responding.
    struct Windows {
        handles: Vec<isize>,
        thread_id: u32,
        thread: Option<JoinHandle<()>>,
    }

    impl Windows {
        /// Opens one window per (title, visible), at staggered places.
        fn open(specs: &[(&str, bool)]) -> Result<Self, String> {
            let specs: Vec<(String, bool)> = specs
                .iter()
                .map(|(title, visible)| ((*title).to_owned(), *visible))
                .collect();
            let (created, made) = mpsc::sync_channel(1);
            let thread = std::thread::spawn(move || {
                let result = create(&specs);
                let ok = result.is_ok();
                let _ = created.send(result);
                if ok {
                    pump();
                }
            });
            let (handles, thread_id) = made
                .recv()
                .map_err(|_| "the window thread stopped".to_owned())??;
            Ok(Self {
                handles,
                thread_id,
                thread: Some(thread),
            })
        }
    }

    impl Drop for Windows {
        fn drop(&mut self) {
            // SAFETY: ends the message loop of this process's own window thread; its windows go
            // with it.
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn create(specs: &[(String, bool)]) -> Result<(Vec<isize>, u32), String> {
        let failed = |what: &str, error: windows::core::Error| format!("{what}: {error}");
        // SAFETY: a null name asks for the module of this process; the handle needs no release.
        let module = unsafe { GetModuleHandleW(None) }.map_err(|e| failed("module handle", e))?;
        let class_name = w!("StreamCoreBringForwardCheck");
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        // SAFETY: `class` is fully initialized, and the strings it points to are static. A
        // second registration in this process fails, and the class is there either way.
        let _ = unsafe { RegisterClassW(&class) };
        let mut handles = Vec::new();
        for (index, (title, visible)) in specs.iter().enumerate() {
            let offset = 80 + 60 * index as i32;
            let style = if *visible {
                WS_OVERLAPPEDWINDOW | WS_VISIBLE
            } else {
                WS_OVERLAPPEDWINDOW
            };
            // SAFETY: the class is registered in this process; the title outlives the call.
            let window = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class_name,
                    &HSTRING::from(title.as_str()),
                    style,
                    offset,
                    offset,
                    520,
                    360,
                    None,
                    None,
                    Some(module.into()),
                    None,
                )
            }
            .map_err(|e| failed("create window", e))?;
            handles.push(window.0 as isize);
        }
        // SAFETY: returns the calling thread's ID.
        Ok((handles, unsafe { GetCurrentThreadId() }))
    }

    fn pump() {
        let mut message = MSG::default();
        // SAFETY: `message` is a live MSG the calls fill and read, on the thread that owns the
        // windows. GetMessageW returns 0 on WM_QUIT and -1 on an error; both end the loop.
        unsafe {
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    /// A cloaked window (DWMWA_CLOAK, as Windows cloaks one on another virtual desktop) is
    /// refused, though it is visible.
    fn cloaked(report: &mut Report, injector: &Injector, lease: &InputLease) {
        let name = "cloaked window";
        let windows = match Windows::open(&[("bring_forward check: cloaked", true)]) {
            Ok(windows) => windows,
            Err(error) => return report.fail(name, &error),
        };
        let window = windows.handles[0];
        let cloak = windows::core::BOOL::from(true);
        // SAFETY: cloaks this process's own window; `cloak` is a live BOOL of the size given.
        let cloaked = unsafe {
            DwmSetWindowAttribute(
                hwnd(window),
                DWMWA_CLOAK,
                (&raw const cloak).cast(),
                size_of::<windows::core::BOOL>() as u32,
            )
        };
        if let Err(error) = cloaked {
            return report.skip(name, &format!("the window could not be cloaked: {error}"));
        }
        let answer = injector.bring_forward(id(window), lease, TURN);
        report.check(
            name,
            answer == Ok(Activation::Refused) && !foreground_is(window),
            &format!("{answer:?}"),
        );
    }

    /// A window whose thread has just stopped taking messages (too recently for
    /// `IsHungAppWindow`) is refused quickly, and the injection thread is not held up.
    fn not_responding(report: &mut Report, injector: &Injector, lease: &InputLease) {
        let name = "window not responding";
        let windows = match Windows::open(&[("bring_forward check: not responding", true)]) {
            Ok(windows) => windows,
            Err(error) => return report.fail(name, &error),
        };
        let window = windows.handles[0];
        // SAFETY: posts a message of this example's own to this process's own window.
        if let Err(error) = unsafe { PostMessageW(Some(hwnd(window)), BUSY, WPARAM(0), LPARAM(0)) }
        {
            return report.fail(name, &format!("post: {error}"));
        }
        // Let the window's thread take the message and start its wait.
        sleep(Duration::from_millis(200));
        let started = Instant::now();
        let answer = injector.bring_forward(id(window), lease, TURN);
        let took = started.elapsed();
        report.check(
            name,
            answer == Ok(Activation::Refused) && took < Duration::from_secs(1),
            &format!("{answer:?} in {} ms", took.as_millis()),
        );
        // The window's thread answers again once its wait is over; `windows` ends it.
    }

    // The second process: one window that takes the foreground when asked.

    /// Takes the foreground for `window`: asks Windows directly, and if that is refused, with an
    /// injector of this process. True when the window is in the foreground afterwards.
    fn take_front(window: isize, injector: &Injector, lease: &InputLease) -> bool {
        if !desktop::activate(id(window)) {
            let _ = injector.bring_forward(id(window), lease, TURN);
        }
        settles(|| foreground_is(window))
    }

    /// `--front`: opens its window, takes the foreground, and answers each `front` line on
    /// standard input by taking it again; ends when standard input closes.
    pub fn front() -> i32 {
        let windows = match Windows::open(&[("bring_forward check: the other process", true)]) {
            Ok(windows) => windows,
            Err(error) => {
                println!("error {error}");
                return 1;
            }
        };
        let window = windows.handles[0];
        let Ok(injector) = Injector::new(|_| {}) else {
            println!("error no injector");
            return 1;
        };
        let Some(lease) = injector.lease() else {
            println!("error no lease");
            return 1;
        };
        println!("front {}", take_front(window, &injector, &lease));
        for line in std::io::stdin().lock().lines() {
            match line.as_deref() {
                Ok("front") => println!("front {}", take_front(window, &injector, &lease)),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        injector.revoke_and_wait(Duration::from_secs(3));
        drop(windows);
        0
    }

    struct Other {
        child: Child,
        input: Option<ChildStdin>,
        answers: Receiver<String>,
    }

    impl Other {
        fn start() -> Result<Self, String> {
            let exe = std::env::current_exe().map_err(|e| format!("own path: {e}"))?;
            let mut child = Command::new(exe)
                .arg("--front")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .map_err(|e| format!("start: {e}"))?;
            let input = child.stdin.take();
            let output = child.stdout.take().ok_or("no output")?;
            let (send, answers) = mpsc::channel();
            std::thread::spawn(move || {
                for line in BufReader::new(output).lines().map_while(Result::ok) {
                    if send.send(line).is_err() {
                        break;
                    }
                }
            });
            Ok(Self {
                child,
                input,
                answers,
            })
        }

        /// Its next answer: whether its window is in the foreground.
        fn answer(&self) -> Result<bool, String> {
            match self.answers.recv_timeout(Duration::from_secs(15)) {
                Ok(line) if line == "front true" => Ok(true),
                Ok(line) if line == "front false" => Ok(false),
                Ok(line) => Err(format!("the other process said {line:?}")),
                Err(_) => Err("the other process did not answer".to_owned()),
            }
        }

        /// Has its window take the foreground again.
        fn take_front(&mut self) -> Result<bool, String> {
            let input = self.input.as_mut().ok_or("no input")?;
            writeln!(input, "front")
                .and_then(|()| input.flush())
                .map_err(|e| format!("asking the other process: {e}"))?;
            self.answer()
        }
    }

    impl Drop for Other {
        fn drop(&mut self) {
            // Closing its input ends it; it is killed if it does not end by itself.
            drop(self.input.take());
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(5) {
                if let Ok(Some(_)) = self.child.try_wait() {
                    return;
                }
                sleep(Duration::from_millis(50));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    // The report.

    struct Report {
        out: Option<File>,
        passed: u32,
        failed: u32,
    }

    impl Report {
        fn line(&mut self, line: &str) {
            println!("{line}");
            if let Some(out) = &mut self.out {
                // The console line above is the fallback when the file cannot be written.
                let _ = writeln!(out, "{line}").and_then(|()| out.flush());
            }
        }

        fn pass(&mut self, name: &str, detail: &str) {
            self.passed += 1;
            if detail.is_empty() {
                self.line(&format!("PASS {name}"));
            } else {
                self.line(&format!("PASS {name}: {detail}"));
            }
        }

        fn fail(&mut self, name: &str, detail: &str) {
            self.failed += 1;
            self.line(&format!("FAIL {name}: {detail}"));
        }

        fn skip(&mut self, name: &str, reason: &str) {
            self.line(&format!("SKIP {name}: {reason}"));
        }

        fn check(&mut self, name: &str, passed: bool, detail: &str) {
            if passed {
                self.pass(name, detail);
            } else {
                self.fail(name, detail);
            }
        }
    }

    pub fn run() -> i32 {
        let out = std::env::args()
            .skip_while(|arg| arg != "--out")
            .nth(1)
            .and_then(|path| File::create(path).ok());
        let mut report = Report {
            out,
            passed: 0,
            failed: 0,
        };
        checks(&mut report);
        report.line(&format!(
            "BRING_FORWARD {} passed, {} failed",
            report.passed, report.failed
        ));
        i32::from(report.failed > 0)
    }

    fn checks(report: &mut Report) {
        report.line(&format!("INFO windows {}", desktop::os_version()));
        let session = desktop::session_state();
        if session != SessionState::Ready {
            report.skip(
                "all",
                &format!(
                    "the desktop cannot take input ({session:?}); run in the interactive session"
                ),
            );
            return;
        }
        let windows = match Windows::open(&[
            ("bring_forward check: the target", true),
            ("bring_forward check: hidden", false),
            ("bring_forward check: closed", true),
        ]) {
            Ok(windows) => windows,
            Err(error) => return report.fail("windows", &error),
        };
        let [target, hidden, closed] = [windows.handles[0], windows.handles[1], windows.handles[2]];
        let injector = match Injector::new(|_| {}) {
            Ok(injector) => injector,
            Err(error) => return report.fail("injector", &error.to_string()),
        };
        let Some(lease) = injector.lease() else {
            return report.fail("lease", "the lease is taken");
        };

        // A closed window is gone.
        // SAFETY: asks this process's own window to close; its thread destroys it.
        let _ = unsafe { PostMessageW(Some(hwnd(closed)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        if settles(|| !is_window(closed)) {
            let answer = injector.bring_forward(id(closed), &lease, TURN);
            report.check(
                "closed window",
                answer == Ok(Activation::Gone),
                &format!("{answer:?}"),
            );
        } else {
            report.fail("closed window", "the window did not close");
        }

        // A hidden window is refused, and stays hidden.
        let answer = injector.bring_forward(id(hidden), &lease, TURN);
        report.check(
            "hidden window",
            answer == Ok(Activation::Refused) && !foreground_is(hidden),
            &format!("{answer:?}"),
        );

        cloaked(report, &injector, &lease);
        not_responding(report, &injector, &lease);

        // From behind another process's window.
        let mut other = match Other::start() {
            Ok(other) => other,
            Err(error) => return report.fail("other process", &error),
        };
        match other.answer() {
            Ok(true) => {
                let alone = desktop::activate(id(target));
                report.line(&format!(
                    "INFO desktop::activate alone, from the background: {alone}"
                ));
                if alone {
                    // The lock did not apply that time; put the other window back in front.
                    let _ = other.take_front();
                }
                behind(report, &injector, &lease, &mut other, target);
                minimized(report, &injector, &lease, &mut other, target);
            }
            Ok(false) => {
                for name in ["from behind another process", "from minimized"] {
                    report.skip(name, "the other process could not take the foreground");
                }
            }
            Err(error) => report.fail("other process", &error),
        }
        drop(other);

        // Nothing is left held.
        // SAFETY: reads the asynchronous state of one key; no other effect.
        let alt_down = unsafe { GetAsyncKeyState(VK_MENU) } as u16 & 0x8000 != 0;
        report.check(
            "alt released",
            !alt_down,
            if alt_down { "Alt is down" } else { "" },
        );

        // A stale lease brings nothing forward.
        lease.revoke();
        let answer = injector.bring_forward(id(target), &lease, TURN);
        report.check(
            "stale lease",
            answer == Err(InjectError::StaleLease),
            &format!("{answer:?}"),
        );
        injector.revoke_and_wait(Duration::from_secs(3));
        drop(windows);
    }

    fn behind(
        report: &mut Report,
        injector: &Injector,
        lease: &InputLease,
        other: &mut Other,
        target: isize,
    ) {
        let name = "from behind another process";
        if foreground_is(target) {
            return report.skip(name, "the target was in the foreground already");
        }
        let answer = injector.bring_forward(id(target), lease, TURN);
        let arrived = settles(|| foreground_is(target));
        report.check(
            name,
            answer == Ok(Activation::Activated { restored: false }) && arrived,
            &format!("{answer:?}, in the foreground: {arrived}"),
        );
        let _ = other.take_front();
    }

    fn minimized(
        report: &mut Report,
        injector: &Injector,
        lease: &InputLease,
        other: &mut Other,
        target: isize,
    ) {
        let name = "from minimized";
        // SAFETY: minimizes this process's own window; its thread takes the messages.
        let _ = unsafe { ShowWindow(hwnd(target), SW_MINIMIZE) };
        if !settles(|| is_minimized(target)) {
            return report.fail(name, "the target did not minimize");
        }
        match other.take_front() {
            Ok(true) => {}
            Ok(false) => return report.skip(name, "the other process lost the foreground"),
            Err(error) => return report.fail(name, &error),
        }
        let answer = injector.bring_forward(id(target), lease, TURN);
        let arrived = settles(|| foreground_is(target) && !is_minimized(target));
        report.check(
            name,
            answer == Ok(Activation::Activated { restored: true }) && arrived,
            &format!("{answer:?}, restored and in the foreground: {arrived}"),
        );
    }
}
