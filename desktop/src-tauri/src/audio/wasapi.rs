use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use super::buffer::{NormalizedPool, RawPool, RawSlot, lock};
use super::clock::AudioClock;
use super::format::InputFormat;
use super::timeline::{
    Converter, NormalizedFrame, confirm_first_discontinuity, ensure_age, lifetime_100ns,
};
use super::{AudioError, AudioResult, Epoch};
use crate::contract::{MAX_INPUT_PACKET_MS, NORMALIZED_SLOTS, PCM_FRAME_MS};

#[cfg(all(windows, feature = "windows-runtime"))]
mod native;
#[cfg(all(windows, feature = "windows-runtime"))]
pub use native::{NativeCapture, NativeRun};

const RAW_BATCH_SLOTS: usize = MAX_INPUT_PACKET_MS / PCM_FRAME_MS;
pub const DISCONTINUITY: u32 = 1;
pub const SILENT: u32 = 2;
pub const TIMESTAMP_ERROR: u32 = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PacketInfo {
    pub frames: u32,
    pub position: u64,
    /// WASAPI already supplies this value in 100 ns units.
    pub qpc_100ns: u64,
    pub flags: u32,
}

impl PacketInfo {
    fn silent(self) -> bool {
        self.flags & SILENT != 0
    }
    pub(crate) fn discontinuity(self) -> bool {
        self.flags & DISCONTINUITY != 0
    }
    pub(crate) fn timestamp_error(self) -> bool {
        self.flags & TIMESTAMP_ERROR != 0
    }
}

/// Implementations lend readable bytes only until the matching release.
/// None means the driver did not lend a packet, even if it returned a success status.
pub trait PacketSource {
    fn acquire(&mut self) -> AudioResult<Option<PacketInfo>>;
    fn bytes(&self, length: usize) -> AudioResult<&[u8]>;
    fn release(&mut self, frames: u32) -> AudioResult<()>;
}

struct PacketGuard<'a, S: PacketSource> {
    source: &'a mut S,
    info: PacketInfo,
    active: bool,
}

impl<S: PacketSource> PacketGuard<'_, S> {
    fn release(mut self) -> AudioResult<()> {
        self.active = false;
        self.source
            .release(self.info.frames)
            .map_err(|_| AudioError::ReleaseFailed)
    }
}

impl<S: PacketSource> Drop for PacketGuard<'_, S> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.source.release(self.info.frames);
        }
    }
}

pub struct AcquiredBatch {
    pub(crate) info: PacketInfo,
    pub(crate) format: InputFormat,
    pub(crate) slots: [Option<RawSlot>; RAW_BATCH_SLOTS],
    epoch: Arc<EpochState>,
}

impl AcquiredBatch {
    pub fn slot_count(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    pub fn check_age(&self, clock: &mut impl AudioClock) -> AudioResult<()> {
        self.epoch.check()?;
        ensure_age(self.info.qpc_100ns, clock.now_100ns()?)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureStatus {
    Preparing,
    Active,
    Stopping,
    Stopped,
    Invalid(AudioError),
}

pub(crate) struct EpochState {
    epoch: Epoch,
    status: Mutex<CaptureStatus>,
}

impl EpochState {
    pub(crate) fn epoch(&self) -> Epoch {
        self.epoch
    }
    fn status(&self) -> CaptureStatus {
        *lock(&self.status)
    }

    pub(crate) fn check(&self) -> AudioResult<()> {
        match self.status() {
            CaptureStatus::Invalid(error) => Err(error),
            _ => Ok(()),
        }
    }

    pub(crate) fn admit<R>(
        &self,
        issue: impl FnOnce(MutexGuard<'_, CaptureStatus>) -> R,
    ) -> AudioResult<R> {
        let gate = lock(&self.status);
        match *gate {
            CaptureStatus::Invalid(error) => Err(error),
            _ => Ok(issue(gate)),
        }
    }

    pub(crate) fn invalidate(&self, error: AudioError) {
        let mut status = lock(&self.status);
        if !matches!(*status, CaptureStatus::Invalid(_)) {
            *status = CaptureStatus::Invalid(error);
        }
    }
}

#[derive(Clone, Copy)]
pub struct StartRequest {
    pub epoch: Epoch,
    pub user_started: bool,
    pub source_ready: bool,
}

impl StartRequest {
    fn check(self) -> AudioResult<()> {
        if self.user_started && self.source_ready && self.epoch != [0; 16] {
            Ok(())
        } else {
            Err(AudioError::NotReady)
        }
    }
}

struct Shared {
    epoch: Arc<EpochState>,
    output: Mutex<VecDeque<NormalizedFrame>>,
}

#[derive(Clone)]
pub struct CaptureControl {
    shared: Arc<Shared>,
}

impl CaptureControl {
    fn new(request: StartRequest) -> AudioResult<Self> {
        request.check()?;
        Ok(Self {
            shared: Arc::new(Shared {
                epoch: Arc::new(EpochState {
                    epoch: request.epoch,
                    status: Mutex::new(CaptureStatus::Active),
                }),
                output: Mutex::new(VecDeque::with_capacity(NORMALIZED_SLOTS)),
            }),
        })
    }

    pub fn status(&self) -> CaptureStatus {
        self.shared.epoch.status()
    }

    pub fn stop(&self) {
        let mut status = lock(&self.shared.epoch.status);
        if *status == CaptureStatus::Active {
            *status = CaptureStatus::Stopping;
        }
    }

    pub fn invalidate(&self, cause: AudioError) {
        self.shared.epoch.invalidate(cause);
        lock(&self.shared.output).clear();
    }

    pub fn device_notice(&self, same_epoch: Epoch, notice: DeviceNotice) {
        if same_epoch != self.shared.epoch.epoch() {
            return;
        }
        let cause = match notice {
            DeviceNotice::DefaultChanged {
                render_console: true,
                same_id: false,
            } => AudioError::DeviceChanged,
            DeviceNotice::CurrentDeviceDisabled => AudioError::DeviceInvalidated,
            DeviceNotice::CurrentFormatChanged => AudioError::FormatChanged,
            DeviceNotice::AudioServiceInterrupted => AudioError::ServiceInterrupted,
            DeviceNotice::PowerInterrupted => AudioError::PowerInterrupted,
            _ => return,
        };
        self.invalidate(cause);
    }

    fn enqueue(&self, frame: NormalizedFrame) -> AudioResult<()> {
        let mut output = lock(&self.shared.output);
        self.shared.epoch.check()?;
        if output.len() == NORMALIZED_SLOTS {
            return Err(AudioError::PoolFull);
        }
        output.push_back(frame);
        Ok(())
    }

    pub fn next_frame(&self, clock: &mut impl AudioClock) -> AudioResult<Option<NormalizedFrame>> {
        let next = lock(&self.shared.output).pop_front();
        if let Some(frame) = next.as_ref() {
            self.shared.epoch.check()?;
            if let Err(error) = clock
                .now_100ns()
                .and_then(|now| ensure_age(frame.info().oldest_input_qpc_100ns, now))
            {
                self.invalidate(error);
                return Err(error);
            }
        }
        self.shared.epoch.check()?;
        Ok(next)
    }

    pub fn output_lifetime_100ns(&self, clock: &mut impl AudioClock) -> AudioResult<Option<u64>> {
        self.shared.epoch.check()?;
        let oldest = lock(&self.shared.output)
            .front()
            .map(|frame| frame.info().oldest_input_qpc_100ns);
        let result = oldest
            .map(|oldest| {
                clock
                    .now_100ns()
                    .and_then(|now| lifetime_100ns(oldest, now))
            })
            .transpose();
        if let Err(error) = result {
            self.invalidate(error);
        }
        result
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceNotice {
    DefaultChanged { render_console: bool, same_id: bool },
    CurrentDeviceDisabled,
    CurrentFormatChanged,
    AudioServiceInterrupted,
    PowerInterrupted,
}

pub struct CaptureIngress {
    format: InputFormat,
    raw: Arc<RawPool>,
    control: CaptureControl,
    resume_after_gap: bool,
}

pub struct CaptureProcessor {
    converter: Option<Converter>,
    pending_first: Option<AcquiredBatch>,
    normalized: Arc<NormalizedPool>,
    control: CaptureControl,
    resume_after_gap: bool,
    resume_after_100ns: Option<u64>,
}

pub fn begin_capture(
    request: StartRequest,
    format: InputFormat,
) -> AudioResult<(CaptureControl, CaptureIngress, CaptureProcessor)> {
    let control = CaptureControl::new(request)?;
    let (ingress, processor) = components(&control, format, false);
    Ok((control, ingress, processor))
}

fn components(control: &CaptureControl, format: InputFormat, resume_after_gap: bool) -> (CaptureIngress, CaptureProcessor) {
    let normalized = NormalizedPool::new();
    let converter = Converter::new(
        format,
        Arc::clone(&control.shared.epoch),
        Arc::clone(&normalized),
    );
    (
        CaptureIngress {
            format,
            raw: RawPool::new(),
            control: control.clone(),
            resume_after_gap,
        },
        CaptureProcessor {
            converter: Some(converter),
            pending_first: None,
            normalized,
            control: control.clone(),
            resume_after_gap,
            resume_after_100ns: None,
        },
    )
}

impl CaptureIngress {
    pub fn raw_slots_in_use(&self) -> usize {
        self.raw.occupied()
    }

    pub fn read(&self, source: &mut impl PacketSource) -> AudioResult<Option<AcquiredBatch>> {
        if self.control.status() != CaptureStatus::Active {
            return Ok(None);
        }
        let result = self.read_active(source);
        match result {
            Err(error) => {
                self.control.invalidate(error);
                Err(error)
            }
            Ok(batch) if self.control.status() == CaptureStatus::Active => Ok(batch),
            Ok(_) => Ok(None),
        }
    }

    fn read_active(&self, source: &mut impl PacketSource) -> AudioResult<Option<AcquiredBatch>> {
        let Some(info) = source.acquire()? else {
            return Ok(None);
        };
        let packet = PacketGuard {
            source,
            info,
            active: true,
        };
        let result = if self.control.status() == CaptureStatus::Active {
            self.copy_packet(&packet)
        } else {
            Ok(None)
        };
        packet.release()?;
        result
    }

    fn copy_packet(
        &self,
        packet: &PacketGuard<'_, impl PacketSource>,
    ) -> AudioResult<Option<AcquiredBatch>> {
        let info = packet.info;
        if info.flags & !(DISCONTINUITY | SILENT | TIMESTAMP_ERROR) != 0 {
            return Err(AudioError::Timestamp);
        }
        if info.timestamp_error() {
            if !self.resume_after_gap { return Err(AudioError::Timestamp); }
            // The driver invalidated the timestamp. Carry the boundary only.
            return Ok(Some(AcquiredBatch {
                info,
                format: self.format,
                slots: std::array::from_fn(|_| None),
                epoch: Arc::clone(&self.control.shared.epoch),
            }));
        }
        if info.frames == 0 {
            return Ok(None);
        }
        let frames = info.frames as usize;
        if frames > self.format.rate() * MAX_INPUT_PACKET_MS / 1000 {
            return Err(AudioError::PacketTooLarge);
        }
        let slot_frames = self.format.slot_frames();
        let mut slots = self
            .raw
            .reserve::<RAW_BATCH_SLOTS>(frames.div_ceil(slot_frames))?;
        let block = self.format.block_align();
        let size = frames * block;
        if info.silent() {
            for (index, slot) in slots.iter_mut().flatten().enumerate() {
                slot.silence((size - index * slot_frames * block).min(slot_frames * block));
            }
        } else {
            let bytes = packet.source.bytes(size)?;
            if bytes.len() != size {
                return Err(AudioError::Truncated);
            }
            for (slot, chunk) in slots
                .iter_mut()
                .flatten()
                .zip(bytes.chunks(slot_frames * block))
            {
                slot.write(chunk)?;
            }
        }
        Ok(Some(AcquiredBatch {
            info,
            format: self.format,
            slots,
            epoch: Arc::clone(&self.control.shared.epoch),
        }))
    }
}

impl CaptureProcessor {
    pub fn normalized_slots_in_use(&self) -> usize {
        self.normalized.occupied()
    }

    pub fn process(
        &mut self,
        mut batch: AcquiredBatch,
        clock: &mut impl AudioClock,
    ) -> AudioResult<()> {
        if !Arc::ptr_eq(&batch.epoch, &self.control.shared.epoch) {
            return Err(AudioError::EpochClosed);
        }
        let control = self.control.clone();
        let result = (|| {
            control.shared.epoch.check()?;
            let converter = self.converter.as_mut().ok_or(AudioError::EpochClosed)?;
            let mut publish = |frame| control.enqueue(frame);
            let now = clock.now_100ns()?;
            if self.resume_after_gap && (batch.info.timestamp_error()
                || ensure_age(batch.info.qpc_100ns, now).is_err())
            {
                self.pending_first = None;
                Self::restart(converter, &mut self.resume_after_100ns);
                return Ok(());
            }
            if self.resume_after_100ns.is_some_and(|cutoff| batch.info.qpc_100ns <= cutoff) {
                return Ok(());
            }
            if let Some(mut previous) = self.pending_first.take() {
                if previous.format != batch.format {
                    return Err(AudioError::FormatChanged);
                }
                let continuity = confirm_first_discontinuity(
                    previous.info,
                    batch.info,
                    batch.format.rate(),
                    now,
                );
                if self.resume_after_gap && matches!(continuity, Err(AudioError::Discontinuity | AudioError::Timestamp | AudioError::Expired)) {
                    self.pending_first = Some(batch);
                    return Ok(());
                }
                continuity?;
                let anchor = converter.accept_batch(&previous, now)?;
                converter.ingest(&mut previous, anchor, clock, &mut publish)?;
            } else if !converter.has_anchor() && (batch.info.discontinuity() || self.resume_after_gap) {
                batch.check_age(clock)?;
                self.pending_first = Some(batch);
                return Ok(());
            }
            match converter.accept_batch(&batch, now) {
                Ok(anchor) => converter.ingest(&mut batch, anchor, clock, &mut publish),
                Err(AudioError::Discontinuity | AudioError::Timestamp | AudioError::Drift) if self.resume_after_gap => {
                    // Release unfinished PCM and confirm the new anchor with
                    // a second packet before resuming the existing stream.
                    Self::restart(converter, &mut self.resume_after_100ns);
                    if self.resume_after_100ns.is_none_or(|cutoff| batch.info.qpc_100ns > cutoff) {
                        self.pending_first = Some(batch);
                    }
                    Ok(())
                }
                Err(error) => Err(error),
            }
        })();
        if let Err(error) = result {
            self.control.invalidate(error);
            self.discard();
        }
        result
    }

    fn restart(converter: &mut Converter, cutoff: &mut Option<u64>) {
        *cutoff = (*cutoff).max(converter.last_input_100ns());
        converter.restart_window();
    }

    pub fn finish(&mut self, clock: &mut impl AudioClock) -> AudioResult<()> {
        let mut converter = self.converter.take().ok_or(AudioError::EpochClosed)?;
        let unconfirmed = self.pending_first.take();
        if self.control.status() != CaptureStatus::Stopping {
            return self
                .control
                .shared
                .epoch
                .check()
                .and(Err(AudioError::EpochClosed));
        }
        if unconfirmed.is_some() {
            if !self.resume_after_gap {
                self.control.invalidate(AudioError::Discontinuity);
                return Err(AudioError::Discontinuity);
            }
            drop(unconfirmed);
        }
        let result = converter.finish(clock, &mut |frame| self.control.enqueue(frame));
        drop(converter);
        match result {
            Ok(()) => {
                let mut state = lock(&self.control.shared.epoch.status);
                if *state == CaptureStatus::Stopping {
                    *state = CaptureStatus::Stopped;
                }
                match *state {
                    CaptureStatus::Invalid(error) => Err(error),
                    _ => Ok(()),
                }
            }
            Err(error) => {
                self.control.invalidate(error);
                Err(error)
            }
        }
    }

    pub fn discard(&mut self) {
        self.pending_first = None;
        self.converter = None;
        lock(&self.control.shared.output).clear();
    }

    pub fn idle_lifetime_100ns(&mut self, clock: &mut impl AudioClock) -> AudioResult<Option<u64>> {
        let result = (|| {
            let queued = self.control.output_lifetime_100ns(clock)?;
            let oldest = self
                .converter
                .as_ref()
                .map(Converter::oldest_live_100ns)
                .transpose()?
                .flatten()
                .into_iter()
                .chain(
                    self.pending_first
                        .as_ref()
                        .map(|batch| batch.info.qpc_100ns),
                )
                .min();
            let working = oldest
                .map(|oldest| {
                    clock
                        .now_100ns()
                        .and_then(|now| lifetime_100ns(oldest, now))
                })
                .transpose();
            let working = match working {
                Err(AudioError::Expired) if self.resume_after_gap && self.control.status() == CaptureStatus::Active => {
                    self.pending_first = None;
                    if let Some(converter) = self.converter.as_mut() {
                        Self::restart(converter, &mut self.resume_after_100ns);
                    }
                    None
                }
                result => result?,
            };
            Ok(queued.into_iter().chain(working).min())
        })();
        if let Err(error) = result {
            self.control.invalidate(error);
            self.discard();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::format::SampleKind;

    struct SilentPacket(Option<PacketInfo>);

    impl PacketSource for SilentPacket {
        fn acquire(&mut self) -> AudioResult<Option<PacketInfo>> { Ok(self.0.take()) }
        fn bytes(&self, _: usize) -> AudioResult<&[u8]> { panic!("silent packet has no audio bytes") }
        fn release(&mut self, _: u32) -> AudioResult<()> { Ok(()) }
    }

    #[test]
    fn live_gap_discards_partial_pcm_and_continues_after_two_fresh_anchors() {
        let format = InputFormat::new(48_000, 1, SampleKind::Pcm16, 0, 2).unwrap();
        let (control, ingress, mut processor) = begin_capture(StartRequest {
            epoch: [3; 16], user_started: true, source_ready: true,
        }, format).unwrap();
        processor.resume_after_gap = true;
        let mut delivered = 0;
        for (position, qpc, flags) in [
            (0, 1_000_000, SILENT),
            (960, 1_200_000, SILENT),
            (5_760, 2_200_000, SILENT | DISCONTINUITY),
            (6_720, 2_400_000, SILENT),
        ] {
            let mut source = SilentPacket(Some(PacketInfo { frames: 960, position, qpc_100ns: qpc, flags }));
            let mut clock = || Ok(qpc + 200_000);
            processor.process(ingress.read(&mut source).unwrap().unwrap(), &mut clock).unwrap();
            if position == 5_760 { assert_eq!(ingress.raw_slots_in_use(), 1); }
            while let Some(frame) = control.next_frame(&mut clock).unwrap() {
                assert_eq!(frame.info().sequence, delivered);
                assert_eq!(frame.info().first_output_index, delivered * 320);
                assert_eq!(frame.info().first_sample_qpc_100ns, if delivered == 0 { 1_000_000 } else { 2_200_000 });
                delivered += 1;
            }
        }
        assert_eq!(delivered, 2);
        assert_eq!(control.status(), CaptureStatus::Active);
        assert_eq!(ingress.raw_slots_in_use(), 0);
    }

    #[test]
    fn native_startup_discards_invalid_driver_times_and_reanchors_after_an_unflagged_jump() {
        let format = InputFormat::new(48_000, 1, SampleKind::Pcm16, 0, 2).unwrap();
        let control = CaptureControl::new(StartRequest {
            epoch: [4; 16], user_started: true, source_ready: true,
        }).unwrap();
        let (ingress, mut processor) = components(&control, format, true);
        let mut delivered = Vec::new();
        for (position, qpc, now, flags) in [
            (0, 0, 1_000_000, TIMESTAMP_ERROR),
            (960, 2_000_000, 1_200_000, SILENT),
            (1_920, 1_400_000, 1_600_000, SILENT),
            (2_880, 1_600_000, 1_800_000, SILENT),
            (3_840, 2_400_000, 2_600_000, SILENT),
            (4_800, 2_600_000, 2_800_000, SILENT),
            (5_760, 2_450_000, 2_900_000, SILENT),
            (6_720, 3_100_000, 3_300_000, SILENT),
            (7_680, 3_300_000, 3_500_000, SILENT),
        ] {
            let mut source = SilentPacket(Some(PacketInfo { frames: 960, position, qpc_100ns: qpc, flags }));
            let mut clock = || Ok(now);
            let batch = ingress.read(&mut source).unwrap().unwrap();
            if flags == TIMESTAMP_ERROR { assert_eq!(batch.slot_count(), 0); }
            processor.process(batch, &mut clock).unwrap();
            while let Some(frame) = control.next_frame(&mut clock).unwrap() { delivered.push(frame.info()); }
        }
        assert_eq!(delivered.iter().map(|frame| (frame.sequence, frame.first_output_index, frame.first_sample_qpc_100ns)).collect::<Vec<_>>(),
            [(0, 0, 1_400_000), (1, 320, 2_400_000), (2, 640, 3_100_000)]);
        assert_eq!(control.status(), CaptureStatus::Active);
    }
}
