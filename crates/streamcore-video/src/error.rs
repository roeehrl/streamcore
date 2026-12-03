//! Errors and wire codes (3.7). The codes are listed in `protocol/STREAM-CODES.md`.

/// A backend or validation failure. Reactions (3.7): `Unsupported` at plan time
/// picks the next encoder or codec; `DeviceLost` rebuilds the encoder with a new
/// generation and IDR (the rebuild budget: more than 3 failure-driven rebuilds
/// in 10 s fail the stream, see [`crate::threading`]); a recoverable
/// encoder failure runs recovery; `OutOfResources` drops the frame and retries
/// when a permit or surface is released, never on a fixed timer; `Timeout` enters
/// an `*Unknown` phase with the capture retained.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum MediaError {
    #[error("invalid settings")]
    InvalidSettings,
    #[error("unsupported")]
    Unsupported,
    #[error("permission denied")]
    PermissionDenied,
    #[error("source gone")]
    SourceGone,
    #[error("device lost")]
    DeviceLost,
    #[error("out of resources")]
    OutOfResources,
    #[error("encoder failed (recoverable: {recoverable})")]
    EncoderFailed { recoverable: bool },
    #[error("timed out")]
    Timeout,
    #[error("internal error")]
    Internal,
}

/// Wire codes, ported unchanged from the reference host; the strings are the
/// contract.
pub mod codes {
    // Commands.
    pub const CONFIG: &str = "stream.config";
    pub const LIMIT: &str = "stream.limit";
    pub const BUSY: &str = "stream.busy";
    pub const CANCELLED: &str = "stream.cancelled";
    pub const TIMEOUT: &str = "stream.timeout";
    pub const COMMAND: &str = "stream.command";
    pub const MISSING: &str = "stream.missing";
    // Mode.
    pub const VIEW_ONLY: &str = "stream.viewOnly";
    pub const VIEW_ONLY_UNAVAILABLE: &str = "stream.viewOnlyUnavailable";
    pub const OWN_WINDOW: &str = "stream.ownWindow";
    // Sources.
    pub const TARGET: &str = "stream.target";
    pub const DIMENSIONS: &str = "stream.dimensions";
    pub const CONTENT: &str = "stream.content";
    pub const VIEWPORT: &str = "stream.viewport";
    pub const FIT: &str = "stream.fit";
    pub const SCALE: &str = "stream.scale";
    pub const RESTORE: &str = "stream.restore";
    // Capture and encode.
    pub const START: &str = "stream.start";
    pub const STOP: &str = "stream.stop";
    pub const UPDATE: &str = "stream.update";
    pub const CAPTURE: &str = "stream.capture";
    pub const OUTPUT: &str = "stream.output";
    pub const ENCODER: &str = "stream.encoder";
    pub const ENCODE: &str = "stream.encode";
    pub const SEQUENCE: &str = "stream.sequence";
    /// A parked stream got no transport in time (8.8).
    pub const TRANSPORT: &str = "stream.transport";
    /// The graphics device under the stream was lost (a driver update or reset, a GPU removed or
    /// hung) and the stage that needed it could not go on. New in v1, so a client can tell it
    /// from a failure of the stage itself.
    pub const DEVICE: &str = "stream.device";
    // Canvas.
    pub const FIRST_FRAME: &str = "stream.firstFrame";
    pub const MEMBER_UNAVAILABLE: &str = "stream.memberUnavailable";
    pub const LAYOUT_CHANGED: &str = "stream.layoutChanged";
    // Sessions (8.7).
    pub const SESSION_STALE: &str = "session.stale";
    /// Permission codes are `permission.*` (docs/INPUT-MODEL.md).
    pub const PERMISSION_PREFIX: &str = "permission.";

    /// Every `stream.*` and `session.*` code above.
    pub const ALL: &[&str] = &[
        CONFIG,
        LIMIT,
        BUSY,
        CANCELLED,
        TIMEOUT,
        COMMAND,
        MISSING,
        VIEW_ONLY,
        VIEW_ONLY_UNAVAILABLE,
        OWN_WINDOW,
        TARGET,
        DIMENSIONS,
        CONTENT,
        VIEWPORT,
        FIT,
        SCALE,
        RESTORE,
        START,
        STOP,
        UPDATE,
        CAPTURE,
        OUTPUT,
        ENCODER,
        ENCODE,
        SEQUENCE,
        TRANSPORT,
        DEVICE,
        FIRST_FRAME,
        MEMBER_UNAVAILABLE,
        LAYOUT_CHANGED,
        SESSION_STALE,
    ];
}

impl MediaError {
    /// The wire code for this error when it ends the stage `stage` (one of
    /// [`codes`]). Invalid settings, a gone source, a lost device and a timeout
    /// keep their own code; everything else is reported as the stage that failed.
    pub fn wire_code(&self, stage: &'static str) -> &'static str {
        match self {
            Self::InvalidSettings => codes::CONFIG,
            Self::SourceGone => codes::CONTENT,
            Self::DeviceLost => codes::DEVICE,
            Self::Timeout => codes::TIMEOUT,
            _ => stage,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_with_a_code_of_their_own_keep_it_whatever_the_stage() {
        for stage in [codes::CAPTURE, codes::OUTPUT, codes::ENCODER, codes::ENCODE] {
            assert_eq!(MediaError::InvalidSettings.wire_code(stage), codes::CONFIG);
            assert_eq!(MediaError::SourceGone.wire_code(stage), codes::CONTENT);
            assert_eq!(MediaError::DeviceLost.wire_code(stage), codes::DEVICE);
            assert_eq!(MediaError::Timeout.wire_code(stage), codes::TIMEOUT);
        }
    }

    #[test]
    fn other_errors_are_reported_as_the_stage_that_failed() {
        for error in [
            MediaError::Unsupported,
            MediaError::PermissionDenied,
            MediaError::OutOfResources,
            MediaError::EncoderFailed { recoverable: true },
            MediaError::EncoderFailed { recoverable: false },
            MediaError::Internal,
        ] {
            assert_eq!(error.wire_code(codes::ENCODER), codes::ENCODER);
            assert_eq!(error.wire_code(codes::OUTPUT), codes::OUTPUT);
        }
    }

    #[test]
    fn the_device_code_is_listed() {
        assert_eq!(codes::DEVICE, "stream.device");
        assert!(codes::ALL.contains(&codes::DEVICE));
    }
}
