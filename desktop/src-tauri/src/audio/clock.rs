use super::{AudioError, AudioResult};
use crate::contract::QPC_UNITS_PER_SECOND;

pub fn qpc_100ns(ticks: i64, frequency: i64) -> AudioResult<u64> {
    if frequency <= 0 || ticks < 0 {
        return Err(AudioError::Clock);
    }
    u64::try_from(u128::from(ticks as u64) * u128::from(QPC_UNITS_PER_SECOND) / frequency as u128)
        .map_err(|_| AudioError::Clock)
}

pub trait AudioClock {
    fn now_100ns(&mut self) -> AudioResult<u64>;
}

impl<F: FnMut() -> AudioResult<u64>> AudioClock for F {
    fn now_100ns(&mut self) -> AudioResult<u64> {
        self()
    }
}

#[cfg(all(windows, feature = "windows-runtime"))]
pub struct QpcClock {
    frequency: i64,
}

#[cfg(all(windows, feature = "windows-runtime"))]
impl QpcClock {
    pub fn new() -> AudioResult<Self> {
        use windows::Win32::System::Performance::QueryPerformanceFrequency;
        let mut frequency = 0;
        unsafe { QueryPerformanceFrequency(&mut frequency) }.map_err(|_| AudioError::Clock)?;
        if frequency <= 0 {
            return Err(AudioError::Clock);
        }
        Ok(Self { frequency })
    }

    pub fn frequency(&self) -> i64 {
        self.frequency
    }

    pub fn raw_ticks(&self) -> AudioResult<i64> {
        use windows::Win32::System::Performance::QueryPerformanceCounter;
        let mut ticks = 0;
        unsafe { QueryPerformanceCounter(&mut ticks) }.map_err(|_| AudioError::Clock)?;
        if ticks < 0 {
            return Err(AudioError::Clock);
        }
        Ok(ticks)
    }
}

#[cfg(all(windows, feature = "windows-runtime"))]
impl AudioClock for QpcClock {
    fn now_100ns(&mut self) -> AudioResult<u64> {
        qpc_100ns(self.raw_ticks()?, self.frequency)
    }
}
