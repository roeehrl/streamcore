//! Prints the Windows Ink settings `streamcore_input_windows::ink::pen_settings` reads, and
//! whether a host would warn about them:
//!
//! ```text
//! cargo run -p streamcore-input-windows --example pen_settings
//! cargo run -p streamcore-input-windows --example pen_settings -- --out pen_settings.txt
//! ```
//!
//! It reads only. `--out <path>` writes the same lines to a file, for a launch with no console.
//! The settings are per user, so run it as the user whose desktop is streamed.

#[cfg(not(windows))]
fn main() {
    println!("pen_settings: this example reads Windows settings; nothing was run");
}

#[cfg(windows)]
fn main() {
    use std::io::Write;
    use streamcore_input_windows::desktop;
    use streamcore_input_windows::ink;

    let mut out = std::env::args()
        .skip_while(|arg| arg != "--out")
        .nth(1)
        .and_then(|path| std::fs::File::create(path).ok());
    let mut line = |text: String| {
        println!("{text}");
        if let Some(file) = &mut out {
            let _ = writeln!(file, "{text}");
        }
    };
    line(format!("windows {}", desktop::os_version()));
    match ink::pen_settings() {
        Some(settings) => {
            line(format!(
                "shell_handwriting {:?}",
                settings.shell_handwriting
            ));
            line(format!(
                "touch_handwriting {:?}",
                settings.touch_handwriting
            ));
            line(format!("warn {}", settings.warn_shell_handwriting()));
        }
        None => line("pen_settings none (no PenAndInkSettings on this Windows)".to_owned()),
    }
}
