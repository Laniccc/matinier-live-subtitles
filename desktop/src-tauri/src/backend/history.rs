//! Shared bounded state machine for one read-only history request.
use super::SidecarResult as Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub struct HistoryGate(AtomicBool);
impl Default for HistoryGate {
    fn default() -> Self {
        Self(AtomicBool::new(false))
    }
}
impl HistoryGate {
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }
    pub fn acquire(&self) -> bool {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    pub fn release_confirmed(&self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryState {
    Pending,
    Available,
    Failed,
    CleanupBlocked,
    Consumed,
}

pub trait HistoryBoundary {
    fn send(&mut self) -> Result<()>;
    fn response(&mut self) -> Result<bool>;
    fn close_input(&mut self);
    fn terminate(&mut self) -> Result<()>;
    fn exited(&mut self) -> bool;
    fn io_finished(&mut self) -> bool;
}

pub struct HistoryController {
    state: HistoryState,
    until: Instant,
    stop_until: Instant,
    sent: bool,
    received: bool,
    killed: bool,
}

impl HistoryController {
    pub fn new(now: Instant) -> Self {
        Self {
            state: HistoryState::Pending,
            until: now + Duration::from_secs(2),
            stop_until: now + Duration::from_secs(4),
            sent: false,
            received: false,
            killed: false,
        }
    }
    pub fn state(&self) -> HistoryState {
        self.state
    }
    pub fn consume(&mut self) {
        if self.state == HistoryState::Available || self.state == HistoryState::Failed {
            self.state = HistoryState::Consumed;
        }
    }
    pub fn tick(&mut self, now: Instant, io: &mut impl HistoryBoundary) {
        if self.state != HistoryState::Pending && self.state != HistoryState::CleanupBlocked {
            return;
        }
        if !self.sent {
            self.sent = true;
            if io.send().is_err() {
                self.killed = true;
                let _ = io.terminate();
            }
            io.close_input();
        }
        if !self.killed && !self.received {
            match io.response() {
                Ok(true) => self.received = true,
                Ok(false) => (),
                Err(_) => {
                    self.killed = true;
                    let _ = io.terminate();
                }
            }
        }
        if now >= self.until && !self.killed && !(io.exited() && io.io_finished()) {
            self.killed = true;
            let _ = io.terminate();
        }
        if io.exited() && io.io_finished() {
            if !self.killed && !self.received {
                self.received = io.response().unwrap_or(false);
            }
            self.state = if self.received && !self.killed {
                HistoryState::Available
            } else {
                HistoryState::Failed
            };
        } else if now >= self.stop_until {
            self.state = HistoryState::CleanupBlocked;
        }
    }
}
