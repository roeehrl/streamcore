//! Windows Ink settings that change what a stream host's injected input does, for a host to warn
//! about.
//!
//! **Shell handwriting.** Windows 11 can turn a pen tap in a text field into a handwriting panel
//! ("Use your handwriting to enter text" under Pen & Windows Ink). With it on, a tap of the
//! client's pen in a text field opens that panel, and the panel can swallow the first text the
//! client types next. A host warns when it is on and offers the pen settings (`ms-settings:pen`),
//! where the user turns it off. Windows 10 has no such panel: there the same setting is a switch
//! for apps that show their own handwriting view, which injected input does not trip, so
//! [`PenSettings::shell_handwriting`] is `None` there.
//!
//! Windows exposes these only through WinRT (`Windows.UI.Input.Inking.PenAndInkSettings`,
//! Windows 10 1809 and later: `UniversalApiContract` 7, build 17763); there is no Win32 call or
//! documented registry value for them. Both properties read here are on the class's first
//! interface (`IPenAndInkSettings`), so they are there wherever the class is; only
//! `SetPenHandedness`, not used here, came later.
//! The rule that reads the answers is portable and tested on every platform; the read itself is
//! built on Windows only.

/// The first build of Windows 11.
pub const WINDOWS_11_BUILD: u32 = 22000;

/// The pen settings a host acts on. `None` in a field: Windows did not say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PenSettings {
    /// Windows 11's shell handwriting is on: a pen tap in a text field opens a handwriting panel,
    /// which can swallow the next text typed. `None` on Windows 10, which has no shell
    /// handwriting, and when Windows does not say.
    pub shell_handwriting: Option<bool>,
    /// Handwriting with a finger is on (`IsTouchHandwritingEnabled`), as Windows reports it.
    /// Reported for completeness; a host has no known reason to warn about it.
    pub touch_handwriting: Option<bool>,
}

impl PenSettings {
    /// The settings from what `PenAndInkSettings` answered on Windows build `build`:
    /// `IsHandwritingDirectlyIntoTextFieldEnabled` and `IsTouchHandwritingEnabled`, each `None`
    /// when the call failed. The first means shell handwriting only on Windows 11.
    pub fn from_reported(
        build: u32,
        handwriting_into_text_fields: Option<bool>,
        touch_handwriting: Option<bool>,
    ) -> Self {
        Self {
            shell_handwriting: handwriting_into_text_fields.filter(|_| build >= WINDOWS_11_BUILD),
            touch_handwriting,
        }
    }

    /// Whether a host should warn: shell handwriting is on, so text a client types after a pen
    /// tap in a text field can be lost. False when it is off or unknown.
    pub fn warn_shell_handwriting(&self) -> bool {
        self.shell_handwriting == Some(true)
    }
}

/// Reads the pen settings. `None` when Windows offers no `PenAndInkSettings` (before Windows 10
/// 1809, or an edition without it) or the Windows version cannot be read.
///
/// A WinRT call: on a thread that has not initialized COM, windows-rs joins the process's
/// multithreaded apartment for it (`CoIncrementMTAUsage`), which stays for the life of the
/// process. It reads only; nothing is changed. Cheap enough to call when a host opens its
/// settings or a client connects; there is no change notification.
#[cfg(windows)]
pub fn pen_settings() -> Option<PenSettings> {
    let (_, _, build) = crate::win::sys::desktop::os_version()?;
    let reported = crate::win::ink::read()?;
    Some(PenSettings::from_reported(
        build,
        reported.handwriting_into_text_fields,
        reported.touch_handwriting,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOWS_10: u32 = 19045;
    const WINDOWS_11: u32 = 26100;

    #[test]
    fn shell_handwriting_is_read_on_windows_11_only() {
        let on_11 = PenSettings::from_reported(WINDOWS_11, Some(true), Some(false));
        assert_eq!(on_11.shell_handwriting, Some(true));
        assert!(on_11.warn_shell_handwriting());
        let first_11 = PenSettings::from_reported(WINDOWS_11_BUILD, Some(true), None);
        assert!(first_11.warn_shell_handwriting());
        // The same answer on Windows 10 is another setting.
        let on_10 = PenSettings::from_reported(WINDOWS_10, Some(true), Some(true));
        assert_eq!(on_10.shell_handwriting, None);
        assert!(!on_10.warn_shell_handwriting());
        assert_eq!(on_10.touch_handwriting, Some(true));
    }

    #[test]
    fn off_or_unknown_is_no_warning() {
        let off = PenSettings::from_reported(WINDOWS_11, Some(false), Some(false));
        assert_eq!(off.shell_handwriting, Some(false));
        assert!(!off.warn_shell_handwriting());
        let unknown = PenSettings::from_reported(WINDOWS_11, None, None);
        assert_eq!(unknown, PenSettings::default());
        assert!(!unknown.warn_shell_handwriting());
    }

    /// On a real Windows computer: the settings read, wherever the test runs (a service or an SSH
    /// session reads the same per-user settings). `examples/pen_settings.rs` prints them.
    #[cfg(windows)]
    mod on_windows {
        use super::super::*;

        #[test]
        fn pen_settings_are_read_where_windows_has_them() {
            let settings = pen_settings();
            println!("pen_settings {settings:?}");
            let (_, _, build) = crate::win::sys::desktop::os_version().expect("version");
            // PenAndInkSettings is there from Windows 10 1809.
            if build >= 17763 {
                assert!(settings.is_some());
            }
            if build < WINDOWS_11_BUILD {
                assert_eq!(settings.and_then(|s| s.shell_handwriting), None);
            }
        }
    }
}
