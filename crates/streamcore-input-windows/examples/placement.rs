//! A check of window placement (`desktop::window_layout`, `restore_window`, `set_window_rect`
//! and `WindowLayout::fit_to_aspect`) on a real Windows PC, run in the interactive session:
//!
//! ```text
//! cargo run -p streamcore-input-windows --example placement
//! cargo run -p streamcore-input-windows --example placement -- --hung --out placement.txt
//! cargo run -p streamcore-input-windows --example placement -- --elevated
//! cargo run -p streamcore-input-windows --example placement -- --serve-window "<title>" --seconds 120
//! cargo run -p streamcore-input-windows --example placement -- --elevated-target "<title>" --out elevated.txt
//! cargo run -p streamcore-input-windows --example placement -- --serve-legacy "<title>" --seconds 300 --switch-after 60
//! ```
//!
//! `--serve-legacy <title> [--seconds N] [--switch-after S]` opens an imitation legacy app and
//! keeps it responsive for N seconds (300 by default), for checking a host against it: a
//! taskbar window titled `<title>` with no area, owning a form ("<title> form 1") that shows the
//! app. Minimized from its taskbar button, it hides the form as such an app does. With
//! `--switch-after S`, after S seconds it shows a second, larger form ("<title> form 2") and
//! closes the first, as an app that changes forms. It prints each window's id.
//!
//! It starts a second copy of itself, which opens test windows of its own: a resizable window,
//! shown maximized, and a fixed-size one (no sizing border). Then it restores, minimizes,
//! maximizes, moves and fits those windows from this process, as a host would another app's,
//! and checks what each call answered and where the windows ended up. It also opens a window of
//! its own and checks that the calls leave it alone. No other app's window is touched.
//!
//! `--hung` adds two windows (one maximized) whose thread stops taking messages, and checks, once
//! Windows reports them hung (about five seconds), that `restore_window` refuses at once and
//! `set_window_rect` posts its request without waiting.
//! `--elevated` starts the second copy elevated instead (Windows asks for consent) and checks
//! that every call refuses its windows; run it from a console that is not elevated.
//!
//! Without anyone to answer a consent prompt (a computer reached over SSH), the same check runs
//! in two parts started some other way, in the same interactive session: `--serve-window
//! <title> [--seconds N]` only opens a resizable window titled `<title>` and keeps it responsive
//! for N seconds (120 by default); start it elevated (for example from a scheduled task that runs
//! with the highest privileges). `--elevated-target <title>` then, from a process that is not
//! elevated (it fails at once if it is), finds that window (waiting up to 20 seconds) and checks
//! that `window_layout` reports it as `higher_integrity` and that `restore_window` and
//! `set_window_rect` refuse it at once. It prints which step of reading the window's
//! integrity Windows refused (`window_integrity`): an elevated window is expected to refuse its
//! token, not the opening of its process. Its last line is `ELEVATED n passed, m failed`.
//!
//! The run also checks `running_apps` with windows of its own: an entry with no area that owns
//! a shown window (as some legacy apps' taskbar windows do) is listed with that window as its
//! content, also while it is minimized with that window hidden, and `resolve_content` finds it
//! again once restored, the window it last activated and not a larger form it never showed; a
//! minimized entry's content is the window it last activated also when a hidden form the entry
//! owns owns that window; one with no area that shows nothing is not listed, with
//! `WS_EX_APPWINDOW` or without; one whose main window asks for a taskbar button of its own is
//! listed once, as that main window, and is the `listed_entry` of a dialog that window owns; an
//! unowned tool window is not listed and has no `listed_entry`; and a floating window with a
//! button of its own is never an entry's content. And it opens a DPI-unaware, a system-aware
//! and a per-monitor-aware window in the second copy and fits each. At 100 % scaling no window is stretched, so all three are placed
//! in physical pixels; only a scaled monitor exercises the conversion `set_window_rect` does
//! for the first two. A refused placement prints its reason (`try_set_window_rect`).
//!
//! Every check prints `PASS name`, `FAIL name: detail` or `SKIP name: reason` (an `INFO` line is
//! not a check); the last line is `PLACEMENT n passed, m failed`, and the exit code is 0 only when
//! nothing failed. `--out <path>` writes the same lines to a file. The second copy closes when
//! the run ends (an elevated one after 60 seconds on its own).

// The test windows are plain Win32, which is `unsafe` in windows-rs. The crate denies unsafe
// outside `src/win/sys`; this example allows it for itself.
#![allow(unsafe_code)]

#[cfg(not(windows))]
fn main() {
    println!("placement: this example moves real windows and needs Windows; nothing was run");
}

#[cfg(windows)]
fn main() {
    std::process::exit(placement::run());
}

#[cfg(windows)]
mod placement {
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::fs::File;
    use std::io::Write;
    use std::process::{Child, Command};
    use std::sync::mpsc;
    use std::thread::{self, sleep};
    use std::time::{Duration, Instant};

    use streamcore_input_windows::TargetRect;
    use streamcore_input_windows::desktop::{
        self, RESTORE_WAIT, WindowId, WindowLayout, restore_window, try_set_window_rect,
        window_layout,
    };
    use streamcore_input_windows::desktop::{DpiAwareness, IntegrityRead};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        DPI_AWARENESS_CONTEXT_SYSTEM_AWARE, DPI_AWARENESS_CONTEXT_UNAWARE,
        SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW,
        GetLastActivePopup, IsHungAppWindow, MSG, PM_REMOVE, PeekMessageW, RegisterClassW,
        SHOW_WINDOW_CMD, SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOWMAXIMIZED,
        SW_SHOWNOACTIVATE, SW_SHOWNORMAL, ShowWindow, ShowWindowAsync, TranslateMessage,
        WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
        WS_MINIMIZEBOX, WS_OVERLAPPED, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU,
    };
    use windows::core::{HSTRING, PCWSTR, w};

    const CLASS: PCWSTR = w!("StreamCorePlacementTest");

    struct Out {
        /// The word the summary line starts with.
        label: &'static str,
        file: RefCell<Option<File>>,
        passed: Cell<u32>,
        failed: Cell<u32>,
    }

    impl Out {
        fn line(&self, text: &str) {
            println!("{text}");
            if let Some(file) = &mut *self.file.borrow_mut() {
                let _ = writeln!(file, "{text}");
            }
        }

        fn info(&self, text: &str) {
            self.line(&format!("INFO {text}"));
        }

        fn check(&self, name: &str, result: Result<(), String>) {
            match result {
                Ok(()) => {
                    self.passed.set(self.passed.get() + 1);
                    self.line(&format!("PASS {name}"));
                }
                Err(detail) => {
                    self.failed.set(self.failed.get() + 1);
                    self.line(&format!("FAIL {name}: {detail}"));
                }
            }
        }

        /// Prints the summary line and gives the exit code.
        fn finish(&self) -> i32 {
            let (passed, failed) = (self.passed.get(), self.failed.get());
            self.line(&format!("{} {passed} passed, {failed} failed", self.label));
            i32::from(failed > 0)
        }
    }

    fn ensure(ok: bool, detail: impl FnOnce() -> String) -> Result<(), String> {
        if ok { Ok(()) } else { Err(detail()) }
    }

    /// `set_window_rect`, with the reason when it is refused.
    fn place(window: WindowId, rect: TargetRect) -> Result<(), String> {
        try_set_window_rect(window, rect).map_err(|why| {
            let layout = window_layout(window);
            format!("set_window_rect({rect:?}) refused: {why:?}; layout {layout:?}")
        })
    }

    /// `set_window_rect` expected to refuse; the reason it did, or an error when it did not.
    fn refused(window: WindowId, rect: TargetRect) -> Result<String, String> {
        match try_set_window_rect(window, rect) {
            Ok(()) => Err(format!("set_window_rect({rect:?}) acted")),
            Err(why) => Ok(format!("{why:?}")),
        }
    }

    // The test windows.

    extern "system" fn window_proc(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: the arguments are passed on exactly as the system delivered them.
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }

    fn register_class() {
        // SAFETY: a null name asks for the module of this process; the handle needs no release.
        let module = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        // SAFETY: `class` is fully initialized, and the strings it points to are static. A
        // second registration fails harmlessly.
        unsafe { RegisterClassW(&class) };
    }

    /// Creates a window on the calling thread and shows it as `show` says.
    fn open_window(title: &str, style: WINDOW_STYLE, show: SHOW_WINDOW_CMD) -> Option<HWND> {
        open_window_ex(title, Default::default(), style, show, None, (640, 420))
    }

    /// Creates a window on the calling thread, owned by `owner` when given, of `size`, and shows
    /// it as `show` says.
    fn open_window_ex(
        title: &str,
        ex_style: WINDOW_EX_STYLE,
        style: WINDOW_STYLE,
        show: SHOW_WINDOW_CMD,
        owner: Option<HWND>,
        (width, height): (i32, i32),
    ) -> Option<HWND> {
        // SAFETY: a null name asks for the module of this process; the handle needs no release.
        let module = unsafe { GetModuleHandleW(None) }.ok()?;
        let title = HSTRING::from(title);
        // SAFETY: the class is registered by `register_class`; `title` outlives the call; `owner`
        // is a live window of this thread when given.
        let window = unsafe {
            CreateWindowExW(
                ex_style,
                CLASS,
                &title,
                style,
                200,
                150,
                width,
                height,
                owner,
                None,
                Some(module.into()),
                None,
            )
        }
        .ok()?;
        // SAFETY: `window` is this thread's live window.
        let _ = unsafe { ShowWindow(window, show) };
        Some(window)
    }

    /// Takes and dispatches this thread's messages for `time`.
    fn pump_for(time: Duration) {
        let until = Instant::now() + time;
        let mut message = MSG::default();
        while Instant::now() < until {
            // SAFETY: `message` is a live MSG the calls fill and read, on this thread.
            unsafe {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            sleep(Duration::from_millis(5));
        }
    }

    fn hwnd(window: WindowId) -> HWND {
        HWND(window.native_id() as i64 as isize as *mut c_void)
    }

    fn window_id(window: HWND) -> Option<WindowId> {
        WindowId::from_native_id(window.0 as isize as i64 as u64)
    }

    /// Opens a resizable window created under the thread DPI context `context`, so it has that
    /// awareness whatever the process's own, and puts the thread's context back.
    fn open_aware_window(title: &str, context: DPI_AWARENESS_CONTEXT) {
        // SAFETY: changes only this thread's context; the one it had is restored below.
        let before = unsafe { SetThreadDpiAwarenessContext(context) };
        let _ = open_window(title, WS_OVERLAPPEDWINDOW, SW_SHOWNORMAL);
        if !before.is_invalid() {
            // SAFETY: restores the context this thread had.
            unsafe { SetThreadDpiAwarenessContext(before) };
        }
    }

    /// The second copy: opens the test windows and keeps them responsive for `seconds`.
    fn child(tag: &str, seconds: u64, hung: bool) {
        register_class();
        if hung {
            let tag = tag.to_owned();
            thread::spawn(move || {
                register_class();
                let _ = open_window(
                    &format!("placement {tag} hung"),
                    WS_OVERLAPPEDWINDOW,
                    SW_SHOWMAXIMIZED,
                );
                let _ = open_window(
                    &format!("placement {tag} hung normal"),
                    WS_OVERLAPPEDWINDOW,
                    SW_SHOWNORMAL,
                );
                pump_for(Duration::from_millis(500));
                // From here the window's thread takes no messages.
                sleep(Duration::from_secs(seconds));
            });
        }
        let _ = open_window(
            &format!("placement {tag} resizable"),
            WS_OVERLAPPEDWINDOW,
            SW_SHOWMAXIMIZED,
        );
        let _ = open_window(
            &format!("placement {tag} fixed"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            SW_SHOWNORMAL,
        );
        for (name, context) in AWARE_WINDOWS {
            open_aware_window(&format!("placement {tag} {name}"), context);
        }
        pump_for(Duration::from_secs(seconds));
    }

    /// The windows `child` opens with an awareness of their own, and that awareness.
    const AWARE_WINDOWS: [(&str, DPI_AWARENESS_CONTEXT); 3] = [
        ("unaware", DPI_AWARENESS_CONTEXT_UNAWARE),
        ("system aware", DPI_AWARENESS_CONTEXT_SYSTEM_AWARE),
        ("per monitor", DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2),
    ];
    const AWARENESS: [DpiAwareness; 3] = [
        DpiAwareness::Unaware,
        DpiAwareness::SystemAware,
        DpiAwareness::PerMonitorAware,
    ];

    /// The windows of the checks on entries with no area that [`open_empty_entries`] opens on
    /// the calling thread: the imitation legacy app's empty taskbar window and the two windows
    /// that window owns; a second one's, whose last active window is owned by a hidden form it
    /// owns; the main window and dialog of an entry whose main window has a button of its own;
    /// and an unowned tool window.
    #[derive(Clone, Copy)]
    struct LegacyApp {
        entry: WindowId,
        main: WindowId,
        dialog: WindowId,
        deep_entry: WindowId,
        deep_form: WindowId,
        deep_content: WindowId,
        shadow_main: WindowId,
        shadow_dialog: WindowId,
        tool: WindowId,
    }

    fn open_empty_entries(tag: &str) -> Option<LegacyApp> {
        let entry = open_window_ex(
            &format!("placement {tag} entry"),
            Default::default(),
            WS_POPUP,
            SW_SHOWNORMAL,
            None,
            (0, 0),
        )?;
        let main = open_window_ex(
            &format!("placement {tag} entry main"),
            Default::default(),
            WS_OVERLAPPEDWINDOW,
            SW_SHOWNORMAL,
            Some(entry),
            (640, 420),
        )?;
        // Shown without activation, so the main window stays the one it last activated.
        let dialog = open_window_ex(
            &format!("placement {tag} entry dialog"),
            Default::default(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            SW_SHOWNOACTIVATE,
            Some(entry),
            (300, 200),
        )?;
        // A form created and never shown, larger than the main window (an options dialog).
        let _ = open_window_ex(
            &format!("placement {tag} entry options"),
            Default::default(),
            WS_OVERLAPPEDWINDOW,
            SW_HIDE,
            Some(entry),
            (1000, 700),
        )?;
        // A second legacy app whose last active window is owned by a hidden form of its own
        // rather than by its taskbar window. The form is larger, and is what the entry owns
        // itself; the content, shown and activated here, becomes the window Windows reports
        // the entry last activated. The windows opened after it take the activation from it,
        // so nothing in this app is active when it is minimized below. (Not minimized, the
        // entry is not listed: it is weighed by the windows it owns itself, and its one form is
        // hidden.)
        let deep_entry = open_window_ex(
            &format!("placement {tag} deep entry"),
            Default::default(),
            WS_POPUP,
            SW_SHOWNORMAL,
            None,
            (0, 0),
        )?;
        let deep_form = open_window_ex(
            &format!("placement {tag} deep form"),
            Default::default(),
            WS_OVERLAPPEDWINDOW,
            SW_HIDE,
            Some(deep_entry),
            (900, 600),
        )?;
        let deep_content = open_window_ex(
            &format!("placement {tag} deep content"),
            Default::default(),
            WS_OVERLAPPEDWINDOW,
            SW_SHOWNORMAL,
            Some(deep_form),
            (560, 380),
        )?;
        // An empty taskbar window whose main window asks for a button of its own: the main
        // window is listed, and the empty one not a second time.
        let shadow = open_window_ex(
            &format!("placement {tag} shadow entry"),
            Default::default(),
            WS_POPUP,
            SW_SHOWNORMAL,
            None,
            (0, 0),
        )?;
        let shadow_main = open_window_ex(
            &format!("placement {tag} shadow main"),
            WS_EX_APPWINDOW,
            WS_OVERLAPPEDWINDOW,
            SW_SHOWNORMAL,
            Some(shadow),
            (500, 360),
        )?;
        let shadow_dialog = open_window_ex(
            &format!("placement {tag} shadow dialog"),
            Default::default(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            SW_SHOWNOACTIVATE,
            Some(shadow_main),
            (300, 200),
        )?;
        // An empty taskbar window owning a large floating window with a button of its own and
        // a main window without one: the floating window is listed itself, and the entry is
        // listed with the main window as its content.
        let floating = open_window_ex(
            &format!("placement {tag} float entry"),
            Default::default(),
            WS_POPUP,
            SW_SHOWNORMAL,
            None,
            (0, 0),
        )?;
        let _ = open_window_ex(
            &format!("placement {tag} float palette"),
            WS_EX_APPWINDOW,
            WS_OVERLAPPEDWINDOW,
            SW_SHOWNOACTIVATE,
            Some(floating),
            (900, 700),
        )?;
        let _ = open_window_ex(
            &format!("placement {tag} float main"),
            Default::default(),
            WS_OVERLAPPEDWINDOW,
            SW_SHOWNOACTIVATE,
            Some(floating),
            (600, 400),
        )?;
        // An unowned tool window: not listed, and no entry of the list is its own.
        let tool = open_window_ex(
            &format!("placement {tag} tool"),
            WS_EX_TOOLWINDOW,
            WS_OVERLAPPEDWINDOW,
            SW_SHOWNOACTIVATE,
            None,
            (300, 200),
        )?;
        let _ = open_window_ex(
            &format!("placement {tag} empty app"),
            WS_EX_APPWINDOW,
            WS_POPUP,
            SW_SHOWNORMAL,
            None,
            (0, 0),
        )?;
        let _ = open_window_ex(
            &format!("placement {tag} empty"),
            Default::default(),
            WS_POPUP,
            SW_SHOWNORMAL,
            None,
            (0, 0),
        )?;
        Some(LegacyApp {
            entry: window_id(entry)?,
            main: window_id(main)?,
            dialog: window_id(dialog)?,
            deep_entry: window_id(deep_entry)?,
            deep_form: window_id(deep_form)?,
            deep_content: window_id(deep_content)?,
            shadow_main: window_id(shadow_main)?,
            shadow_dialog: window_id(shadow_dialog)?,
            tool: window_id(tool)?,
        })
    }

    /// The window of this example's class with this exact title, listed or not.
    fn top_level(title: &str) -> Option<WindowId> {
        let wide = HSTRING::from(title);
        // SAFETY: the class and title are NUL-terminated strings that outlive the call.
        let found = unsafe { FindWindowW(CLASS, &wide) }.ok()?;
        window_id(found)
    }

    /// Posts a show command to a window of another thread.
    fn show_async(window: WindowId, command: SHOW_WINDOW_CMD) {
        // SAFETY: posts a show command to a window handle; nothing happens for one that is gone.
        let _ = unsafe { ShowWindowAsync(hwnd(window), command) };
    }

    /// Waits up to 2 seconds for `done`.
    fn wait_until(done: impl Fn() -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(2);
        while !done() {
            if Instant::now() > until {
                return false;
            }
            sleep(Duration::from_millis(20));
        }
        true
    }

    fn check_empty_entries(out: &Out, tag: &str, legacy: LegacyApp) {
        let LegacyApp {
            entry,
            main,
            dialog,
            deep_entry,
            deep_form,
            deep_content,
            shadow_main,
            shadow_dialog,
            tool,
        } = legacy;
        let title = |name: &str| format!("placement {tag} {name}");
        // Waits for the listed ones; the others are then checked against the same list.
        let _ = find(&title("entry"));
        let _ = find(&title("shadow main"));
        let _ = find(&title("float entry"));

        let apps = desktop::running_apps();
        let listed = |name: &str| apps.iter().find(|app| app.title == title(name));
        out.check(
            "an entry with no area is listed with the window it shows",
            match listed("entry") {
                Some(app) => ensure(app.window == entry && app.content == main, || {
                    format!("{app:?}, expected content {main:?}")
                }),
                None => Err("not listed".into()),
            },
        );
        out.check(
            "the windows such an entry owns are not listed",
            ensure(
                listed("entry main").is_none() && listed("entry dialog").is_none(),
                || "an owned window is listed".into(),
            ),
        );
        out.check(
            "a window with no area that shows nothing is not listed, WS_EX_APPWINDOW or not",
            ensure(
                listed("empty").is_none() && listed("empty app").is_none(),
                || "listed".into(),
            ),
        );
        out.check(
            "an empty entry whose content is listed itself is not listed again",
            match listed("shadow main") {
                Some(app) => ensure(
                    app.content == app.window && listed("shadow entry").is_none(),
                    || format!("{app:?}; shadow entry {:?}", listed("shadow entry")),
                ),
                None => Err("the main window is not listed".into()),
            },
        );
        out.check(
            "a window an empty entry owns and that is listed itself is not its content",
            match (listed("float entry"), listed("float palette")) {
                (Some(app), Some(palette)) => {
                    let main = top_level(&title("float main"));
                    ensure(
                        palette.content == palette.window
                            && Some(app.content) == main
                            && app.content != palette.window,
                        || format!("{app:?}; palette {palette:?}; float main {main:?}"),
                    )
                }
                (app, palette) => Err(format!("entry {app:?}, palette {palette:?}")),
            },
        );
        out.check("a dialog's listed entry is the first owner that is listed", {
            let of_dialog = desktop::listed_entry(shadow_dialog);
            let of_legacy = desktop::listed_entry(dialog);
            ensure(
                of_dialog == Some(shadow_main) && of_legacy == Some(entry),
                || {
                    format!(
                        "shadow dialog -> {of_dialog:?} (expected {shadow_main:?}), entry dialog \
                         -> {of_legacy:?} (expected {entry:?})"
                    )
                },
            )
        });
        out.check(
            "an unowned tool window is not listed and has no listed entry",
            {
                let of_tool = desktop::listed_entry(tool);
                ensure(listed("tool").is_none() && of_tool.is_none(), || {
                    format!("listed {:?}, listed_entry {of_tool:?}", listed("tool"))
                })
            },
        );
        // Minimized as a legacy app minimizes: its taskbar window iconic, its forms hidden
        // (Windows hides the windows a minimized window owns; they are hidden here too). The
        // larger options form was never shown: the window last active is the content.
        out.check(
            "a minimized entry with no area resolves to the window it last activated",
            {
                show_async(entry, SW_MINIMIZE);
                show_async(main, SW_HIDE);
                show_async(dialog, SW_HIDE);
                ensure(
                    wait_until(|| {
                        desktop::running_apps()
                            .iter()
                            .any(|app| app.window == entry && app.minimized)
                    }),
                    || "not listed as minimized".into(),
                )
                .and_then(|()| {
                    let apps = desktop::running_apps();
                    let app = apps.iter().find(|app| app.window == entry);
                    // SAFETY: a query on a window handle.
                    let last = window_id(unsafe { GetLastActivePopup(hwnd(entry)) });
                    out.info(&format!("minimized: {app:?}, last active popup {last:?}"));
                    ensure(app.is_some_and(|app| app.content == main), || {
                        format!("{app:?}, expected content {main:?}")
                    })?;
                    let resolved = desktop::resolve_content(entry);
                    ensure(resolved == Some(main), || {
                        format!("resolve_content {resolved:?}")
                    })
                })
            },
        );
        out.check("a restored entry resolves to the window it shows again", {
            show_async(entry, SW_RESTORE);
            show_async(main, SW_SHOWNORMAL);
            show_async(dialog, SW_SHOWNOACTIVATE);
            ensure(
                wait_until(|| {
                    window_layout(main).is_some_and(|l| !l.minimized)
                        && desktop::running_apps()
                            .iter()
                            .any(|app| app.window == entry && !app.minimized)
                }),
                || "not restored".into(),
            )
            .and_then(|()| {
                let resolved = desktop::resolve_content(entry);
                ensure(resolved == Some(main), || {
                    format!("resolve_content {resolved:?}")
                })
            })
        });
        check_deep_entry(out, deep_entry, deep_form, deep_content);
    }

    /// The second legacy app: minimized, its content is the window it last activated, which a
    /// hidden form it owns owns, and not that larger form.
    fn check_deep_entry(out: &Out, entry: WindowId, form: WindowId, content: WindowId) {
        let name = "a minimized entry with no area resolves to the window it last activated \
                    through a hidden form";
        // SAFETY: a query on a window handle.
        let last = window_id(unsafe { GetLastActivePopup(hwnd(entry)) });
        if last != Some(content) {
            out.line(&format!(
                "SKIP {name}: Windows reports {last:?} as last active, not {content:?}"
            ));
            return;
        }
        // Hidden first, so that minimizing the entry moves no activation in its windows.
        show_async(content, SW_HIDE);
        show_async(entry, SW_MINIMIZE);
        out.check(
            name,
            ensure(
                wait_until(|| {
                    desktop::running_apps()
                        .iter()
                        .any(|app| app.window == entry && app.minimized)
                }),
                || "not listed as minimized".into(),
            )
            .and_then(|()| {
                let apps = desktop::running_apps();
                let app = apps.iter().find(|app| app.window == entry);
                // SAFETY: a query on a window handle.
                let last = window_id(unsafe { GetLastActivePopup(hwnd(entry)) });
                out.info(&format!(
                    "deep minimized: {app:?}, last active popup {last:?}, form {form:?}"
                ));
                ensure(app.is_some_and(|app| app.content == content), || {
                    format!("{app:?}, expected content {content:?}")
                })?;
                let resolved = desktop::resolve_content(entry);
                ensure(resolved == Some(content), || {
                    format!("resolve_content {resolved:?}")
                })
            }),
        );
    }

    fn check_aware(out: &Out, tag: &str) {
        for ((name, _), expected) in AWARE_WINDOWS.into_iter().zip(AWARENESS) {
            out.check(&format!("fit a {name} window"), {
                find(&format!("placement {tag} {name}"))
                    .ok_or_else(|| "not listed".to_owned())
                    .and_then(|window| {
                        let layout = window_layout(window).ok_or("no layout")?;
                        out.info(&format!("{name}: {layout:?}"));
                        ensure(layout.dpi_awareness == Some(expected), || {
                            format!("awareness {:?}", layout.dpi_awareness)
                        })?;
                        fit(window, 4, 3)?;
                        let moved = TargetRect::new(
                            layout.work_area.x + 50,
                            layout.work_area.y + 40,
                            700,
                            500,
                        );
                        place(window, moved)?;
                        layout_when(window, |l| l.outer_is_near(&moved, 2)).map(|_| ())
                    })
            });
        }
    }

    // The checks.

    /// The listed window whose title is `title`, waiting up to 30 seconds for it to appear (an
    /// elevated second copy waits for the user's consent).
    fn find(title: &str) -> Option<WindowId> {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(app) = desktop::running_apps()
                .into_iter()
                .find(|app| app.title == title)
            {
                return Some(app.window);
            }
            if Instant::now() > until {
                return None;
            }
            sleep(Duration::from_millis(100));
        }
    }

    /// The window's layout once `done` holds, waiting up to 2 seconds.
    fn layout_when(
        window: WindowId,
        done: impl Fn(&WindowLayout) -> bool,
    ) -> Result<WindowLayout, String> {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let layout = window_layout(window).ok_or("no layout")?;
            if done(&layout) {
                return Ok(layout);
            }
            if Instant::now() > until {
                return Err(format!("not there after 2 s: {layout:?}"));
            }
            sleep(Duration::from_millis(20));
        }
    }

    /// Fits the window to `aspect_w`:`aspect_h` and checks where its visible frame ended up.
    fn fit(window: WindowId, aspect_w: u32, aspect_h: u32) -> Result<(), String> {
        let layout = window_layout(window).ok_or("no layout")?;
        let target = layout
            .fit_to_aspect(aspect_w, aspect_h)
            .ok_or_else(|| format!("no fit for {layout:?}"))?;
        place(window, target)?;
        let after = layout_when(window, |l| l.outer_is_near(&target, 2))?;
        let (frame, work) = (after.frame, after.work_area);
        ensure(frame.clipped_to(&work) == frame, || {
            format!("frame {frame:?} leaves the work area {work:?}")
        })?;
        let exact = f64::from(frame.width) * f64::from(aspect_h) / f64::from(aspect_w);
        ensure((f64::from(frame.height) - exact).abs() <= 2.0, || {
            format!("frame {frame:?} is not {aspect_w}:{aspect_h}")
        })?;
        ensure(
            frame.width >= work.width - 2 || frame.height >= work.height - 2,
            || format!("frame {frame:?} is not the largest in {work:?}"),
        )?;
        // A second fit finds it in place.
        let again = window_layout(window).ok_or("no layout")?;
        let second = again.fit_to_aspect(aspect_w, aspect_h).ok_or("no fit")?;
        ensure(again.outer_is_near(&second, 2), || {
            format!("refit moves it again: {:?} to {second:?}", again.outer)
        })
    }

    fn check_resizable(out: &Out, window: WindowId) {
        out.check(
            "layout of a maximized window",
            layout_when(window, |l| l.maximized).and_then(|layout| {
                out.info(&format!("{layout:?}"));
                ensure(
                    layout.resizable
                        && !layout.minimized
                        && !layout.own_process
                        && !layout.higher_integrity
                        && layout.monitor_dpi.is_some_and(|dpi| dpi >= 96)
                        && layout.frame.clipped_to(&layout.outer) == layout.frame
                        && layout.frame.clipped_to(&layout.work_area) == layout.frame,
                    || format!("{layout:?}"),
                )?;
                ensure(layout.fit_to_aspect(4, 3).is_none(), || {
                    "a maximized window has a fit".into()
                })
            }),
        );
        out.check("restore a maximized window", {
            let started = Instant::now();
            let restored = restore_window(window);
            let took = started.elapsed();
            ensure(restored, || "restore_window returned false".into()).and_then(|()| {
                let layout = window_layout(window).ok_or("no layout")?;
                ensure(!layout.maximized && !layout.minimized, || {
                    format!("{layout:?}")
                })?;
                ensure(took < RESTORE_WAIT, || format!("took {took:?}"))
            })
        });
        out.check("restoring a restored window does nothing", {
            ensure(restore_window(window), || "returned false".into())
        });
        out.check("fit 4:3", fit(window, 4, 3));
        out.check("fit 3:4", fit(window, 3, 4));
        out.check("fit 16:10", fit(window, 16, 10));
        out.check("move without resizing", {
            let layout = window_layout(window).ok_or("no layout".to_owned());
            layout.and_then(|layout| {
                let moved =
                    TargetRect::new(layout.work_area.x + 40, layout.work_area.y + 30, 640, 480);
                place(window, moved)?;
                layout_when(window, |l| l.outer_is_near(&moved, 0)).map(|_| ())
            })
        });
        out.check("restore a minimized window", {
            // SAFETY: posts a show command to another process's window.
            let _ = unsafe { ShowWindowAsync(hwnd(window), SW_MINIMIZE) };
            layout_when(window, |l| l.minimized).and_then(|layout| {
                refused(window, layout.outer)?;
                ensure(restore_window(window), || "returned false".into())?;
                let after = window_layout(window).ok_or("no layout")?;
                ensure(!after.minimized && !after.maximized, || {
                    format!("{after:?}")
                })
            })
        });
        out.check("restore a window minimized from maximized", {
            // SAFETY: posts show commands to another process's window.
            let _ = unsafe { ShowWindowAsync(hwnd(window), SW_MAXIMIZE) };
            layout_when(window, |l| l.maximized).and_then(|_| {
                // SAFETY: as above.
                let _ = unsafe { ShowWindowAsync(hwnd(window), SW_MINIMIZE) };
                layout_when(window, |l| l.minimized)?;
                ensure(restore_window(window), || "returned false".into())?;
                let after = window_layout(window).ok_or("no layout")?;
                ensure(!after.minimized && !after.maximized, || {
                    format!("{after:?}")
                })
            })
        });
    }

    fn check_fixed(out: &Out, window: WindowId) {
        out.check("a fixed-size window", {
            let layout = window_layout(window).ok_or("no layout".to_owned());
            layout.and_then(|layout| {
                out.info(&format!("{layout:?}"));
                ensure(!layout.resizable, || "reported resizable".into())?;
                ensure(layout.fit_to_aspect(4, 3).is_none(), || "has a fit".into())?;
                let bigger = TargetRect::new(
                    layout.outer.x,
                    layout.outer.y,
                    layout.outer.width + 100,
                    layout.outer.height,
                );
                refused(window, bigger)?;
                let moved = TargetRect::new(
                    layout.outer.x + 20,
                    layout.outer.y + 20,
                    layout.outer.width,
                    layout.outer.height,
                );
                place(window, moved)?;
                layout_when(window, |l| l.outer_is_near(&moved, 0)).map(|_| ())
            })
        });
    }

    fn check_hung(out: &Out, maximized: WindowId, normal: WindowId) {
        let until = Instant::now() + Duration::from_secs(10);
        // SAFETY: a query on another process's window handle.
        while !unsafe { IsHungAppWindow(hwnd(maximized)) }.as_bool() && Instant::now() < until {
            sleep(Duration::from_millis(100));
        }
        out.check("a hung window is refused at once", {
            let started = Instant::now();
            let layout = window_layout(maximized);
            let restored = restore_window(maximized);
            let took = started.elapsed();
            ensure(
                layout.is_some_and(|l| l.maximized)
                    && !restored
                    && took < Duration::from_millis(100),
                || format!("{layout:?}: restore_window {restored} after {took:?}"),
            )
        });
        out.check("a request to a hung window does not block", {
            let started = Instant::now();
            let layout = window_layout(normal);
            let posted = layout.map(|l| {
                let moved = TargetRect::new(l.outer.x + 30, l.outer.y + 30, 700, 500);
                try_set_window_rect(normal, moved)
            });
            let took = started.elapsed();
            ensure(
                posted.is_some_and(|p| p.is_ok()) && took < Duration::from_millis(100),
                || format!("{layout:?}: set_window_rect {posted:?} after {took:?}"),
            )
        });
    }

    fn check_refused(out: &Out, name: &str, window: WindowId, own: bool) {
        out.check(name, {
            let layout = window_layout(window).ok_or("no layout".to_owned());
            layout.and_then(|layout| {
                out.info(&format!("{layout:?}"));
                let flagged = if own {
                    layout.own_process
                } else {
                    layout.higher_integrity
                };
                ensure(flagged && !layout.placeable(), || format!("{layout:?}"))?;
                ensure(!restore_window(window), || "restore_window acted".into())?;
                refused(window, layout.outer).map(|_| ())
            })
        });
    }

    /// Whether this process runs elevated (`TokenElevation`); `None` when it cannot be read.
    fn is_elevated() -> Option<bool> {
        let mut token = HANDLE::default();
        // SAFETY: the current process's pseudo-handle; `token` is closed below.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
        let mut elevation = TOKEN_ELEVATION::default();
        let mut written = 0u32;
        // SAFETY: `elevation` is a live TOKEN_ELEVATION of the size given.
        let read = unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                Some((&raw mut elevation).cast()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut written,
            )
        };
        // SAFETY: `token` was opened above and is closed once.
        let _ = unsafe { CloseHandle(token) };
        read.ok().map(|()| elevation.TokenIsElevated != 0)
    }

    /// `--serve-window`: one resizable window, responsive for `seconds`.
    fn serve_window(title: &str, seconds: u64) -> i32 {
        register_class();
        match open_window(title, WS_OVERLAPPEDWINDOW, SW_SHOWNORMAL) {
            Some(_) => {
                println!(
                    "serving {title:?} for {seconds} s, elevated {:?}",
                    is_elevated()
                );
                pump_for(Duration::from_secs(seconds));
                0
            }
            None => {
                println!("could not open {title:?}");
                1
            }
        }
    }

    /// `--serve-legacy`: an imitation legacy app, responsive for `seconds`, that changes forms
    /// after `switch` seconds when given.
    fn serve_legacy(title: &str, seconds: u64, switch: Option<u64>) -> i32 {
        register_class();
        let id = |window: HWND| window.0 as usize;
        let Some(entry) = open_window_ex(
            title,
            Default::default(),
            WS_POPUP,
            SW_SHOWNORMAL,
            None,
            (0, 0),
        ) else {
            println!("could not open {title:?}");
            return 1;
        };
        let Some(first) = open_window_ex(
            &format!("{title} form 1"),
            Default::default(),
            WS_OVERLAPPEDWINDOW,
            SW_SHOWNORMAL,
            Some(entry),
            (800, 560),
        ) else {
            println!("could not open its form");
            return 1;
        };
        println!(
            "serving {title:?} for {seconds} s: taskbar window {:#x} (no area), form 1 {:#x}",
            id(entry),
            id(first)
        );
        let Some(after) = switch.filter(|after| *after < seconds) else {
            pump_for(Duration::from_secs(seconds));
            return 0;
        };
        pump_for(Duration::from_secs(after));
        let Some(second) = open_window_ex(
            &format!("{title} form 2"),
            Default::default(),
            WS_OVERLAPPEDWINDOW,
            SW_SHOWNORMAL,
            Some(entry),
            (1000, 680),
        ) else {
            println!("could not open form 2");
            return 1;
        };
        // SAFETY: `first` is a live window of this thread.
        let _ = unsafe { DestroyWindow(first) };
        println!("form 2 {:#x} shown, form 1 closed", id(second));
        pump_for(Duration::from_secs(seconds - after));
        0
    }

    /// `--elevated-target`: checks that another process's elevated window is refused.
    fn elevated_target(out: &Out, title: &str) {
        let elevated = is_elevated();
        out.check(
            "this process is not elevated",
            ensure(elevated == Some(false), || {
                format!("elevated {elevated:?}: run the check from a process that is not")
            }),
        );
        if elevated != Some(false) {
            return;
        }
        let until = Instant::now() + Duration::from_secs(20);
        let window = loop {
            if let Some(app) = desktop::running_apps()
                .into_iter()
                .find(|app| app.title == title)
            {
                break Some(app.window);
            }
            if Instant::now() > until {
                break None;
            }
            sleep(Duration::from_millis(100));
        };
        let Some(window) = window else {
            out.check(
                "the elevated window",
                Err(format!("{title:?} not found in 20 s")),
            );
            return;
        };
        let layout = window_layout(window);
        out.info(&format!("{layout:?}"));
        // Which step Windows refused: an elevated target is expected to open and then refuse
        // its token (TokenDenied), not refuse the open itself (ProcessDenied).
        let integrity = desktop::window_integrity(window);
        out.info(&format!("window_integrity {integrity:?}"));
        out.check(
            "an elevated window's token is refused, not its process",
            ensure(
                matches!(
                    integrity,
                    Some(IntegrityRead::TokenDenied | IntegrityRead::Level(_))
                ),
                || format!("{integrity:?}"),
            ),
        );
        out.check(
            "an elevated window is reported higher_integrity",
            ensure(
                layout.is_some_and(|l| l.higher_integrity && !l.placeable()),
                || format!("{layout:?}"),
            ),
        );
        out.check("restore_window refuses it at once", {
            let started = Instant::now();
            let restored = restore_window(window);
            let took = started.elapsed();
            ensure(!restored && took < Duration::from_millis(100), || {
                format!("restore_window {restored} after {took:?}")
            })
        });
        out.check("set_window_rect refuses it at once", {
            let rect = layout.map_or(TargetRect::new(100, 100, 640, 480), |l| {
                TargetRect::new(
                    l.outer.x + 30,
                    l.outer.y + 30,
                    l.outer.width,
                    l.outer.height,
                )
            });
            let started = Instant::now();
            let result = try_set_window_rect(window, rect);
            let took = started.elapsed();
            out.info(&format!("set_window_rect: {result:?} after {took:?}"));
            ensure(
                result == Err(desktop::PlacementRefusal::HigherIntegrity)
                    && took < Duration::from_millis(100),
                || format!("set_window_rect {result:?} after {took:?}"),
            )
        });
    }

    fn start_child(tag: &str, seconds: u64, hung: bool, elevated: bool) -> Option<Child> {
        let exe = std::env::current_exe().ok()?;
        let mut args = vec!["--child".to_owned(), tag.to_owned(), seconds.to_string()];
        if hung {
            args.push("--hung".to_owned());
        }
        if elevated {
            let file = HSTRING::from(exe.as_os_str());
            let params = HSTRING::from(args.join(" "));
            // SAFETY: the strings outlive the call; Windows asks the user for consent.
            unsafe { ShellExecuteW(None, w!("runas"), &file, &params, None, SW_SHOWNORMAL) };
            return None;
        }
        Command::new(exe).args(args).spawn().ok()
    }

    pub fn run() -> i32 {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let value = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .and_then(|i| args.get(i + 1))
        };
        let hung = args.iter().any(|a| a == "--hung");
        if let Some(tag) = value("--child") {
            let seconds = args
                .iter()
                .position(|a| a == "--child")
                .and_then(|i| args.get(i + 2))
                .and_then(|s| s.parse().ok())
                .unwrap_or(60);
            child(tag, seconds, hung);
            return 0;
        }
        if let Some(title) = value("--serve-legacy") {
            let seconds = value("--seconds")
                .and_then(|s| s.parse().ok())
                .unwrap_or(300);
            let switch = value("--switch-after").and_then(|s| s.parse().ok());
            return serve_legacy(title, seconds, switch);
        }
        if let Some(title) = value("--serve-window") {
            let seconds = value("--seconds")
                .and_then(|s| s.parse().ok())
                .unwrap_or(120);
            return serve_window(title, seconds);
        }
        let out = |label| Out {
            label,
            file: RefCell::new(value("--out").and_then(|path| File::create(path).ok())),
            passed: Cell::new(0),
            failed: Cell::new(0),
        };
        if let Some(title) = value("--elevated-target") {
            let out = out("ELEVATED");
            elevated_target(&out, title);
            return out.finish();
        }
        let elevated = args.iter().any(|a| a == "--elevated");
        let out = out("PLACEMENT");
        out.info(&format!(
            "os_version {}, session {:?}",
            desktop::os_version(),
            desktop::session_state()
        ));
        let tag = format!("{}", std::process::id());
        let mut second = start_child(&tag, 60, hung, elevated);

        // Windows of this process, on a thread that keeps them responsive.
        let (sender, own) = mpsc::channel();
        let own_tag = tag.clone();
        thread::spawn(move || {
            register_class();
            let title = format!("placement {own_tag} own");
            let _ = open_window(&title, WS_OVERLAPPEDWINDOW, SW_SHOWNORMAL);
            let _ = sender.send(open_empty_entries(&own_tag));
            pump_for(Duration::from_secs(60));
        });
        match own.recv().ok().flatten() {
            Some(legacy) => check_empty_entries(&out, &tag, legacy),
            None => out.check("windows with no area", Err("could not open them".into())),
        }
        match find(&format!("placement {tag} own")) {
            Some(window) => check_refused(&out, "own windows are left alone", window, true),
            None => out.check("own window", Err("not listed".into())),
        }

        let resizable = find(&format!("placement {tag} resizable"));
        let fixed = find(&format!("placement {tag} fixed"));
        match (resizable, fixed) {
            (Some(resizable), Some(fixed)) if elevated => {
                check_refused(
                    &out,
                    "an elevated app's window is refused",
                    resizable,
                    false,
                );
                check_refused(
                    &out,
                    "an elevated app's fixed window is refused",
                    fixed,
                    false,
                );
            }
            (Some(resizable), Some(fixed)) => {
                check_resizable(&out, resizable);
                check_fixed(&out, fixed);
                check_aware(&out, &tag);
            }
            _ => out.check(
                "test windows",
                Err("the second copy's windows did not appear".into()),
            ),
        }
        if hung && !elevated {
            match (
                find(&format!("placement {tag} hung")),
                find(&format!("placement {tag} hung normal")),
            ) {
                (Some(maximized), Some(normal)) => check_hung(&out, maximized, normal),
                _ => out.check("hung windows", Err("not listed".into())),
            }
        } else {
            out.line("SKIP hung windows: run with --hung, without --elevated");
        }

        if let Some(child) = &mut second {
            let _ = child.kill();
            let _ = child.wait();
        }
        out.finish()
    }
}
