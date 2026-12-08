use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::{AudioError, AudioResult};
use crate::contract::{NORMALIZED_SLOTS, PCM_FRAME_BYTES, RAW_POOL_SLOT_BYTES, RAW_POOL_SLOTS};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) struct Pool<const N: usize, const CAP: usize> {
    slots: [Mutex<Box<[u8]>>; N],
    free: AtomicU16,
}

pub(crate) type RawPool = Pool<RAW_POOL_SLOTS, RAW_POOL_SLOT_BYTES>;
pub(crate) type NormalizedPool = Pool<NORMALIZED_SLOTS, PCM_FRAME_BYTES>;

impl<const N: usize, const CAP: usize> Pool<N, CAP> {
    pub(crate) fn new() -> Arc<Self> {
        assert!(N <= 16, "audio_pool_layout");
        Arc::new(Self {
            slots: std::array::from_fn(|_| Mutex::new(vec![0; CAP].into_boxed_slice())),
            free: AtomicU16::new(((1_u32 << N) - 1) as u16),
        })
    }

    pub(crate) fn reserve<const B: usize>(
        self: &Arc<Self>,
        count: usize,
    ) -> AudioResult<[Option<Lease<N, CAP>>; B]> {
        if count > B {
            return Err(AudioError::PoolFull);
        }
        let old = self
            .free
            .try_update(Ordering::AcqRel, Ordering::Acquire, |free| {
                if free.count_ones() as usize >= count {
                    Some(free & !first_bits(free, count))
                } else {
                    None
                }
            })
            .map_err(|_| AudioError::PoolFull)?;
        let mut claimed = first_bits(old, count);
        Ok(std::array::from_fn(|_| {
            if claimed == 0 {
                return None;
            }
            let index = claimed.trailing_zeros() as usize;
            claimed &= claimed - 1;
            Some(Lease {
                pool: Arc::clone(self),
                index,
                used: 0,
            })
        }))
    }

    pub(crate) fn occupied(&self) -> usize {
        N - self.free.load(Ordering::Acquire).count_ones() as usize
    }
}

fn first_bits(mut bits: u16, count: usize) -> u16 {
    let initial = bits;
    for _ in 0..count {
        bits &= bits - 1;
    }
    initial ^ bits
}

pub(crate) struct Lease<const N: usize, const CAP: usize> {
    pool: Arc<Pool<N, CAP>>,
    index: usize,
    used: usize,
}

pub(crate) type RawSlot = Lease<RAW_POOL_SLOTS, RAW_POOL_SLOT_BYTES>;
pub(crate) type NormalizedSlot = Lease<NORMALIZED_SLOTS, PCM_FRAME_BYTES>;

impl<const N: usize, const CAP: usize> Lease<N, CAP> {
    pub(crate) fn write(&mut self, bytes: &[u8]) -> AudioResult<()> {
        let end = self
            .used
            .checked_add(bytes.len())
            .filter(|end| *end <= CAP)
            .ok_or(AudioError::PacketTooLarge)?;
        lock(&self.pool.slots[self.index])[self.used..end].copy_from_slice(bytes);
        self.used = end;
        Ok(())
    }

    pub(crate) fn silence(&mut self, length: usize) {
        // A newly reserved slot is clear, including previously used bytes.
        debug_assert!(self.used == 0 && length <= CAP, "audio_silent_slot");
        self.used = length;
    }

    pub(crate) fn read<R>(&self, use_bytes: impl FnOnce(&[u8]) -> R) -> R {
        use_bytes(&lock(&self.pool.slots[self.index])[..self.used])
    }
}

impl<const N: usize, const CAP: usize> Drop for Lease<N, CAP> {
    fn drop(&mut self) {
        {
            let mut slot = lock(&self.pool.slots[self.index]);
            for byte in &mut slot[..self.used] {
                // Best effort for application-owned storage only.
                unsafe { std::ptr::write_volatile(byte, 0) };
            }
        }
        self.pool.free.fetch_or(1 << self.index, Ordering::Release);
    }
}
