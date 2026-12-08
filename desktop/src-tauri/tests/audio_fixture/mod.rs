#![allow(dead_code)]
use std::cell::Cell;
use std::thread::{self, ThreadId};

use matinier_desktop::audio::format::{InputFormat, SampleKind};
use matinier_desktop::audio::wasapi::{CaptureControl, PacketInfo, PacketSource, StartRequest};
use matinier_desktop::audio::{AudioError, AudioResult};

pub const START_QPC: u64 = 10_000_000;

pub fn origin_at(frame: usize, rate: usize) -> u64 {
    START_QPC + (frame as u64 * 10_000_000 / rate as u64)
}

pub fn input(rate: usize) -> InputFormat {
    InputFormat::new(rate, 1, SampleKind::Float32, 0, 4).expect("fixture-format")
}

pub fn start(epoch: u8) -> StartRequest {
    StartRequest {
        epoch: [epoch; 16],
        user_started: true,
        source_ready: true,
    }
}

pub struct Packet {
    pub info: Option<PacketInfo>,
    pub data: Vec<u8>,
    pub calls: usize,
    pub reads: Cell<usize>,
    pub released: Option<u32>,
    pub acquire_failure: Option<AudioError>,
    pub release_failure: bool,
    pub invalidate_on_acquire: Option<CaptureControl>,
    owner: ThreadId,
    loan: bool,
}

impl Packet {
    pub fn bytes(rate: usize, offset: usize, frames: usize, flags: u32, bytes: Vec<u8>) -> Self {
        Self {
            info: Some(PacketInfo {
                frames: frames as u32,
                position: offset as u64,
                qpc_100ns: origin_at(offset, rate),
                flags,
            }),
            data: bytes,
            calls: 0,
            reads: Cell::new(0),
            released: None,
            acquire_failure: None,
            release_failure: false,
            invalidate_on_acquire: None,
            owner: thread::current().id(),
            loan: false,
        }
    }

    pub fn f32(rate: usize, offset: usize, frames: usize, sample: impl Fn(usize) -> f32) -> Self {
        let bytes = (offset..offset + frames)
            .flat_map(|i| sample(i).to_le_bytes())
            .collect();
        Self::bytes(rate, offset, frames, 0, bytes)
    }

    fn assert_thread(&self) {
        assert!(
            self.owner == thread::current().id(),
            "packet-correct-thread"
        );
    }
}

impl PacketSource for Packet {
    fn acquire(&mut self) -> AudioResult<Option<PacketInfo>> {
        self.assert_thread();
        assert!(!self.loan, "packet-unique-borrow");
        self.calls += 1;
        if let Some(error) = self.acquire_failure {
            return Err(error);
        }
        if let Some(control) = self.invalidate_on_acquire.take() {
            control.invalidate(AudioError::DeviceChanged);
        }
        self.loan = self.info.is_some();
        Ok(self.info.take())
    }

    fn bytes(&self, _length: usize) -> AudioResult<&[u8]> {
        self.assert_thread();
        assert!(self.loan, "packet-read-only-during-loan");
        self.reads.set(self.reads.get() + 1);
        Ok(&self.data)
    }

    fn release(&mut self, frames: u32) -> AudioResult<()> {
        self.assert_thread();
        assert!(
            self.loan && self.released.is_none(),
            "packet-release-exactly-once"
        );
        self.released = Some(frames);
        self.loan = false;
        if self.release_failure {
            Err(AudioError::ReleaseFailed)
        } else {
            Ok(())
        }
    }
}
