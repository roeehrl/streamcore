//! Windows input injection for a stream host: what a client draws, taps and types becomes real
//! Windows input.
//!
//! - **Pen**: a synthetic pointer device (`CreateSyntheticPointerDevice`,
//!   `InjectSyntheticPointerInput`), so pressure, tilt, the eraser and the barrel button reach
//!   painting apps as Windows Ink. Hover moves the pen without touching. Without a pen device the
//!   mouse stands in, so the pointer and clicks still work.
//! - **Touch**: two contacts on a synthetic touch device, so apps see an ordinary pinch, rotate
//!   or pan.
//! - **Mouse**: moves, buttons, the wheel, pinch zoom as wheel notches, and a pan as a middle or
//!   Space drag.
//! - **Keys**: positions by virtual key and scan code; shortcuts resolved by character on the
//!   focused window's keyboard layout (`VkKeyScanExW`), guarded against fallbacks that would
//!   close a window; text typed as layout keys or `KEYEVENTF_UNICODE`, one character at a time.
//!
//! The crate decodes no network messages and knows no product protocol. A host hands
//! [`InputEvent`]s to an [`Injector`], with points normalized to a [`TargetRect`] it supplies per
//! event.
//!
//! **What the target rectangle scopes.** The rectangle confines the mouse, the pen and touch:
//! every point is clamped into it, and an event with a number that is not finite is refused. It
//! does not scope the keyboard. Keys, shortcuts and text go to whichever window has the keyboard
//! focus, wherever that window is. A host that confines control to one window must give that
//! window the focus before it injects keys, and keep checking that it still has it.
//!
//! **The lease.** Only the holder of the [`InputLease`] may inject. The lease is exclusive and
//! revocable; when it ends, however it ends, every key, button and contact that is held is
//! released and what was still queued is discarded. Ending a lease takes effect at once and
//! never waits for the injection thread; the `_and_wait` calls wait, with a timeout, for the
//! release to be done. A holder whose lease is ended by someone else hears
//! [`Feedback::LeaseRevoked`].
//!
//! Injection runs on the injector's own thread; [`Injector::inject`] queues and returns. The queue
//! is bounded: under pressure pointer moves are merged or dropped, and an event that may not be
//! dropped and does not fit revokes the lease and releases everything, so nothing stays held.
//! [`Capabilities`] (whether a pen and a touch device exist) is read once, when the injector
//! starts.
//!
//! **Bringing a window forward.** [`Injector::bring_forward`] brings a window to the foreground
//! past Windows' foreground lock, on the injection thread, as a step of the lease holder's input:
//! the Alt tap Windows wants to see goes in order with the client's keys, never between a key's
//! down and up.
//!
//! **Pen settings.** [`ink::pen_settings`] reads the Windows Ink settings that change what
//! injected pen input does (Windows 11's shell handwriting), for a host to warn about.
//!
//! **Key labels.** [`key_labels`] gives a host what to show for keys in the language of the layout
//! they go to: each key's name as Windows shows it ("Strg" for Ctrl on a German layout) and the
//! characters keys type with AltGr.
//!
//! **Local IPC.** With the `ipc` feature, [`ipc`] makes a named-pipe server only the current user
//! can open and checks that a pipe's server is the current user's, for a host's single-instance
//! pipe.
//!
//! **Desktop state.** [`desktop`] reads what a host reports beside the stream and acts on: the
//! focused window's keyboard layout, the foreground app, the windows a switcher would list,
//! bringing one to the foreground, where a window is (the [`TargetRect`] for a stream of that
//! window), placing a window (restoring it, moving and sizing it, fitting its visible frame to a
//! client's aspect), whether the desktop can take input now, and the Windows version. Those
//! functions inject nothing and need no lease.
//!
//! The rules (key tables, layout mapping, pacing, the pen and touch sessions, the lease,
//! coordinate mapping and what is held) are portable and tested on every platform, behind the
//! [`Backend`] trait. The Win32 calls are in `win`, built on Windows only.

pub mod desktop;
pub mod geometry;
pub mod ink;
pub mod ipc;
pub mod key_labels;
pub mod keys;
pub mod layout;
pub mod lease;
pub mod pacer;
pub mod pan;
pub mod pen;
pub mod touch;

mod engine;
mod event;
mod foreground;
mod injector;
mod queue;

#[cfg(windows)]
mod win;

pub use desktop::{
    AppWindow, ForegroundApp, LayoutFamily, LayoutId, SessionState, WindowBounds, WindowId,
    WindowLayout,
};
pub use engine::{Backend, SendOp};
pub use event::{
    ClickEvent, Feedback, FeedbackSink, InjectError, InputEvent, PanDragEvent, PenEvent,
    RevokeReason, ScrollEvent, TouchEvent, UnavailableKey, ZoomEvent,
};
pub use foreground::Activation;
pub use geometry::{TargetRect, VirtualScreen};
pub use injector::{Capabilities, Injector, InputLease};
pub use layout::{HostKeyState, KeyLayout, KeyStroke, KeyUnavailable};
pub use pen::PenFrame;
pub use queue::{MAX_PENDING_OPERATIONS, MAX_PENDING_TEXT_UNITS};
pub use touch::Contacts;
