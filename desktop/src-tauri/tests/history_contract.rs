use matinier_desktop::backend::history::{
    HistoryBoundary, HistoryController, HistoryGate, HistoryState,
};
use matinier_desktop::backend::{SidecarError, SidecarResult};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Fake {
    sent: u8,
    closed: bool,
    killed: bool,
    response: bool,
    exited: bool,
    finished: bool,
}
impl HistoryBoundary for Fake {
    fn send(&mut self) -> SidecarResult<()> {
        self.sent += 1;
        Ok(())
    }
    fn response(&mut self) -> SidecarResult<bool> {
        Ok(self.response)
    }
    fn close_input(&mut self) {
        self.closed = true;
    }
    fn terminate(&mut self) -> SidecarResult<()> {
        self.killed = true;
        Ok(())
    }
    fn exited(&mut self) -> bool {
        self.exited
    }
    fn io_finished(&mut self) -> bool {
        self.finished
    }
}

#[test]
fn one_history_run_at_a_time_until_exit_proof() {
    let gate = HistoryGate::new();
    assert!(gate.acquire(), "history-first-admitted");
    assert!(!gate.acquire(), "history-concurrent-blocked");
    gate.release_confirmed();
    assert!(gate.acquire(), "history-after-confirmed-exit");
}

#[test]
fn recovery_requires_reply_and_confirmed_exit_and_failure_is_consumable() {
    let now = Instant::now();
    let mut c = HistoryController::new(now);
    let mut f = Fake::default();
    c.tick(now, &mut f);
    assert_eq!(f.sent, 1, "history-single-request");
    assert!(f.closed, "history-eof");
    f.response = true;
    c.tick(now, &mut f);
    assert_eq!(c.state(), HistoryState::Pending, "history-waits-exit");
    f.exited = true;
    f.finished = true;
    c.tick(now, &mut f);
    assert_eq!(c.state(), HistoryState::Available, "history-available");
    c.consume();
    assert_eq!(c.state(), HistoryState::Consumed, "history-consumed");
    let mut c = HistoryController::new(now);
    let mut f = Fake::default();
    c.tick(now, &mut f);
    c.tick(now + Duration::from_secs(4), &mut f);
    assert!(f.killed, "history-terminate");
    assert_eq!(
        c.state(),
        HistoryState::CleanupBlocked,
        "history-exit-unconfirmed"
    );
    f.exited = true;
    f.finished = true;
    c.tick(now + Duration::from_secs(5), &mut f);
    assert_eq!(c.state(), HistoryState::Failed, "history-failed");
    c.consume();
    assert_eq!(c.state(), HistoryState::Consumed, "history-clear-failure");
    let _ = SidecarError::Pipe;
}
