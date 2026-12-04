//! `Windows.UI.Input.Inking.PenAndInkSettings`, for [`crate::ink`]. WinRT calls are safe in
//! windows-rs; nothing here is `unsafe`.

use windows::UI::Input::Inking::PenAndInkSettings;

/// What `PenAndInkSettings` answered, each `None` where the call failed.
pub(crate) struct Reported {
    pub(crate) handwriting_into_text_fields: Option<bool>,
    pub(crate) touch_handwriting: Option<bool>,
}

/// `None` when the class cannot be activated (before Windows 10 1809, or an edition without it).
pub(crate) fn read() -> Option<Reported> {
    let settings = PenAndInkSettings::GetDefault().ok()?;
    Some(Reported {
        handwriting_into_text_fields: settings.IsHandwritingDirectlyIntoTextFieldEnabled().ok(),
        touch_handwriting: settings.IsTouchHandwritingEnabled().ok(),
    })
}
