use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use super::{SidecarError as Error, SidecarResult as Result};
use crate::audio::{
    Epoch,
    clock::{AudioClock, qpc_100ns},
    timeline::NormalizedFrame,
};
use crate::contract::{
    CONTROL_BODY_BYTES, MAX_AUDIO_AGE_MS, MAX_AUDIO_PACKET_BYTES, PCM_FRAME_BYTES,
    PCM_METADATA_BYTES, PIPE_DEADLINE_MS, PIPE_HEADER_BYTES, PIPE_MAGIC, PIPE_VERSION,
    STDOUT_LINE_BYTES,
};
use serde::{Deserialize, Serialize};

pub const TICKS_PER_MS: u64 = 10_000;
pub const PIPE_LIMIT: Duration = Duration::from_millis(PIPE_DEADLINE_MS);
pub const MAX_AGE: u64 = MAX_AUDIO_AGE_MS * TICKS_PER_MS;
const PACE: u64 = 10 * TICKS_PER_MS;

pub(crate) fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Control = 1,
    Audio = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Header {
    pub kind: Kind,
    pub epoch: Epoch,
    pub sequence: u64,
    pub oldest: u64,
    pub body: u32,
}

impl Header {
    pub fn decode(bytes: &[u8; PIPE_HEADER_BYTES]) -> Result<Self> {
        if &bytes[..4] != PIPE_MAGIC || bytes[4] != PIPE_VERSION || bytes[6..8] != [0; 2] {
            return Err(Error::Protocol);
        }
        let kind = match bytes[5] {
            1 => Kind::Control,
            2 => Kind::Audio,
            _ => return Err(Error::Protocol),
        };
        let epoch = bytes[8..24].try_into().unwrap();
        let sequence = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        let oldest = u64::from_le_bytes(bytes[32..40].try_into().unwrap());
        let body = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
        let valid = match kind {
            Kind::Control => oldest == 0 && (1..=CONTROL_BODY_BYTES as u32).contains(&body),
            Kind::Audio => {
                oldest != 0
                    && body % 2 == 0
                    && ((PCM_METADATA_BYTES + 2) as u32
                        ..=(PCM_METADATA_BYTES + PCM_FRAME_BYTES) as u32)
                        .contains(&body)
            }
        };
        if !valid || epoch == [0; 16] {
            return Err(Error::Protocol);
        }
        Ok(Self {
            kind,
            epoch,
            sequence,
            oldest,
            body,
        })
    }

    pub fn encode(self, to: &mut [u8]) {
        to[..4].copy_from_slice(PIPE_MAGIC);
        to[4..8].copy_from_slice(&[PIPE_VERSION, self.kind as u8, 0, 0]);
        to[8..24].copy_from_slice(&self.epoch);
        to[24..32].copy_from_slice(&self.sequence.to_le_bytes());
        to[32..40].copy_from_slice(&self.oldest.to_le_bytes());
        to[40..44].copy_from_slice(&self.body.to_le_bytes());
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Intent {
    Start,
    Verify,
}

#[derive(Clone)]
pub struct Connect {
    intent: Intent,
    workspace: String,
    region: &'static str,
    source: String,
    target: Option<String>,
}

impl Connect {
    pub fn new(
        intent: Intent,
        workspace: &str,
        region: &str,
        source: &str,
        target: Option<&str>,
    ) -> Result<Self> {
        let valid_language = |language: &str| {
            (2..=24).contains(&language.len())
                && language
                    .bytes()
                    .all(|c| c.is_ascii_alphabetic() || c == b'-')
        };
        let region = match region {
            "beijing" => "beijing",
            "singapore" => "singapore",
            _ => return Err(Error::Protocol),
        };
        if workspace.is_empty()
            || workspace.len() > 63
            || !workspace.as_bytes()[0].is_ascii_alphanumeric()
            || !workspace.as_bytes()[workspace.len() - 1].is_ascii_alphanumeric()
            || !workspace
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || !valid_language(source)
            || target.is_some_and(|language| !valid_language(language))
        {
            return Err(Error::Protocol);
        }
        Ok(Self {
            intent,
            workspace: workspace.into(),
            region,
            source: source.into(),
            target: target.map(str::to_owned),
        })
    }

    pub fn intent(&self) -> Intent {
        self.intent
    }
    pub fn has_translation(&self) -> bool {
        self.target.is_some()
    }
}

#[derive(Clone)]
pub enum Control {
    Clock(u8),
    Connect(Connect),
    Drain,
    Finish,
    Cancel,
    CancelDevice,
    Snapshot {
        generation: u64,
        cursor: String,
    },
    TextChunk {
        generation: u64,
        reference: String,
        offset: u64,
    },
}

#[derive(Serialize)]
struct ControlWire<'a> {
    op: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<u8>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    connect: Option<ConnectFields<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reference: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

#[derive(Serialize)]
struct ConnectFields<'a> {
    intent: Intent,
    workspace: &'a str,
    region: &'a str,
    source: &'a str,
    target: Option<&'a str>,
}

impl Control {
    fn wire(&self) -> ControlWire<'_> {
        let (op, phase, attempt, connect) = match self {
            Self::Clock(number) => ("start", Some("clock"), Some(*number), None),
            Self::Connect(c) => (
                "start",
                Some("connect"),
                None,
                Some(ConnectFields {
                    intent: c.intent,
                    workspace: &c.workspace,
                    region: c.region,
                    source: &c.source,
                    target: c.target.as_deref(),
                }),
            ),
            Self::Drain => ("stop", Some("drain"), None, None),
            Self::Finish => ("stop", Some("finish"), None, None),
            Self::Cancel => ("cancel", None, None, None),
            Self::CancelDevice => ("cancel", None, None, None),
            Self::Snapshot { .. } => ("snapshot", None, None, None),
            Self::TextChunk { .. } => ("text_chunk", None, None, None),
        };
        ControlWire {
            op,
            phase,
            attempt,
            connect,
            generation: match self {
                Self::Snapshot { generation, .. } | Self::TextChunk { generation, .. } => {
                    Some(*generation)
                }
                _ => None,
            },
            cursor: match self {
                Self::Snapshot { cursor, .. } => Some(cursor),
                _ => None,
            },
            reference: match self {
                Self::TextChunk { reference, .. } => Some(reference),
                _ => None,
            },
            offset: match self {
                Self::TextChunk { offset, .. } => Some(*offset),
                _ => None,
            },
            reason: if matches!(self, Self::CancelDevice) {
                Some("device_changed")
            } else {
                None
            },
        }
    }
}

pub struct Writer {
    epoch: Epoch,
    control_sequence: u64,
    audio: [u8; MAX_AUDIO_PACKET_BYTES],
    control: [u8; CONTROL_BODY_BYTES],
    next_audio_write: Option<Instant>,
}

impl Writer {
    pub fn new(epoch: Epoch) -> Self {
        Self {
            epoch,
            control_sequence: 0,
            audio: [0; MAX_AUDIO_PACKET_BYTES],
            control: [0; CONTROL_BODY_BYTES],
            next_audio_write: None,
        }
    }

    pub fn control(
        &mut self,
        write: &mut impl Write,
        message: &Control,
        deadline: Instant,
    ) -> Result<()> {
        let result = (|| {
            let capacity = self.control.len();
            let mut tail = self.control.as_mut_slice();
            serde_json::to_writer(&mut tail, &message.wire()).map_err(|_| Error::Protocol)?;
            let length = capacity - tail.len();
            let mut header = [0; PIPE_HEADER_BYTES];
            Header {
                kind: Kind::Control,
                epoch: self.epoch,
                sequence: self.control_sequence,
                oldest: 0,
                body: length as u32,
            }
            .encode(&mut header);
            write_exact(write, &header, deadline)?;
            write_exact(write, &self.control[..length], deadline)?;
            self.control_sequence = self
                .control_sequence
                .checked_add(1)
                .ok_or(Error::Protocol)?;
            Ok(())
        })();
        wipe(&mut self.control);
        result
    }

    pub fn audio(
        &mut self,
        writer: &mut impl Write,
        frame: NormalizedFrame,
        clock: &mut impl AudioClock,
        deadline: Instant,
    ) -> Result<()> {
        self.audio_guarded(writer, frame, clock, deadline, || true)
    }

    pub fn audio_guarded(
        &mut self,
        writer: &mut impl Write,
        frame: NormalizedFrame,
        clock: &mut impl AudioClock,
        deadline: Instant,
        admitted: impl Fn() -> bool,
    ) -> Result<()> {
        let result = (|| {
            let info = frame.info();
            let length = usize::from(info.samples) * 2;
            if info.epoch != self.epoch
                || length == 0
                || length > PCM_FRAME_BYTES
                || info.short_tail != (length < PCM_FRAME_BYTES)
                || info.first_sample_qpc_100ns < info.oldest_input_qpc_100ns
            {
                return Err(Error::Protocol);
            }
            let now = clock.now_100ns().map_err(|_| Error::Clock)?;
            age(info.oldest_input_qpc_100ns, now)?;
            Header {
                kind: Kind::Audio,
                epoch: self.epoch,
                sequence: info.sequence,
                oldest: info.oldest_input_qpc_100ns,
                body: (PCM_METADATA_BYTES + length) as u32,
            }
            .encode(&mut self.audio);
            self.audio[44..52].copy_from_slice(&info.first_sample_qpc_100ns.to_le_bytes());
            self.audio[52..60].copy_from_slice(&info.first_output_index.to_le_bytes());
            self.audio[60..62].copy_from_slice(&info.samples.to_le_bytes());
            self.audio[62..64].copy_from_slice(&u16::from(info.short_tail).to_le_bytes());
            frame
                .with_pcm(clock, |bytes| {
                    self.audio[64..64 + length].copy_from_slice(bytes)
                })
                .map_err(|_| Error::Expired)?;
            drop(frame);
            if let Some(next) = self.next_audio_write {
                let remaining = next.saturating_duration_since(Instant::now());
                if next >= deadline {
                    return Err(Error::Deadline);
                }
                if !remaining.is_zero() {
                    std::thread::sleep(remaining);
                }
            }
            let now = clock.now_100ns().map_err(|_| Error::Clock)?;
            age(info.oldest_input_qpc_100ns, now)?;
            self.next_audio_write = Some(Instant::now() + Duration::from_millis(10));
            write_guarded(writer, &self.audio[..64 + length], deadline, || {
                if !admitted() {
                    return Err(Error::Pipe);
                }
                age(
                    info.oldest_input_qpc_100ns,
                    clock.now_100ns().map_err(|_| Error::Clock)?,
                )
            })
        })();
        wipe(&mut self.audio);
        result
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        wipe(&mut self.audio);
        wipe(&mut self.control);
    }
}

pub(crate) fn write_exact(writer: &mut impl Write, bytes: &[u8], deadline: Instant) -> Result<()> {
    write_guarded(writer, bytes, deadline, || Ok(()))
}

fn write_guarded(
    writer: &mut impl Write,
    mut bytes: &[u8],
    deadline: Instant,
    mut admitted: impl FnMut() -> Result<()>,
) -> Result<()> {
    while !bytes.is_empty() {
        if Instant::now() >= deadline {
            return Err(Error::Deadline);
        }
        admitted()?;
        let count = writer.write(bytes).map_err(|_| Error::Pipe)?;
        if count == 0 || count > bytes.len() {
            return Err(Error::Pipe);
        }
        bytes = &bytes[count..];
    }
    if Instant::now() >= deadline {
        return Err(Error::Deadline);
    }
    Ok(())
}

pub(crate) fn age(oldest: u64, now: u64) -> Result<()> {
    match now.checked_sub(oldest) {
        Some(elapsed) if elapsed < MAX_AGE => Ok(()),
        _ => Err(Error::Expired),
    }
}

#[derive(Clone, Copy)]
struct Flight {
    sequence: u64,
    sent: u64,
    deadline: u64,
}

pub struct Credit {
    epoch: Epoch,
    next: u64,
    flight: Option<Flight>,
    last: Option<u64>,
    failed: bool,
    pub high_water: u8,
    pub acknowledged: u64,
    pub last_latency_100ns: u64,
    pub max_latency_100ns: u64,
}

impl Credit {
    pub fn new(epoch: Epoch) -> Self {
        Self {
            epoch,
            next: 0,
            flight: None,
            last: None,
            failed: false,
            high_water: 0,
            acknowledged: 0,
            last_latency_100ns: 0,
            max_latency_100ns: 0,
        }
    }

    pub fn available(&self, now: u64) -> bool {
        !self.failed
            && self.flight.is_none()
            && self
                .last
                .is_none_or(|sent| now >= sent.saturating_add(PACE))
    }

    pub fn reserve(&mut self, epoch: Epoch, sequence: u64, oldest: u64, now: u64) -> Result<()> {
        if epoch != self.epoch || sequence != self.next {
            self.failed = true;
            return Err(Error::Protocol);
        }
        if !self.available(now) {
            return Err(Error::NoCredit);
        }
        age(oldest, now)?;
        self.flight = Some(Flight {
            sequence,
            sent: now,
            deadline: now
                .saturating_add(PIPE_DEADLINE_MS * TICKS_PER_MS)
                .min(oldest.saturating_add(MAX_AGE)),
        });
        self.next = self.next.checked_add(1).ok_or(Error::Protocol)?;
        self.last = Some(now);
        self.high_water = 1;
        Ok(())
    }

    pub fn tick(&mut self, now: u64) -> Result<()> {
        if self.flight.is_some_and(|flight| now >= flight.deadline) {
            self.failed = true;
            return Err(Error::Deadline);
        }
        Ok(())
    }

    pub fn ack(&mut self, epoch: Epoch, sequence: u64, now: u64) -> Result<()> {
        self.tick(now)?;
        match self.flight {
            Some(flight)
                if !self.failed
                    && epoch == self.epoch
                    && sequence == flight.sequence
                    && now >= flight.sent =>
            {
                self.last_latency_100ns = now - flight.sent;
                self.max_latency_100ns = self.max_latency_100ns.max(self.last_latency_100ns);
                self.acknowledged += 1;
                self.flight = None;
                Ok(())
            }
            _ => {
                self.failed = true;
                Err(Error::Protocol)
            }
        }
    }

    pub fn idle(&self) -> bool {
        self.flight.is_none()
    }
    pub fn cancel(&mut self) {
        self.failed = true;
        self.flight = None;
    }
}

pub fn clock_bracket(
    frequency: i64,
    before: i64,
    after: i64,
    peer_frequency: i64,
    peer: i64,
) -> Result<()> {
    if frequency <= 0 || frequency != peer_frequency || before < 0 || peer < before || peer > after
    {
        return Err(Error::Clock);
    }
    let elapsed = i128::from(after) - i128::from(before);
    if elapsed * 1_000 > i128::from(frequency) * 20 {
        return Err(Error::Clock);
    }
    qpc_100ns(after, frequency).map_err(|_| Error::Clock)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Translation {
    Off,
    Ready,
    Degraded,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    TranslationDegraded,
    TextUnavailable,
    SnapshotStale,
    FinalSnapshotRequired,
    CleanupFailed,
    PipeClosed,
    ProtocolFailed,
    CredentialUnavailable,
    SourceFailed,
    SourceIdleTimeout,
    SourceTimeout,
    SourceTransport,
    SourceServiceFailed,
    SourceProtocol,
    SourceAudio,
    SourceCaption,
}

impl Failure {
    pub fn source_code(self) -> Option<&'static str> {
        Some(match self {
            Self::SourceIdleTimeout => "source_idle_timeout",
            Self::SourceTimeout => "source_timeout",
            Self::SourceTransport => "source_transport",
            Self::SourceServiceFailed => "source_service_failed",
            Self::SourceProtocol => "source_protocol",
            Self::SourceAudio => "source_audio",
            Self::SourceCaption => "source_caption",
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reply {
    Clock {
        attempt: u8,
        frequency: i64,
        ticks: i64,
    },
    Providers(Translation),
    AudioReleased,
    Credit(u64),
    Stopped(Outcome, Translation),
    Error(Failure),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "'de: 'a"))]
struct WireReply<'a> {
    protocol_version: u8,
    epoch: &'a str,
    sequence: u64,
    kind: &'a str,
    #[serde(default, deserialize_with = "required_value")]
    stage: Option<&'a str>,
    #[serde(default, deserialize_with = "required_value")]
    attempt: Option<u8>,
    #[serde(default, deserialize_with = "required_value")]
    frequency: Option<i64>,
    #[serde(default, deserialize_with = "required_value")]
    ticks: Option<i64>,
    #[serde(default, deserialize_with = "required_value")]
    audio_sequence: Option<u64>,
    #[serde(default, deserialize_with = "required_value")]
    translation: Option<Translation>,
    #[serde(default, deserialize_with = "required_value")]
    outcome: Option<Outcome>,
    #[serde(default, deserialize_with = "required_value")]
    code: Option<Failure>,
}

fn required_value<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

pub fn epoch_hex(epoch: Epoch) -> [u8; 32] {
    let symbols = b"0123456789abcdef";
    std::array::from_fn(|index| {
        let byte = epoch[index / 2];
        symbols[usize::from(if index % 2 == 0 { byte >> 4 } else { byte & 15 })]
    })
}

pub fn reply(line: &[u8], epoch: Epoch, sequence: u64) -> Result<Reply> {
    if line.is_empty() || line.len() > STDOUT_LINE_BYTES || line.last() != Some(&b'\n') {
        return Err(Error::Protocol);
    }
    let msg: WireReply = serde_json::from_slice(line).map_err(|_| Error::Protocol)?;
    if msg.protocol_version != 2
        || msg.epoch.as_bytes() != epoch_hex(epoch)
        || msg.sequence != sequence
    {
        return Err(Error::Protocol);
    }
    match (
        msg.kind,
        msg.stage,
        msg.attempt,
        msg.frequency,
        msg.ticks,
        msg.audio_sequence,
        msg.translation,
        msg.outcome,
        msg.code,
    ) {
        (
            "ready",
            Some("clock"),
            Some(attempt @ 1..=3),
            Some(frequency),
            Some(ticks),
            None,
            None,
            None,
            None,
        ) => Ok(Reply::Clock {
            attempt,
            frequency,
            ticks,
        }),
        ("ready", Some("providers"), None, None, None, None, Some(translation), None, None) => {
            Ok(Reply::Providers(translation))
        }
        ("ready", Some("finalizing"), None, None, None, None, None, None, None) => {
            Ok(Reply::AudioReleased)
        }
        ("credit", None, None, None, None, Some(audio), None, None, None) => {
            Ok(Reply::Credit(audio))
        }
        ("stopped", None, None, None, None, None, Some(translation), Some(outcome), None) => {
            Ok(Reply::Stopped(outcome, translation))
        }
        ("error", None, None, None, None, None, None, None, Some(code)) => Ok(Reply::Error(code)),
        _ => Err(Error::Protocol),
    }
}

pub fn read_line(
    reader: &mut impl Read,
    slot: &mut [u8; STDOUT_LINE_BYTES],
    mut partial: impl FnMut(Option<Instant>),
) -> Result<Option<usize>> {
    let mut deadline = None;
    for offset in 0..slot.len() {
        match reader.read(&mut slot[offset..offset + 1]) {
            Ok(0) if offset == 0 => return Ok(None),
            Ok(1) => {}
            Ok(_) => return Err(Error::Pipe),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(Error::Pipe),
            Err(_) => return Err(Error::Pipe),
        }
        let now = Instant::now();
        if deadline.is_some_and(|limit| now >= limit) {
            return Err(Error::Deadline);
        }
        if offset == 0 {
            deadline = Some(now + PIPE_LIMIT);
            partial(deadline);
        }
        if slot[offset] == b'\n' {
            partial(None);
            return Ok(Some(offset + 1));
        }
    }
    Err(Error::Protocol)
}
