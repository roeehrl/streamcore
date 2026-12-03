//! Prints what every function of `streamcore_input_windows::desktop` reads, for a look at a real
//! Windows desktop:
//!
//! ```text
//! cargo run -p streamcore-input-windows --example desktop
//! cargo run -p streamcore-input-windows --example desktop -- --watch 30
//! cargo run -p streamcore-input-windows --example desktop -- --activate 2
//! ```
//!
//! With no arguments it prints once and changes nothing. `--watch <seconds>` then polls for that
//! long and prints a line whenever the foreground app, the focused layout or the session's state
//! changes (switch windows, switch layouts, lock the workstation). `--activate <n>` asks Windows
//! to bring the n-th listed window to the foreground and prints whether it agreed; it is the one
//! thing here that changes anything. (`examples/placement.rs` checks moving and sizing windows,
//! on windows it opens itself.) `--out <path>` writes the same lines to a file, for a
//! launch with no console.
//!
//! Run from a service or over SSH there is no interactive desktop, and it says so: no foreground
//! app, no windows, a `Detached` session.

// The diagnostics of each listed window (its extended style and the windows it owns) read
// Win32 directly, which is `unsafe` in windows-rs; the crate denies unsafe outside `src/win/sys`
// and this example allows it for itself.
#![allow(unsafe_code)]

#[cfg(not(windows))]
fn main() {
    println!("desktop: this example reads the Windows desktop; nothing was run");
}

#[cfg(windows)]
fn main() {
    show::run();
}

#[cfg(windows)]
mod show {
    use std::fs::File;
    use std::io::Write;
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use std::ffi::c_void;

    use streamcore_input_windows::desktop::{
        self, ForegroundApp, LayoutId, SessionState, WindowId, labelled_keys,
    };
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongW, GetWindowRect,
        IsWindowVisible,
    };
    use windows::core::BOOL;

    fn hwnd(window: WindowId) -> HWND {
        HWND(window.native_id() as i64 as isize as *mut c_void)
    }

    /// `EnumWindows`' callback: adds the window to the `Vec<HWND>` `list` points to.
    unsafe extern "system" fn collect(window: HWND, list: LPARAM) -> BOOL {
        // SAFETY: `list` is the `Vec<HWND>` `diagnostics` passes, live for the enumeration.
        unsafe { &mut *(list.0 as *mut Vec<HWND>) }.push(window);
        true.into()
    }

    /// The window's extended style, how many top-level windows it owns (and how many of those
    /// are visible), and its outer size as `GetWindowRect` reads it in this process's units.
    fn diagnostics(window: WindowId) -> String {
        let handle = hwnd(window);
        let mut all: Vec<HWND> = Vec::new();
        // SAFETY: `collect` matches the callback and gets the pointer to `all`, live meanwhile.
        let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut all as isize)) };
        let owned: Vec<HWND> = all
            .into_iter()
            // SAFETY: a query on a window handle.
            .filter(|w| unsafe { GetWindow(*w, GW_OWNER) }.is_ok_and(|o| o == handle))
            .collect();
        // SAFETY: a query on a window handle.
        let visible = owned
            .iter()
            .filter(|w| unsafe { IsWindowVisible(**w) }.as_bool());
        let visible = visible.count();
        // SAFETY: reads one of the window's own values.
        let ex_style = unsafe { GetWindowLongW(handle, GWL_EXSTYLE) } as u32;
        let mut rect = RECT::default();
        // SAFETY: `rect` is a live RECT the call writes.
        let size = unsafe { GetWindowRect(handle, &mut rect) }
            .map(|()| format!("{}x{}", rect.right - rect.left, rect.bottom - rect.top))
            .unwrap_or_else(|_| "unreadable".into());
        format!(
            "ex_style {ex_style:#010x}, owns {} ({visible} visible), size {size}",
            owned.len()
        )
    }

    struct Out(Option<File>);

    impl Out {
        fn line(&mut self, text: &str) {
            println!("{text}");
            if let Some(file) = &mut self.0 {
                let _ = writeln!(file, "{text}");
            }
        }
    }

    fn path(path: Option<&std::path::Path>) -> String {
        path.map_or_else(|| "(unknown)".to_owned(), |p| p.display().to_string())
    }

    fn foreground(app: Option<&ForegroundApp>) -> String {
        match app {
            Some(app) => format!(
                "pid {} {} {:?} {:?}",
                app.pid,
                path(app.exe_path.as_deref()),
                app.window_title,
                app.window
            ),
            None => "none".to_owned(),
        }
    }

    fn print_layout(out: &mut Out) {
        let Some(layout) = desktop::focused_layout() else {
            out.line("focused_layout: none");
            return;
        };
        out.line(&format!(
            "focused_layout: id {} name {:?} locale {} family {} ({} keys labelled)",
            layout.id,
            layout.name,
            layout.locale.as_deref().unwrap_or("(none)"),
            layout.short.as_deref().unwrap_or("(other)"),
            layout.labels.len()
        ));
        // The labels in HID order, eight to a line: usage=base/shifted.
        let labels: Vec<String> = labelled_keys()
            .filter_map(|hid| {
                let label = layout.labels.get(&hid.to_string())?;
                Some(format!("{hid}={}", label.join("/")))
            })
            .collect();
        for row in labels.chunks(8) {
            out.line(&format!("  {}", row.join("  ")));
        }
    }

    fn print_all(out: &mut Out) {
        out.line(&format!("os_version: {}", desktop::os_version()));
        out.line(&format!("session_state: {:?}", desktop::session_state()));
        out.line(&format!(
            "focused_layout_id: {:?}",
            desktop::focused_layout_id()
        ));
        print_layout(out);
        out.line(&format!(
            "foreground_app: {}",
            foreground(desktop::foreground_app().as_ref())
        ));
        let apps = desktop::running_apps();
        out.line(&format!("running_apps: {}", apps.len()));
        for (index, app) in apps.iter().enumerate() {
            out.line(&format!(
                "  {index}: pid {} {}{} {:?} {:?}",
                app.pid,
                path(app.exe_path.as_deref()),
                if app.minimized { " (minimized)" } else { "" },
                app.title,
                app.window
            ));
            out.line(&format!("     {}", diagnostics(app.window)));
            if app.content != app.window {
                out.line(&format!(
                    "     content {:?}: {}",
                    app.content,
                    diagnostics(app.content)
                ));
            }
            // Where it is, and the number a capture backend would name it by.
            match desktop::window_bounds(app.content) {
                Some(bounds) => out.line(&format!(
                    "     native id {:#x}, frame {:?}, client {:?}",
                    app.content.native_id(),
                    bounds.frame,
                    bounds.client
                )),
                None => out.line(&format!(
                    "     native id {:#x}, no bounds",
                    app.content.native_id()
                )),
            }
            if let Some(layout) = desktop::window_layout(app.content) {
                out.line(&format!(
                    "     outer {:?}, work area {:?}, dpi {:?}, {:?} at {:?}{}{}{}{}",
                    layout.outer,
                    layout.work_area,
                    layout.monitor_dpi,
                    layout.dpi_awareness,
                    layout.window_dpi,
                    if layout.maximized { ", maximized" } else { "" },
                    if layout.resizable { "" } else { ", fixed size" },
                    if layout.own_process { ", own" } else { "" },
                    if layout.higher_integrity {
                        ", elevated"
                    } else {
                        ""
                    },
                ));
            }
        }
    }

    fn activate(out: &mut Out, index: usize) {
        let apps = desktop::running_apps();
        let Some(app) = apps.get(index) else {
            out.line(&format!("activate: no window {index} in the list"));
            return;
        };
        let agreed = desktop::activate(app.window);
        sleep(Duration::from_millis(300));
        let now = desktop::foreground_app();
        out.line(&format!(
            "activate {index} ({:?}): {agreed}; in the foreground afterwards: {}",
            app.title,
            now.is_some_and(|front| front.entry == Some(app.window) || front.window == app.content)
        ));
    }

    fn watch(out: &mut Out, seconds: u64) {
        out.line(&format!("watching for {seconds} s"));
        let started = Instant::now();
        let mut last: Option<(Option<ForegroundApp>, Option<LayoutId>, SessionState)> = None;
        while started.elapsed() < Duration::from_secs(seconds) {
            let now = (
                desktop::foreground_app(),
                desktop::focused_layout_id(),
                desktop::session_state(),
            );
            if last.as_ref() != Some(&now) {
                let layout = desktop::focused_layout();
                out.line(&format!(
                    "{:6.1} s  {:?}  layout {} ({:?})  foreground {}",
                    started.elapsed().as_secs_f64(),
                    now.2,
                    layout.as_ref().map_or("none", |l| l.id.as_str()),
                    now.1,
                    foreground(now.0.as_ref())
                ));
                last = Some(now);
            }
            sleep(Duration::from_millis(200));
        }
    }

    pub fn run() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let value = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .and_then(|i| args.get(i + 1))
        };
        let mut out = Out(value("--out").and_then(|path| File::create(path).ok()));
        print_all(&mut out);
        if let Some(index) = value("--activate").and_then(|n| n.parse().ok()) {
            activate(&mut out, index);
        }
        if let Some(seconds) = value("--watch").and_then(|n| n.parse().ok()) {
            watch(&mut out, seconds);
        }
    }
}
