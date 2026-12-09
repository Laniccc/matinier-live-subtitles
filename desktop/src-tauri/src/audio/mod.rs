pub mod buffer;
pub mod clock;
pub mod format;
pub mod timeline;
pub mod wasapi;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioError {
    NotReady,
    EpochClosed,
    NoEndpoint,
    DeviceChanged,
    DeviceInvalidated,
    ServiceInterrupted,
    PowerInterrupted,
    UnsupportedFormat,
    FormatChanged,
    PacketTooLarge,
    PoolFull,
    Truncated,
    CaptureFailed,
    LoopbackInterfaceUnavailable,
    ReleaseFailed,
    StopFailed,
    Clock,
    Timestamp,
    Discontinuity,
    Drift,
    Expired,
    Downstream,
}

pub type Epoch = [u8; 16];
pub type AudioResult<T> = Result<T, AudioError>;
