use std::f64::consts::PI;
use std::sync::Arc;

use super::buffer::{NormalizedPool, NormalizedSlot};
use super::clock::AudioClock;
use super::format::{InputFormat, pcm16};
use super::wasapi::{AcquiredBatch, EpochState, PacketInfo};
use super::{AudioError, AudioResult, Epoch};
use crate::contract::{
    MAX_AUDIO_AGE_MS, OUTPUT_HZ, PCM_FRAME_SAMPLES, QPC_UNITS_PER_SECOND, RESAMPLER_BYTES,
};

const TAPS: usize = 512;
const BEFORE: u64 = 255;
const AFTER: u64 = 256;
const PHASES: usize = 32;
const HISTORY: usize = 2048;
const DRIFT_ANCHORS: usize = 104;
const TOLERANCE_100NS: u64 = 20_000;
const AGE_100NS: u64 = MAX_AUDIO_AGE_MS * 10_000;
const TIMEBASE: u128 = QPC_UNITS_PER_SECOND as u128;
const WORKSPACE_BYTES: usize = std::mem::size_of::<Converter>()
    + HISTORY * (std::mem::size_of::<f32>() + std::mem::size_of::<u128>())
    + TAPS * (PHASES + 1) * std::mem::size_of::<f32>();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameInfo {
    pub epoch: Epoch,
    pub sequence: u64,
    pub first_output_index: u64,
    pub first_sample_qpc_100ns: u64,
    pub oldest_input_qpc_100ns: u64,
    pub samples: u16,
    pub short_tail: bool,
}

pub struct NormalizedFrame {
    info: FrameInfo,
    slot: NormalizedSlot,
    epoch: Arc<EpochState>,
}

impl NormalizedFrame {
    pub fn info(&self) -> FrameInfo {
        self.info
    }

    /// The callback uses the loan synchronously. An invalidated epoch must
    /// never start a new read. Its existing borrowers still own their loans.
    pub fn with_pcm<R>(
        &self,
        clock: &mut impl AudioClock,
        use_pcm: impl FnOnce(&[u8]) -> R,
    ) -> AudioResult<R> {
        if let Err(error) = clock
            .now_100ns()
            .and_then(|now| ensure_age(self.info.oldest_input_qpc_100ns, now))
        {
            self.epoch.invalidate(error);
            return Err(error);
        }
        self.epoch.admit(|admission| {
            self.slot.read(|buffer| {
                drop(admission);
                use_pcm(buffer)
            })
        })
    }
}

pub(crate) fn ensure_age(oldest: u64, now: u64) -> AudioResult<()> {
    if oldest > now.saturating_add(TOLERANCE_100NS) {
        Err(AudioError::Timestamp)
    } else if now.saturating_sub(oldest) >= AGE_100NS {
        Err(AudioError::Expired)
    } else {
        Ok(())
    }
}

pub(crate) fn lifetime_100ns(oldest: u64, now: u64) -> AudioResult<u64> {
    ensure_age(oldest, now)?;
    Ok(oldest.saturating_add(AGE_100NS).saturating_sub(now))
}

#[derive(Clone, Copy, Default)]
pub(super) struct Anchor {
    index: u64,
    qpc: u64,
}

struct Anchors {
    previous: Anchor,
    expected_position: u64,
    next_index: u64,
    drift: [Anchor; DRIFT_ANCHORS],
    cursor: usize,
    count: usize,
}

impl Anchors {
    fn new() -> Self {
        Self {
            previous: Anchor::default(),
            expected_position: 0,
            next_index: 0,
            drift: [Anchor::default(); DRIFT_ANCHORS],
            cursor: 0,
            count: 0,
        }
    }

    fn accept(&mut self, packet: PacketInfo, rate: usize, now: u64) -> AudioResult<Anchor> {
        if packet.timestamp_error() {
            return Err(AudioError::Timestamp);
        }
        ensure_age(packet.qpc_100ns, now)?;
        let first = self.next_index == 0;
        // Some loopback drivers round a device position by one sample and set
        // DISCONTINUITY even though QPC confirms uninterrupted delivery.
        if !first && packet.position.abs_diff(self.expected_position) > 1 {
            return Err(AudioError::Discontinuity);
        }
        let anchor = Anchor {
            index: self.next_index,
            qpc: packet.qpc_100ns,
        };
        if !first {
            let error = if packet.discontinuity() { AudioError::Discontinuity } else { AudioError::Timestamp };
            check_delta(self.previous, anchor, rate, 0, error)?;
        }
        // Store one observed anchor per 10 ms bucket. Interpolate solely for
        // the drift comparison at the exact one-second cut. Signal and oldest
        // input timestamps always use their actual packet anchors.
        if anchor.index >= rate as u64 {
            let cut = anchor.index - rate as u64;
            let mut right = anchor;
            let left = (0..self.count)
                .find_map(|back| {
                    let sample =
                        self.drift[(self.cursor + DRIFT_ANCHORS - 1 - back) % DRIFT_ANCHORS];
                    if sample.index <= cut {
                        Some(sample)
                    } else {
                        right = sample;
                        None
                    }
                })
                .ok_or(AudioError::Timestamp)?;
            let elapsed = u128::from(right.qpc - left.qpc) * u128::from(cut - left.index);
            let qpc = left.qpc + (elapsed / u128::from(right.index - left.index)) as u64;
            check_delta(
                Anchor { index: cut, qpc },
                anchor,
                rate,
                500,
                AudioError::Drift,
            )?;
        }
        let bucket_width = (rate / 100) as u64;
        let previous_bucket = self.previous.index / bucket_width;
        if first || anchor.index / bucket_width != previous_bucket {
            self.drift[self.cursor] = anchor;
            self.cursor = (self.cursor + 1) % DRIFT_ANCHORS;
            self.count = (self.count + 1).min(DRIFT_ANCHORS);
        }
        self.expected_position = packet
            .position
            .checked_add(u64::from(packet.frames))
            .ok_or(AudioError::Timestamp)?;
        self.next_index = self.next_index.checked_add(u64::from(packet.frames)).ok_or(AudioError::Timestamp)?;
        self.previous = anchor;
        Ok(anchor)
    }
}

fn check_delta(a: Anchor, b: Anchor, rate: usize, ppm: u128, error: AudioError) -> AudioResult<()> {
    let observed = b
        .qpc
        .checked_sub(a.qpc)
        .filter(|delta| *delta > 0)
        .ok_or(error)?;
    let expected_scaled = u128::from(b.index - a.index) * TIMEBASE;
    let error_scaled = (u128::from(observed) * rate as u128).abs_diff(expected_scaled);
    let allowed = u128::from(TOLERANCE_100NS) * rate as u128 + expected_scaled * ppm / 1_000_000;
    if error_scaled > allowed {
        Err(error)
    } else {
        Ok(())
    }
}

pub(crate) fn confirm_first_discontinuity(
    first: PacketInfo,
    next: PacketInfo,
    rate: usize,
    now: u64,
) -> AudioResult<()> {
    let frames = u64::from(first.frames);
    if first.position.checked_add(frames).is_none_or(|expected| expected.abs_diff(next.position) > 1) {
        return Err(AudioError::Discontinuity);
    }
    ensure_age(first.qpc_100ns, now)?;
    ensure_age(next.qpc_100ns, now)?;
    check_delta(
        Anchor {
            index: 0,
            qpc: first.qpc_100ns,
        },
        Anchor {
            index: frames,
            qpc: next.qpc_100ns,
        },
        rate,
        0,
        if next.discontinuity() { AudioError::Discontinuity } else { AudioError::Timestamp },
    )
}

struct Filter {
    coeffs: Box<[[f32; TAPS]]>,
}

impl Filter {
    fn new(rate: usize) -> Self {
        let mut coeffs = vec![[0.0; TAPS]; PHASES + 1].into_boxed_slice();
        let cutoff = 7200.0 / rate as f64;
        for (phase, row) in coeffs.iter_mut().enumerate() {
            let fractional = phase as f64 / PHASES as f64;
            let weight = |tap: usize| {
                let window_phase = 2.0 * PI * tap as f64 / (TAPS - 1) as f64;
                let window = 0.42 - 0.5 * window_phase.cos() + 0.08 * (2.0 * window_phase).cos();
                let x = 2.0 * cutoff * (tap as f64 - BEFORE as f64 - fractional);
                let sinc = if x == 0.0 {
                    1.0
                } else {
                    (PI * x).sin() / (PI * x)
                };
                window * 2.0 * cutoff * sinc
            };
            let gain: f64 = (0..TAPS).map(weight).sum();
            for (tap, value) in row.iter_mut().enumerate() {
                *value = (weight(tap) / gain) as f32;
            }
        }
        Self { coeffs }
    }

    fn apply(&self, remainder: u64, sample: impl Fn(usize) -> f32) -> f64 {
        let phase_numerator = remainder as usize * PHASES;
        let row = phase_numerator / OUTPUT_HZ;
        let fraction = (phase_numerator % OUTPUT_HZ) as f64 / OUTPUT_HZ as f64;
        let low = &self.coeffs[row];
        let high = &self.coeffs[row + 1];
        low.iter()
            .zip(high)
            .enumerate()
            .map(|(tap, (&a, &b))| {
                let a = f64::from(a);
                f64::from(sample(tap)) * (a + fraction * (f64::from(b) - a))
            })
            .sum()
    }
}

// Monotone deque of indices into the already-budgeted time ring. Packet
// anchor jitter may make later positions earlier in QPC time.
struct WindowMinimum {
    indices: [u16; TAPS],
    head: usize,
    len: usize,
}

impl WindowMinimum {
    fn new() -> Self {
        Self {
            indices: [0; TAPS],
            head: 0,
            len: 0,
        }
    }

    fn push(&mut self, index: usize, times: &[u128]) {
        while self.len != 0 {
            let back = (self.head + self.len - 1) % TAPS;
            if times[usize::from(self.indices[back])] < times[index] {
                break;
            }
            self.len -= 1;
        }
        // The PCM insertion guard limits the entire live window to TAPS.
        debug_assert!(self.len < TAPS, "fir_window_minimum_capacity");
        self.indices[(self.head + self.len) % TAPS] = index as u16;
        self.len += 1;
    }

    fn first(&self) -> Option<usize> {
        (self.len != 0).then(|| usize::from(self.indices[self.head]))
    }

    fn evict(&mut self, index: usize) {
        if self.first() == Some(index) {
            self.head = (self.head + 1) % TAPS;
            self.len -= 1;
        }
    }
}

pub(crate) struct Converter {
    format: InputFormat,
    epoch: Arc<EpochState>,
    pool: Arc<NormalizedPool>,
    anchors: Anchors,
    filter: Filter,
    ring: Box<[f32]>,
    time_numerator: Box<[u128]>,
    window_minimum: WindowMinimum,
    first: u64,
    end: u64,
    output_index: u64,
    sequence: u64,
    assembling: Option<(FrameInfo, NormalizedSlot)>,
}

const _: () = assert!(WORKSPACE_BYTES <= RESAMPLER_BYTES);
const _: () = assert!(TAPS * 1_000 <= crate::contract::INPUT_RATES_HZ[0] * 40);
const _: () = assert!(HISTORY <= u16::MAX as usize + 1);

impl Converter {
    pub(crate) fn has_anchor(&self) -> bool {
        self.anchors.next_index != 0
    }

    pub(crate) fn last_input_100ns(&self) -> Option<u64> {
        self.has_anchor().then(|| {
            let anchor = self.anchors.previous;
            let elapsed = u128::from(self.anchors.next_index - anchor.index - 1) * TIMEBASE;
            anchor.qpc.saturating_add((elapsed / self.format.rate() as u128) as u64)
        })
    }

    pub(crate) fn restart_window(&mut self) {
        for index in self.first..self.end {
            self.wipe_sample(index as usize % HISTORY);
        }
        self.assembling = None;
        self.anchors = Anchors::new();
        self.first = 0;
        self.end = 0;
        self.output_index = 0;
    }

    pub(crate) fn new(
        format: InputFormat,
        epoch: Arc<EpochState>,
        pool: Arc<NormalizedPool>,
    ) -> Self {
        Self {
            format,
            epoch,
            pool,
            anchors: Anchors::new(),
            filter: Filter::new(format.rate()),
            ring: vec![0.0; HISTORY].into_boxed_slice(),
            time_numerator: vec![0; HISTORY].into_boxed_slice(),
            window_minimum: WindowMinimum::new(),
            first: 0,
            end: 0,
            output_index: 0,
            sequence: 0,
            assembling: None,
        }
    }

    pub(super) fn accept_batch(&mut self, batch: &AcquiredBatch, now: u64) -> AudioResult<Anchor> {
        self.epoch.check()?;
        if batch.format != self.format {
            return Err(AudioError::FormatChanged);
        }
        self.anchors.accept(batch.info, self.format.rate(), now)
    }

    pub(super) fn ingest(
        &mut self,
        batch: &mut AcquiredBatch,
        anchor: Anchor,
        clock: &mut impl AudioClock,
        emit: &mut impl FnMut(NormalizedFrame) -> AudioResult<()>,
    ) -> AudioResult<()> {
        self.epoch.check()?;
        let rate = self.format.rate() as u128;
        for slot in batch.slots.iter_mut().filter_map(Option::take) {
            slot.read(|part| {
                self.epoch.check()?;
                let mono = self.format;
                for frame in part.chunks_exact(mono.block_align()) {
                    if self.end - self.first >= TAPS as u64 {
                        return Err(AudioError::PoolFull);
                    }
                    let elapsed = u128::from(self.end - anchor.index) * TIMEBASE;
                    let index = self.end as usize % HISTORY;
                    self.ring[index] = mono.mix(frame);
                    self.time_numerator[index] = u128::from(anchor.qpc) * rate + elapsed;
                    self.window_minimum.push(index, &self.time_numerator);
                    self.end += 1;
                    self.produce(false, clock, emit)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    pub(crate) fn finish(
        &mut self,
        clock: &mut impl AudioClock,
        emit: &mut impl FnMut(NormalizedFrame) -> AudioResult<()>,
    ) -> AudioResult<()> {
        self.epoch.check()?;
        self.produce(true, clock, emit)?;
        if let Some((mut info, slot)) = self.assembling.take() {
            info.short_tail = true;
            self.emit(info, slot, clock, emit)?;
        }
        Ok(())
    }

    fn window_oldest_100ns(&self) -> AudioResult<Option<u64>> {
        self.window_minimum
            .first()
            .map(|index| {
                u64::try_from(self.time_numerator[index] / self.format.rate() as u128)
                    .map_err(|_| AudioError::Timestamp)
            })
            .transpose()
    }

    pub(crate) fn oldest_live_100ns(&self) -> AudioResult<Option<u64>> {
        let history = self.window_oldest_100ns()?;
        let assembling = self
            .assembling
            .as_ref()
            .map(|(info, _)| info.oldest_input_qpc_100ns);
        Ok(history.into_iter().chain(assembling).min())
    }

    fn position(&self) -> AudioResult<(u64, u64)> {
        let numerator = u128::from(self.output_index) * self.format.rate() as u128;
        let center =
            u64::try_from(numerator / OUTPUT_HZ as u128).map_err(|_| AudioError::Timestamp)?;
        Ok((center, (numerator % OUTPUT_HZ as u128) as u64))
    }

    fn produce(
        &mut self,
        flush: bool,
        clock: &mut impl AudioClock,
        emit: &mut impl FnMut(NormalizedFrame) -> AudioResult<()>,
    ) -> AudioResult<()> {
        loop {
            let (center, remainder) = self.position()?;
            if center >= self.end || (!flush && center.saturating_add(AFTER) >= self.end) {
                return Ok(());
            }
            self.epoch.check()?;
            // Streaming appends one input at a time, so the newly ready
            // output sees exactly its right edge. A Stop tail sees only
            // captured input up to end; synthetic zeroes never enter the deque.
            debug_assert!(
                flush || center + AFTER + 1 == self.end,
                "fir_window_right_edge"
            );
            debug_assert!(
                self.first == center.saturating_sub(BEFORE),
                "fir_window_left_edge"
            );
            let oldest_time = self.window_oldest_100ns()?.ok_or(AudioError::Timestamp)?;
            let value = self.filter.apply(remainder, |tap| {
                let index = i128::from(center) + tap as i128 - i128::from(BEFORE);
                if index < 0 || index >= i128::from(self.end) {
                    return 0.0;
                }
                debug_assert!(index >= i128::from(self.first), "fir_live_history");
                self.ring[index as usize % HISTORY]
            });
            if self.assembling.is_none() {
                let center_time = self.time_numerator[center as usize % HISTORY];
                let signal_time = (center_time * OUTPUT_HZ as u128
                    + u128::from(remainder) * TIMEBASE)
                    / (self.format.rate() as u128 * OUTPUT_HZ as u128);
                let info = FrameInfo {
                    epoch: self.epoch.epoch(),
                    sequence: self.sequence,
                    first_output_index: self.sequence.checked_mul(PCM_FRAME_SAMPLES as u64)
                        .ok_or(AudioError::Timestamp)?,
                    first_sample_qpc_100ns: u64::try_from(signal_time)
                        .map_err(|_| AudioError::Timestamp)?,
                    oldest_input_qpc_100ns: oldest_time,
                    samples: 0,
                    short_tail: false,
                };
                ensure_age(info.oldest_input_qpc_100ns, clock.now_100ns()?)?;
                let [slot] = self.pool.reserve::<1>(1)?;
                self.assembling = Some((info, slot.ok_or(AudioError::PoolFull)?));
            }
            let (info, slot) = self.assembling.as_mut().ok_or(AudioError::Downstream)?;
            if oldest_time < info.oldest_input_qpc_100ns {
                ensure_age(oldest_time, clock.now_100ns()?)?;
                info.oldest_input_qpc_100ns = oldest_time;
            }
            slot.write(&pcm16(value).to_le_bytes())?;
            info.samples += 1;
            self.output_index = self
                .output_index
                .checked_add(1)
                .ok_or(AudioError::Timestamp)?;
            if usize::from(info.samples) == PCM_FRAME_SAMPLES {
                let (info, slot) = self.assembling.take().ok_or(AudioError::Downstream)?;
                self.emit(info, slot, clock, emit)?;
            }
            let (next, _) = self.position()?;
            let retain_from = next.saturating_sub(BEFORE).min(self.end);
            while self.first < retain_from {
                self.wipe_sample(self.first as usize % HISTORY);
                self.first += 1;
            }
        }
    }

    fn emit(
        &mut self,
        info: FrameInfo,
        slot: NormalizedSlot,
        clock: &mut impl AudioClock,
        emit: &mut impl FnMut(NormalizedFrame) -> AudioResult<()>,
    ) -> AudioResult<()> {
        self.epoch.check()?;
        ensure_age(info.oldest_input_qpc_100ns, clock.now_100ns()?)?;
        self.sequence = self.sequence.checked_add(1).ok_or(AudioError::Timestamp)?;
        emit(NormalizedFrame {
            info,
            slot,
            epoch: Arc::clone(&self.epoch),
        })
    }

    fn wipe_sample(&mut self, index: usize) {
        self.window_minimum.evict(index);
        unsafe { std::ptr::write_volatile(&mut self.ring[index], 0.0) };
        self.time_numerator[index] = 0;
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        for index in self.first..self.end {
            self.wipe_sample(index as usize % HISTORY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_filter_grid_covers_every_table_phase_and_midpoint() {
        println!("conversion_workspace_bytes={WORKSPACE_BYTES}");
        for rate in [44_100, 48_000, 96_000] {
            let filter = Filter::new(rate);
            let mut dc = 0.0_f64;
            let mut min_stop = f64::INFINITY;
            let mut max_pass = 0.0_f64;
            for hz in (0..=rate / 2).step_by(100).chain([rate / 2]) {
                if hz > 6400 && hz < 8000 {
                    continue;
                }
                let mut re = [0_f32; TAPS];
                let mut im = [0_f32; TAPS];
                for tap in 0..TAPS {
                    let theta = 2.0 * PI * hz as f64 * tap as f64 / rate as f64;
                    re[tap] = theta.cos() as f32;
                    im[tap] = theta.sin() as f32;
                }
                for phase in 0..=PHASES * 2 {
                    let rem = (phase * OUTPUT_HZ / (PHASES * 2)) as u64;
                    // Phase 32/32 aliases the next center at runtime. Evaluate
                    // its actual stored table rather than out-of-range phase arithmetic.
                    let from_table = |v: &[f32; TAPS]| {
                        filter.coeffs[PHASES]
                            .iter()
                            .zip(v)
                            .map(|(&w, &x)| f64::from(w) * f64::from(x))
                            .sum::<f64>()
                    };
                    let (x, y) = if rem == OUTPUT_HZ as u64 {
                        (from_table(&re), from_table(&im))
                    } else {
                        (filter.apply(rem, |i| re[i]), filter.apply(rem, |i| im[i]))
                    };
                    let magnitude = x.hypot(y);
                    let db = 20.0 * magnitude.log10();
                    if hz == 0 {
                        dc = dc.max((1.0 - magnitude).abs());
                    }
                    if hz <= 6400 {
                        max_pass = max_pass.max(db.abs());
                    } else {
                        min_stop = min_stop.min(-db);
                    }
                }
            }
            assert!(dc <= 1e-6, "fir-dc-{rate}-{dc:.8}");
            assert!(max_pass <= 0.25, "fir-pass-{rate}-{max_pass:.5}");
            assert!(min_stop >= 48.0, "fir-stop-{rate}-{min_stop:.5}");
            println!(
                "fir {rate}Hz phases=65 dc_error={dc:.8} pass_error_db={max_pass:.5} stop_rejection_db={min_stop:.5}"
            );
        }
    }
}
