use super::{AudioError, AudioResult};
use crate::contract::{INPUT_CHANNEL_COUNTS, INPUT_RATES_HZ};

const FRONT: u32 = 0x7;
const LFE: u32 = 0x8;
const SURROUND: u32 = 0x10 | 0x20 | 0x100 | 0x200 | 0x400;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SampleKind {
    Pcm16,
    Float32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputFormat {
    rate: usize,
    channels: usize,
    kind: SampleKind,
    channel_mask: u32,
    block_align: usize,
}

impl InputFormat {
    pub fn new(
        rate: usize,
        channels: usize,
        kind: SampleKind,
        channel_mask: u32,
        block_align: usize,
    ) -> AudioResult<Self> {
        let sample_bytes = match kind {
            SampleKind::Pcm16 => 2,
            SampleKind::Float32 => 4,
        };
        if !INPUT_RATES_HZ.contains(&rate)
            || !INPUT_CHANNEL_COUNTS.contains(&channels)
            || block_align != channels * sample_bytes
            || (channel_mask == 0 && channels > 2)
            || (channel_mask != 0
                && (channel_mask.count_ones() as usize != channels
                    || channel_mask & !(FRONT | LFE | SURROUND) != 0
                    || channel_mask == LFE))
        {
            return Err(AudioError::UnsupportedFormat);
        }
        Ok(Self {
            rate,
            channels,
            kind,
            channel_mask,
            block_align,
        })
    }

    pub fn rate(self) -> usize {
        self.rate
    }
    pub fn block_align(self) -> usize {
        self.block_align
    }
    pub fn slot_frames(self) -> usize {
        self.rate / 50
    }

    pub fn mix_frame(self, frame: &[u8]) -> AudioResult<f32> {
        if frame.len() != self.block_align {
            return Err(AudioError::Truncated);
        }
        Ok(self.mix(frame))
    }

    pub(crate) fn mix(self, frame: &[u8]) -> f32 {
        let width = self.block_align / self.channels;
        let mut positions = self.channel_mask;
        let mut sum = 0.0_f64;
        let mut weight_sum = 0.0_f64;
        for sample in frame.chunks_exact(width) {
            let value = match self.kind {
                SampleKind::Pcm16 => {
                    f64::from(i16::from_le_bytes([sample[0], sample[1]])) / 32768.0
                }
                SampleKind::Float32 => f64::from(f32::from_le_bytes([
                    sample[0], sample[1], sample[2], sample[3],
                ])),
            };
            let weight = if self.channels <= 2 {
                1.0
            } else {
                let position = 1 << positions.trailing_zeros();
                positions &= positions - 1;
                if position & FRONT != 0 {
                    1.0
                } else if position == LFE {
                    0.0
                } else {
                    0.5
                }
            };
            if value.is_finite() {
                sum += value * weight;
            }
            weight_sum += weight;
        }
        (sum / weight_sum) as f32
    }
}

pub fn pcm16(value: f64) -> i16 {
    if !value.is_finite() {
        return 0;
    }
    (value * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}
