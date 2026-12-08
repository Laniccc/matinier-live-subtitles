pub mod child;
pub mod credential_channel;
pub mod protocol;
pub mod text;
pub mod history;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SidecarError {
    Protocol,
    Pipe,
    Deadline,
    Expired,
    NoCredit,
    QueueFull,
    Clock,
    Credentials,
    Launch,
    Capture,
    Source(protocol::Failure),
    Audio(crate::audio::AudioError),
    DeviceChanged,
    Exited,
    Cleanup,
    Busy,
}

pub type SidecarResult<T> = Result<T, SidecarError>;
