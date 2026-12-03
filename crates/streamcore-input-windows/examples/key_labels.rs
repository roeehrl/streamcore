//! Prints what `streamcore_input_windows::key_labels` reads: each key's name as Windows shows it
//! and the characters keys type with AltGr, for the focused window's layout and, if asked, for
//! another layout, and checks the names against Windows' own:
//!
//! ```text
//! cargo run -p streamcore-input-windows --example key_labels
//! cargo run -p streamcore-input-windows --example key_labels -- --layout 00000407 --background 20 --out labels.txt
//! ```
//!
//! - It always checks that the names read for this thread's own layout are the ones
//!   `GetKeyNameTextW` gives on this thread (which needs no activation).
//! - `--background <seconds>`: first waits up to that long until the foreground window is not
//!   this process's (click into another app, Notepad for example; a console window can count as
//!   this process's), so everything after runs as a host in the background would. `FAIL` if that
//!   does not happen in time.
//! - `--layout <KLID>` also reads that layout (00000407 is German): if it is not loaded in this
//!   session, it is loaded with `LoadKeyboardLayoutW` without activating it (`KLF_NOTELLSHELL`, no
//!   `KLF_ACTIVATE`), so no window's layout changes, and unloaded again before the example ends;
//!   while it runs, the layout may show in the input switcher, and if the example is killed before
//!   it unloads, it stays there until the user signs out. For German it checks that "@" is AltGr+Q
//!   and that left Ctrl and Delete have their German names. Then, as a reference, and only when
//!   this process does not own the focused window, a thread of its own activates the layout for
//!   itself (`ActivateKeyboardLayout`, no flags) and, if that takes, the names are compared with
//!   `GetKeyNameTextW`'s there; whether it took is printed (`INFO`), and the comparison is `SKIP`
//!   when it did not.
//! - At the end it checks that the focused window's layout is the one it was at the start.
//!
//! Every check prints `PASS`, `FAIL` or `SKIP` (an `INFO` line is not a check); the last line is
//! `KEY_LABELS n passed, m failed`, and the exit code is 0 only when nothing failed. `--out <path>`
//! writes the same lines to a file, for a launch with no console.

// Loading a layout and the reference reads are plain Win32, which is `unsafe` in windows-rs. The
// crate denies unsafe outside `src/win/sys`; this example allows it for itself.
#![allow(unsafe_code)]

#[cfg(not(windows))]
fn main() {
    println!("key_labels: this example reads Windows keyboard layouts; nothing was run");
}

#[cfg(windows)]
fn main() {
    std::process::exit(labels::run());
}

#[cfg(windows)]
mod labels {
    use std::collections::BTreeMap;
    use std::ffi::c_void;
    use std::fs::File;
    use std::io::Write;
    use std::time::{Duration, Instant};

    use streamcore_input::NamedKey;
    use streamcore_input_windows::desktop::{self, LayoutId};
    use streamcore_input_windows::key_labels::{self, KeyLabels};
    use streamcore_input_windows::keys;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        ACTIVATE_KEYBOARD_LAYOUT_FLAGS, ActivateKeyboardLayout, GetKeyNameTextW, GetKeyboardLayout,
        GetKeyboardLayoutList, HKL, KLF_NOTELLSHELL, LoadKeyboardLayoutW, UnloadKeyboardLayout,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    use windows::core::HSTRING;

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

    const SHOWN: [NamedKey; 12] = [
        NamedKey::Escape,
        NamedKey::Tab,
        NamedKey::Return,
        NamedKey::Backspace,
        NamedKey::Delete,
        NamedKey::Insert,
        NamedKey::Home,
        NamedKey::PageUp,
        NamedKey::Left,
        NamedKey::CapsLock,
        NamedKey::F1,
        NamedKey::KeypadEnter,
    ];
    /// The modifiers, left and right, by HID usage.
    const MODIFIERS: [(u16, &str); 8] = [
        (0xE0, "left Ctrl"),
        (0xE1, "left Shift"),
        (0xE2, "left Alt"),
        (0xE3, "left Windows"),
        (0xE4, "right Ctrl"),
        (0xE5, "right Shift"),
        (0xE6, "right Alt"),
        (0xE7, "right Windows"),
    ];

    fn print(out: &mut Out, title: &str, labels: &KeyLabels) {
        out.line(&format!("== {title}: {} names", labels.names.len()));
        for key in SHOWN {
            out.line(&format!("name {key:?}: {:?}", labels.name(key)));
        }
        for (hid, what) in MODIFIERS {
            out.line(&format!(
                "name {what}: {:?}",
                labels.names.get(&hid).map(String::as_str)
            ));
        }
        out.line(&format!("alt_gr: {} keys", labels.alt_gr.len()));
        for (hid, [plain, shifted]) in &labels.alt_gr {
            out.line(&format!("alt_gr {hid:#04x}: {plain:?} {shifted:?}"));
        }
    }

    /// The layouts loaded in this session.
    fn loaded() -> Vec<HKL> {
        // SAFETY: with no buffer the call returns how many layouts there are.
        let count = unsafe { GetKeyboardLayoutList(None) };
        let mut list = vec![HKL::default(); usize::try_from(count).unwrap_or(0)];
        // SAFETY: `list` is a slice the call writes at most its length of handles into.
        let written = unsafe { GetKeyboardLayoutList(Some(&mut list)) };
        list.truncate(usize::try_from(written).unwrap_or(0));
        list
    }

    /// The process that owns the foreground window (0 for none), and whether it is this one.
    fn foreground_process() -> (u32, bool) {
        // SAFETY: no arguments; a window handle or null.
        let window = unsafe { GetForegroundWindow() };
        let mut process = 0u32;
        if !window.is_invalid() {
            // SAFETY: a query on a window handle; `process` is a live u32 the call writes.
            unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
        }
        // SAFETY: no arguments.
        let own = unsafe { GetCurrentProcessId() };
        (process, process != 0 && process == own)
    }

    /// `GetKeyNameTextW` on the calling thread, in its active layout, for every named key, kept
    /// as `key_labels` keeps names (by HID usage; empty and control-character names left out).
    fn thread_names() -> BTreeMap<u16, String> {
        key_labels::named_keys()
            .filter_map(|hid| {
                let mut buffer = [0u16; 64];
                let param = key_labels::key_name_param(keys::hid_to_scan(hid));
                // SAFETY: a key-message lParam built from a scan code, and `buffer` the slice the
                // call writes at most its length (with the NUL) into.
                let written = unsafe { GetKeyNameTextW(param, &mut buffer) };
                let length = usize::try_from(written).ok().filter(|n| *n > 0)?;
                let name = String::from_utf16(buffer.get(..length)?).ok()?;
                (!name.chars().any(char::is_control)).then_some((hid, name))
            })
            .collect()
    }

    /// Up to eight keys whose names differ, for a failure's detail.
    fn differences(ours: &BTreeMap<u16, String>, theirs: &BTreeMap<u16, String>) -> String {
        let mut hids: Vec<u16> = ours.keys().chain(theirs.keys()).copied().collect();
        hids.sort_unstable();
        hids.dedup();
        hids.into_iter()
            .filter(|hid| ours.get(hid) != theirs.get(hid))
            .take(8)
            .map(|hid| format!("{hid:#04x}: {:?} vs {:?}", ours.get(&hid), theirs.get(&hid)))
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn compare(
        out: &mut Out,
        what: &str,
        ours: &BTreeMap<u16, String>,
        theirs: &BTreeMap<u16, String>,
    ) {
        if ours == theirs {
            out.check(!ours.is_empty(), &format!("{what} ({} names)", ours.len()));
        } else {
            out.check(false, &format!("{what}: {}", differences(ours, theirs)));
        }
    }

    /// The reference for a layout that is not this thread's: a thread of its own activates it
    /// for itself and asks `GetKeyNameTextW`. `None` when the activation did not take.
    fn activated_names(layout: HKL) -> Option<BTreeMap<u16, String>> {
        let raw = layout.0 as usize;
        std::thread::spawn(move || {
            let layout = HKL(raw as *mut c_void);
            // SAFETY: activates a loaded layout for the calling thread only (no flags).
            let _ = unsafe { ActivateKeyboardLayout(layout, ACTIVATE_KEYBOARD_LAYOUT_FLAGS(0)) };
            // SAFETY: the calling thread's layout; no other effect.
            (unsafe { GetKeyboardLayout(0) } == layout).then(thread_names)
        })
        .join()
        .ok()
        .flatten()
    }

    fn wait_for_background(out: &mut Out, seconds: u64) {
        out.line(&format!(
            "INFO waiting up to {seconds} s for another app's window to be in the foreground"
        ));
        let started = Instant::now();
        loop {
            let (process, ours) = foreground_process();
            if !ours {
                // SAFETY: no arguments.
                let own = unsafe { GetCurrentProcessId() };
                out.check(
                    true,
                    &format!("in the background: the foreground window is process {process}'s, this is {own}"),
                );
                return;
            }
            if started.elapsed() > Duration::from_secs(seconds) {
                out.check(
                    false,
                    "in the background: this process still owns the foreground window",
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn check_german(out: &mut Out, labels: &KeyLabels) {
        let at = labels.alt_gr_key("@");
        out.check(
            at == Some((0x14, false)),
            &format!("german @ is AltGr+Q: {at:?}"),
        );
        let ctrl = labels.names.get(&0xE0).map(String::as_str);
        let delete = labels.name(NamedKey::Delete);
        out.check(
            ctrl.is_some_and(|name| name.eq_ignore_ascii_case("strg"))
                && delete.is_some_and(|name| name.eq_ignore_ascii_case("entf")),
            &format!("german names: left Ctrl {ctrl:?}, Delete {delete:?}"),
        );
    }

    fn other_layout(out: &mut Out, klid: &str) {
        let before = loaded();
        // SAFETY: a NUL-terminated layout identifier; without KLF_ACTIVATE the layout is only
        // loaded, and no thread's layout changes.
        let layout = match unsafe { LoadKeyboardLayoutW(&HSTRING::from(klid), KLF_NOTELLSHELL) } {
            Ok(layout) => layout,
            Err(error) => return out.check(false, &format!("load {klid}: {error}")),
        };
        let ours = !before.contains(&layout);
        let labels = key_labels::layout_key_labels(LayoutId::from_raw(layout.0 as usize));
        print(
            out,
            &format!(
                "{klid} (handle {:#x}, loaded here: {ours})",
                layout.0 as usize
            ),
            &labels,
        );
        if klid == "00000407" {
            check_german(out, &labels);
        }
        let (_, owns_focus) = foreground_process();
        if owns_focus {
            out.line(
                "SKIP names against an activated thread: this process owns the focused window",
            );
        } else {
            match activated_names(layout) {
                Some(theirs) => {
                    out.line(
                        "INFO activating the layout on a thread of this background process took",
                    );
                    compare(
                        out,
                        &format!(
                            "{klid} names match GetKeyNameTextW on a thread with it activated"
                        ),
                        &labels.names,
                        &theirs,
                    );
                }
                None => {
                    out.line("INFO activating the layout on a thread of this background process did not take");
                    out.line(&format!(
                        "SKIP {klid} names against an activated thread: no reference"
                    ));
                }
            }
        }
        if ours {
            // SAFETY: unloads the layout this example loaded, and only that one.
            let unloaded = unsafe { UnloadKeyboardLayout(layout) }.is_ok();
            out.line(&format!("INFO unloaded {klid}: {unloaded}"));
        }
    }

    pub fn run() -> i32 {
        let args: Vec<String> = std::env::args().collect();
        let value = |name: &str| {
            args.iter()
                .position(|arg| arg == name)
                .and_then(|at| args.get(at + 1))
                .cloned()
        };
        let mut out = Out {
            file: value("--out").and_then(|path| File::create(path).ok()),
            passed: 0,
            failed: 0,
        };
        if let Some(seconds) = value("--background") {
            wait_for_background(&mut out, seconds.parse().unwrap_or(20));
        }
        let (process, owns_focus) = foreground_process();
        out.line(&format!(
            "INFO foreground window's process {process}; this process owns it: {owns_focus}"
        ));
        let focused_before = desktop::focused_layout_id();

        match (desktop::focused_layout(), key_labels::focused_key_labels()) {
            (Some(info), Some(labels)) => {
                print(
                    &mut out,
                    &format!("focused {} ({})", info.name, info.id),
                    &labels,
                );
            }
            _ => out.line("== focused: no window in the foreground"),
        }

        // This thread's own layout: Windows' names need no activation here.
        // SAFETY: the calling thread's layout; no other effect.
        let own = unsafe { GetKeyboardLayout(0) }.0 as usize;
        let labels = key_labels::layout_key_labels(LayoutId::from_raw(own));
        compare(
            &mut out,
            &format!("names of this thread's layout {own:#x} match GetKeyNameTextW"),
            &labels.names,
            &thread_names(),
        );

        if let Some(klid) = value("--layout") {
            other_layout(&mut out, &klid);
        }
        let focused_after = desktop::focused_layout_id();
        out.check(
            focused_before == focused_after,
            &format!("focused layout unchanged: {focused_before:?} {focused_after:?}"),
        );
        let line = format!("KEY_LABELS {} passed, {} failed", out.passed, out.failed);
        out.line(&line);
        i32::from(out.failed > 0)
    }
}
