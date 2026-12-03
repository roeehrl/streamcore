//! Prints what `streamcore_input_windows::key_labels` reads: each key's name as Windows shows it
//! and the characters keys type with AltGr, for the focused window's layout and, if asked, for
//! another layout:
//!
//! ```text
//! cargo run -p streamcore-input-windows --example key_labels
//! cargo run -p streamcore-input-windows --example key_labels -- --layout 00000407 --out labels.txt
//! ```
//!
//! With no arguments it reads only. `--layout <KLID>` also reads that layout (00000407 is German):
//! if it is not loaded in this session, it is loaded with `LoadKeyboardLayoutW` without
//! activating it (`KLF_NOTELLSHELL`, no `KLF_ACTIVATE`), so no window's layout changes, and
//! unloaded again before the example ends; while it runs, the layout may show in the input
//! switcher, and if the example is killed before it unloads, it stays there until the user signs
//! out. At the end it checks that the focused window's layout is the one it was at the start. For German it also checks that "@" is AltGr+Q and prints `PASS` or `FAIL`.
//! `--out <path>` writes the same lines to a file, for a launch with no console.

// Loading a layout is plain Win32, which is `unsafe` in windows-rs. The crate denies unsafe
// outside `src/win/sys`; this example allows it for itself.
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
    use std::fs::File;
    use std::io::Write;

    use streamcore_input::NamedKey;
    use streamcore_input_windows::desktop::{self, LayoutId};
    use streamcore_input_windows::key_labels::{self, KeyLabels};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyboardLayoutList, HKL, KLF_NOTELLSHELL, LoadKeyboardLayoutW, UnloadKeyboardLayout,
    };
    use windows::core::HSTRING;

    struct Out(Option<File>);

    impl Out {
        fn line(&mut self, text: &str) {
            println!("{text}");
            if let Some(file) = &mut self.0 {
                let _ = writeln!(file, "{text}");
            }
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

    pub fn run() -> i32 {
        let args: Vec<String> = std::env::args().collect();
        let value = |name: &str| {
            args.iter()
                .position(|arg| arg == name)
                .and_then(|at| args.get(at + 1))
                .cloned()
        };
        let mut out = Out(value("--out").and_then(|path| File::create(path).ok()));
        let mut failed = false;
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

        if let Some(klid) = value("--layout") {
            let before = loaded();
            // SAFETY: a NUL-terminated layout identifier; without KLF_ACTIVATE the layout is
            // only loaded, and no thread's layout changes.
            match unsafe { LoadKeyboardLayoutW(&HSTRING::from(klid.as_str()), KLF_NOTELLSHELL) } {
                Ok(layout) => {
                    let ours = !before.contains(&layout);
                    let labels =
                        key_labels::layout_key_labels(LayoutId::from_raw(layout.0 as usize));
                    print(
                        &mut out,
                        &format!(
                            "{klid} (handle {:#x}, loaded here: {ours})",
                            layout.0 as usize
                        ),
                        &labels,
                    );
                    if klid == "00000407" {
                        let at = labels.alt_gr_key("@");
                        let pass = at == Some((0x14, false));
                        failed |= !pass;
                        out.line(&format!(
                            "{} german @ is AltGr+Q: {at:?}",
                            if pass { "PASS" } else { "FAIL" }
                        ));
                    }
                    if ours {
                        // SAFETY: unloads the layout this example loaded, and only that one.
                        let unloaded = unsafe { UnloadKeyboardLayout(layout) }.is_ok();
                        out.line(&format!("unloaded {klid}: {unloaded}"));
                    }
                }
                Err(error) => {
                    failed = true;
                    out.line(&format!("FAIL load {klid}: {error}"));
                }
            }
        }
        // Reading names activates a layout on a thread of the read's own; nothing else changes.
        let focused_after = desktop::focused_layout_id();
        let unchanged = focused_before == focused_after;
        failed |= !unchanged;
        out.line(&format!(
            "{} focused layout unchanged: {focused_before:?} {focused_after:?}",
            if unchanged { "PASS" } else { "FAIL" }
        ));
        i32::from(failed)
    }
}
