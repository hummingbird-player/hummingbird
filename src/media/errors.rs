use thiserror::Error;

#[derive(PartialEq, Eq, Debug, Clone, Error)]
pub enum OpenError {
    #[error("Format not supported by decoder")]
    UnsupportedFormat,
    #[error("I/O error: `{0:?}`")]
    Io(std::io::ErrorKind),
}

#[derive(PartialEq, Eq, Debug, Clone, Error)]
pub enum PlaybackStartError {
    /// This error means that, for what ever reason, the decoder's setup failed in a manner which
    /// should be impossible. Do not use this error for general decoder errors (use Undecodable
    /// instead), as it will cause the application to crash.
    #[error("The media file is not valid and cannot be played")]
    InvalidState,
    #[error("Media is open but has no audio")]
    NothingToPlay,
    #[error("Media is undecodable")]
    Undecodable,
    #[error("Failed to process media: {0}")]
    MediaError(String),
    /// The file couldn't be opened or recognised. `reason` picks the translated message shown
    /// to the user; `detail` is the original error, for logs.
    #[error("{detail}")]
    OpenFailed {
        reason: OpenFailureReason,
        detail: String,
    },
}

/// Why a file failed to open. Each reason has a translated message.
#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub enum OpenFailureReason {
    NotFound,
    PermissionDenied,
    TimedOut,
    NetworkUnreachable,
    NetworkDisconnected,
    Unsupported,
    Damaged,
    /// Shown using the original error text.
    Other,
}

impl OpenFailureReason {
    pub fn from_io(error: &std::io::Error) -> Self {
        #[cfg(target_os = "windows")]
        if let Some(code) = error.raw_os_error() {
            // network errors that std doesn't categorize
            match code {
                // ERROR_REM_NOT_LIST, ERROR_BAD_NETPATH, ERROR_UNEXP_NET_ERR, ERROR_BAD_NET_NAME,
                // ERROR_NO_NETWORK, ERROR_NETWORK_UNREACHABLE
                51 | 53 | 59 | 67 | 1222 | 1231 => return Self::NetworkUnreachable,
                // ERROR_NETNAME_DELETED, ERROR_DEV_NOT_EXIST
                64 | 55 => return Self::NetworkDisconnected,
                // ERROR_SEM_TIMEOUT
                121 => return Self::TimedOut,
                _ => {}
            }
        }
        Self::from_io_kind(error.kind())
    }

    pub fn from_io_kind(kind: std::io::ErrorKind) -> Self {
        use std::io::ErrorKind;
        match kind {
            ErrorKind::NotFound => Self::NotFound,
            ErrorKind::PermissionDenied => Self::PermissionDenied,
            ErrorKind::TimedOut => Self::TimedOut,
            ErrorKind::NetworkUnreachable
            | ErrorKind::NetworkDown
            | ErrorKind::HostUnreachable
            | ErrorKind::ConnectionRefused => Self::NetworkUnreachable,
            ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected
            | ErrorKind::StaleNetworkFileHandle => Self::NetworkDisconnected,
            ErrorKind::InvalidData | ErrorKind::UnexpectedEof => Self::Damaged,
            _ => Self::Other,
        }
    }

    /// Classifies an error from `try_open_media`.
    pub fn from_open_error(error: &anyhow::Error) -> Self {
        if let Some(error) = error.downcast_ref::<std::io::Error>() {
            Self::from_io(error)
        } else if let Some(error) = error.downcast_ref::<OpenError>() {
            match error {
                OpenError::UnsupportedFormat => Self::Unsupported,
                OpenError::Io(kind) => Self::from_io_kind(*kind),
            }
        } else {
            Self::Other
        }
    }
}

#[derive(PartialEq, Eq, Debug, Clone, Error)]
pub enum PlaybackReadError {
    /// This error means that, for what ever reason, the decoder's setup failed in a manner which
    /// should be impossible. Do not use this error for general decoder errors (use DecodeFatal
    /// instead), as it will cause the application to crash.
    #[error("The media file is not valid and cannot be played")]
    InvalidState,
    #[error("Media is open but was never started")]
    NeverStarted,
    #[error("End of file reached")]
    Eof,
    #[error("Channel count changed to {0}")]
    ChannelCountChanged(usize),
    #[error("Decode error: `{0}`")]
    DecodeFatal(String),
}

#[derive(PartialEq, Eq, Debug, Clone, Error)]
pub enum MetadataError {
    #[error("The media file is not valid and cannot be played")]
    InvalidState,
}

#[derive(PartialEq, Eq, Debug, Clone, Error)]
pub enum FrameDurationError {
    #[error("Frame length requested before decoding")]
    NeverStarted,
}

#[derive(PartialEq, Eq, Debug, Clone, Error)]
pub enum TrackDurationError {
    #[error("Media is open but was never started")]
    NeverStarted,
}

#[derive(PartialEq, Eq, Debug, Clone, Error)]
pub enum SeekError {
    #[error("The media file is not valid and cannot be played")]
    InvalidState,
    #[error("Unknown media provider error: `{0}`")]
    Unknown(String),
}

#[derive(PartialEq, Eq, Debug, Clone, Error)]
pub enum ChannelRetrievalError {
    #[error("The media file is not valid and cannot be played")]
    InvalidState,
    #[error("Media is open but was never started")]
    NeverStarted,
    #[error("Media is open but has no audio")]
    NothingToPlay,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn io_errors_are_classified_by_kind() {
        let missing = anyhow::Error::from(io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(
            OpenFailureReason::from_open_error(&missing),
            OpenFailureReason::NotFound
        );
        let stale = io::Error::from(io::ErrorKind::StaleNetworkFileHandle);
        assert_eq!(
            OpenFailureReason::from_io(&stale),
            OpenFailureReason::NetworkDisconnected
        );
    }

    #[test]
    fn provider_errors_are_classified() {
        let unsupported = anyhow::Error::from(OpenError::UnsupportedFormat);
        assert_eq!(
            OpenFailureReason::from_open_error(&unsupported),
            OpenFailureReason::Unsupported
        );
        let denied = anyhow::Error::from(OpenError::Io(io::ErrorKind::PermissionDenied));
        assert_eq!(
            OpenFailureReason::from_open_error(&denied),
            OpenFailureReason::PermissionDenied
        );
        let other = anyhow::anyhow!("something else");
        assert_eq!(
            OpenFailureReason::from_open_error(&other),
            OpenFailureReason::Other
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn smb_redirector_errors_are_network_failures() {
        assert_eq!(
            OpenFailureReason::from_io(&io::Error::from_raw_os_error(64)),
            OpenFailureReason::NetworkDisconnected
        );
        assert_eq!(
            OpenFailureReason::from_io(&io::Error::from_raw_os_error(53)),
            OpenFailureReason::NetworkUnreachable
        );
    }
}
