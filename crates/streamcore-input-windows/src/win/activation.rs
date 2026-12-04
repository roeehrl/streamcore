//! Bringing a window to the foreground from the injection thread, for
//! [`Injector::bring_forward`](crate::Injector::bring_forward), which documents the steps. The
//! engine has sent the Alt tap already; this is the rest.

use super::sys::activation::{self, Attached};
use super::sys::desktop;
use crate::desktop::WindowId;
use crate::foreground::Activation;

pub(crate) fn bring_forward(window: WindowId) -> Activation {
    if !desktop::is_window(window) {
        return Activation::Gone;
    }
    // A cloaked window (on another virtual desktop, for one) is not shown, though "visible". A
    // window that does not take its messages could hold the injection thread up inside
    // SetForegroundWindow while the input is attached to its thread.
    if !desktop::is_visible(window)
        || activation::is_cloaked(window)
        || !activation::responds(window)
    {
        return Activation::Refused;
    }
    let target = activation::window_thread(window);
    if target == 0 {
        return Activation::Gone;
    }
    let agreed = {
        let _target = Attached::to(target);
        // The foreground window's thread too, unless it is the target's or does not respond.
        let _front = desktop::foreground_window()
            .filter(|front| *front != window && activation::responds(*front))
            .map(activation::window_thread)
            .filter(|thread| *thread != target)
            .and_then(Attached::to);
        desktop::set_foreground(window)
        // Both detached here, whatever Windows answered.
    };
    if !agreed {
        return Activation::Refused;
    }
    // Detached now, so both are posted to the window's thread and never waited for.
    activation::raise(window);
    let restored = desktop::is_minimized(window);
    if restored {
        activation::restore(window);
    }
    Activation::Activated { restored }
}
