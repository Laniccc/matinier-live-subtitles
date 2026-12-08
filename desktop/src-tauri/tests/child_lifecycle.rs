use matinier_desktop::backend::child::{
    Controls, StopBarrier, StopState, SuspendedChild, Teardown, activate_suspended,
    validate_handles,
};
use matinier_desktop::backend::{SidecarError, SidecarResult};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Fake {
    history: Vec<&'static str>,
    root: bool,
    tree: bool,
    released: bool,
    assignment_fails: bool,
    resume_fails: bool,
}

impl Teardown for Fake {
    fn seal_capture(&mut self) {
        self.history.push("seal");
    }
    fn try_cancel_control(&mut self) {
        self.history.push("control");
    }
    fn cancel_io(&mut self) {
        self.history.push("cancel-io");
    }
    fn terminate_job(&mut self) -> SidecarResult<()> {
        self.history.push("kill");
        Ok(())
    }
    fn tree_exited(&mut self) -> bool {
        self.root && self.tree
    }
    fn audio_released(&mut self) -> bool {
        self.released
    }
}

impl SuspendedChild for Fake {
    fn assign_to_job(&mut self) -> SidecarResult<()> {
        self.history.push("assign");
        if self.assignment_fails {
            Err(SidecarError::Launch)
        } else {
            Ok(())
        }
    }
    fn resume_child(&mut self) -> SidecarResult<()> {
        self.history.push("resume");
        if self.resume_fails {
            Err(SidecarError::Launch)
        } else {
            Ok(())
        }
    }
    fn abort_and_confirm(&mut self) -> bool {
        self.history.push("rollback");
        self.root
    }
}

#[test]
fn assignment_is_a_precondition_to_resume_and_failure_must_be_confirmed() {
    let mut good = Fake::default();
    activate_suspended(&mut good).expect("launch-ready");
    assert_eq!(good.history, ["assign", "resume"], "launch-order");
    let mut bad = Fake {
        assignment_fails: true,
        ..Fake::default()
    };
    assert_eq!(
        activate_suspended(&mut bad).err(),
        Some(SidecarError::Cleanup),
        "launch-block-unconfirmed"
    );
    assert_eq!(
        bad.history,
        ["assign", "rollback"],
        "launch-no-resume-unassigned"
    );
    let mut bad = Fake {
        resume_fails: true,
        root: true,
        ..Fake::default()
    };
    assert_eq!(
        activate_suspended(&mut bad).err(),
        Some(SidecarError::Launch),
        "launch-rollback-confirmed"
    );
    assert_eq!(
        bad.history,
        ["assign", "resume", "rollback"],
        "launch-rollback"
    );
    assert!(
        validate_handles([1, 2, 3, 4, 5]).is_ok(),
        "launch-allowlist"
    );
    assert!(
        validate_handles([1, 2, 3, 4, 4]).is_err(),
        "launch-duplicated-handle"
    );
}

#[test]
fn cleanup_signal_forces_actual_tree_termination_and_confirmation() {
    let start = Instant::now();
    let mut fake = Fake::default();
    let mut stop = StopBarrier::begin(start, false, &mut fake);
    assert_eq!(
        fake.history,
        ["seal", "control"],
        "cancel-before-notification"
    );
    stop.escalate();
    assert_eq!(
        stop.poll(start, &mut fake),
        StopState::Pending,
        "terminate-is-not-exit"
    );
    assert_eq!(
        fake.history,
        ["seal", "control", "cancel-io", "kill"],
        "cleanup-fault-escalated"
    );
    fake.root = true;
    assert_eq!(
        stop.poll(start + Duration::from_secs(1), &mut fake),
        StopState::Pending,
        "descendant-still-running"
    );
    assert_eq!(
        stop.poll(start + Duration::from_secs(2), &mut fake),
        StopState::Blocked,
        "cleanup-blocked"
    );
    fake.tree = true;
    assert_eq!(
        stop.poll(start + Duration::from_secs(3), &mut fake),
        StopState::Blocked,
        "io-or-audio-loan-still-alive"
    );
    fake.released = true;
    assert_eq!(
        stop.poll(start + Duration::from_secs(3), &mut fake),
        StopState::Confirmed {
            forced: true,
            audio_target_missed: true
        },
        "confirmed-only-when-all-exited"
    );
    assert_eq!(
        fake.history.iter().filter(|step| **step == "kill").count(),
        1,
        "concurrent-stop-is-idempotent"
    );
}

#[test]
fn controls_do_not_expand_when_the_reader_is_slow() {
    let mut controls = Controls::default();
    for sequence in 0..8 {
        controls.push(sequence).expect("control-slot");
    }
    assert_eq!(
        controls.push(8).err(),
        Some(SidecarError::QueueFull),
        "control-ceiling"
    );
    assert_eq!(controls.high_water, 8, "control-high-water");
    for sequence in 0..8 {
        assert_eq!(controls.pop(), Some(sequence), "control-fifo");
    }
}

use matinier_desktop::audio::timeline::NormalizedFrame;
use matinier_desktop::backend::child::{verification_status, Controller, ParentRuntime, RunState, StopIntent};
use matinier_desktop::backend::protocol::{
    Connect, Control, Credit, Failure, Intent, Outcome, Reply, Translation,
};
use std::collections::VecDeque;

#[test]
fn verification_reports_safe_failure_categories() {
    assert_eq!(verification_status(RunState::Failed(SidecarError::Credentials)), "credential_unavailable", "verify-credential-category");
    assert_eq!(verification_status(RunState::Failed(SidecarError::Launch)), "sidecar_unavailable", "verify-launch-category");
    assert_eq!(verification_status(RunState::Failed(SidecarError::Capture)), "source_failed", "verify-source-category");
    assert_eq!(verification_status(RunState::Failed(SidecarError::Deadline)), "timeout", "verify-timeout-category");
    assert_eq!(verification_status(RunState::CleanupBlocked), "cleanup_failed", "verify-cleanup-category");
    assert_eq!(verification_status(RunState::Completed(Translation::Ready)), "source_and_translation_ready", "verify-ready-category");
}

#[test]
fn live_source_failure_preserves_the_specific_status_after_teardown() {
    let (mut owner, mut runtime) = startup();
    runtime.messages.push_back(Reply::Error(Failure::SourceIdleTimeout));
    runtime.stop.root = true;
    runtime.stop.tree = true;
    runtime.stop.released = true;
    owner.tick(&mut runtime, StopIntent::None);
    assert!(owner.release_confirmed());
    assert_eq!(
        matinier_desktop::backend::child::listening_error(owner.state()),
        Some("source_idle_timeout")
    );
}

struct Runtime {
    stop: Fake,
    now: Instant,
    ticks: i64,
    messages: VecDeque<Reply>,
    commands: Vec<&'static str>,
    ready: bool,
    capture_complete: bool,
    captures: usize,
    disconnected: bool,
    device_changed: bool,
    frames: VecDeque<NormalizedFrame>,
    writes: usize,
}

impl Runtime {
    fn new() -> Self {
        Self {
            stop: Fake::default(),
            now: Instant::now(),
            ticks: 5_000_000,
            messages: VecDeque::new(),
            commands: Vec::new(),
            ready: false,
            capture_complete: false,
            captures: 0,
            disconnected: false,
            device_changed: false,
            frames: VecDeque::new(),
            writes: 0,
        }
    }
    fn advance(&mut self, ms: u64) {
        self.now += Duration::from_millis(ms);
        self.ticks += ms as i64 * 10_000;
    }
}

impl Teardown for Runtime {
    fn seal_capture(&mut self) {
        self.stop.seal_capture();
    }
    fn try_cancel_control(&mut self) {
        self.stop.try_cancel_control();
    }
    fn try_device_cancel(&mut self) {
        self.commands.push("device_cancel");
    }
    fn cancel_io(&mut self) {
        self.stop.cancel_io();
    }
    fn terminate_job(&mut self) -> SidecarResult<()> {
        self.stop.terminate_job()
    }
    fn tree_exited(&mut self) -> bool {
        self.stop.tree_exited()
    }
    fn audio_released(&mut self) -> bool {
        self.stop.audio_released()
    }
}

impl ParentRuntime for Runtime {
    fn now(&self) -> Instant {
        self.now
    }
    fn qpc(&mut self) -> SidecarResult<(i64, i64)> {
        Ok((10_000_000, self.ticks))
    }
    fn receive(&mut self) -> Option<Reply> {
        self.messages.pop_front()
    }
    fn control(&mut self, control: Control) -> SidecarResult<()> {
        self.commands.push(match control {
            Control::Clock(_) => "clock",
            Control::Connect(_) => "connect",
            Control::Drain => "drain",
            Control::Finish => "finish",
            Control::Cancel => "cancel",
            Control::CancelDevice => "device_cancel",
            Control::Snapshot { .. } => "snapshot",
            Control::TextChunk { .. } => "text_chunk",
        });
        Ok(())
    }
    fn credentials_arm(&mut self) {
        self.stop.history.push("credential-arm");
    }
    fn providers_admitted(
        &mut self,
        _verify: bool,
        _translation: Translation,
    ) -> SidecarResult<bool> {
        Ok(self.ready)
    }
    fn capture_start(&mut self, _: [u8; 16]) -> SidecarResult<()> {
        self.captures += 1;
        Ok(())
    }
    fn capture_stop(&mut self) {
        self.commands.push("capture-stop");
    }
    fn capture_running(&mut self) -> SidecarResult<bool> {
        if self.device_changed {
            return Err(SidecarError::DeviceChanged);
        }
        Ok(self.captures == 1)
    }
    fn capture_finished(&mut self) -> SidecarResult<bool> {
        Ok(self.capture_complete)
    }
    fn frame(&mut self) -> SidecarResult<Option<NormalizedFrame>> {
        Ok(self.frames.pop_front())
    }
    fn offer(&mut self, _frame: NormalizedFrame) -> SidecarResult<()> {
        self.writes += 1;
        Ok(())
    }
    fn watchdog(&mut self, _: Instant) -> SidecarResult<()> {
        if self.disconnected {
            Err(SidecarError::Pipe)
        } else {
            Ok(())
        }
    }
    fn root_exited(&mut self) -> bool {
        self.stop.root
    }
    fn close_input(&mut self) {
        self.commands.push("close-input");
    }
    fn observe_credit(&mut self, _: &Credit) {}
}

fn startup() -> (Controller, Runtime) {
    let config = Connect::new(Intent::Start, "workspace", "beijing", "en", Some("zh"))
        .expect("launch-config");
    let mut owner = Controller::new([1; 16], config);
    let mut runtime = Runtime::new();
    owner.tick(&mut runtime, StopIntent::None);
    let before = runtime.ticks;
    runtime.advance(4);
    runtime.messages.push_back(Reply::Clock {
        attempt: 1,
        frequency: 10_000_000,
        ticks: before + 100,
    });
    owner.tick(&mut runtime, StopIntent::None);
    assert_eq!(
        runtime.commands,
        ["clock", "connect"],
        "production-clock-before-connect"
    );
    runtime.ready = true;
    owner.tick(&mut runtime, StopIntent::None);
    assert_eq!(runtime.captures, 0, "production-done-is-not-provider-ready");
    runtime.ready = false;
    runtime
        .messages
        .push_back(Reply::Providers(Translation::Ready));
    owner.tick(&mut runtime, StopIntent::None);
    assert_eq!(
        runtime.captures, 0,
        "production-provider-ready-still-waits-for-credential-release"
    );
    runtime.ready = true;
    owner.tick(&mut runtime, StopIntent::None);
    assert_eq!(runtime.captures, 1, "production-single-capture-on-ready");
    assert_eq!(
        owner.state(),
        RunState::Listening(Translation::Ready),
        "production-listening"
    );
    (owner, runtime)
}

#[test]
fn production_device_change_seals_capture_and_waits_for_exit() {
    let (mut owner, mut runtime) = startup();
    runtime.device_changed = true;
    owner.tick(&mut runtime, StopIntent::None);
    assert!(
        runtime.commands.contains(&"device_cancel"),
        "device-cancel-reason"
    );
    assert!(!owner.release_confirmed(), "device-waits-for-exit");
    runtime.stop.tree = true;
    runtime.stop.root = true;
    runtime.stop.released = true;
    runtime.messages.push_back(Reply::Stopped(Outcome::Cancelled, Translation::Ready));
    owner.tick(&mut runtime, StopIntent::None);
    assert_eq!(owner.state(), RunState::DeviceChanged, "device-terminal");
}

#[test]
fn production_control_normal_drain_waits_for_text_and_stopped_does_not_release_the_host() {
    let (mut owner, mut runtime) = startup();
    owner.tick(&mut runtime, StopIntent::Graceful);
    owner.tick(&mut runtime, StopIntent::Graceful);
    assert_eq!(
        &runtime.commands[2..],
        ["capture-stop", "drain"],
        "production-stop-once"
    );
    runtime.capture_complete = true;
    owner.tick(&mut runtime, StopIntent::Graceful);
    assert_eq!(
        runtime.commands.last(),
        Some(&"finish"),
        "production-finish-after-sealed-capture"
    );
    runtime.messages.push_back(Reply::AudioReleased);
    owner.tick(&mut runtime, StopIntent::Graceful);
    runtime.advance(1400);
    owner.tick(&mut runtime, StopIntent::Graceful);
    assert_eq!(
        owner.state(),
        RunState::Finalizing,
        "production-normal-text-not-a-pipe-timeout"
    );
    assert!(
        !runtime.stop.history.contains(&"kill"),
        "production-no-premature-job-kill"
    );
    runtime
        .messages
        .push_back(Reply::Stopped(Outcome::Completed, Translation::Ready));
    owner.tick(&mut runtime, StopIntent::Graceful);
    assert!(
        !owner.release_confirmed(),
        "production-stopped-is-not-release"
    );
    runtime.stop.root = true;
    runtime.stop.tree = true;
    owner.tick(&mut runtime, StopIntent::Graceful);
    assert!(
        !owner.release_confirmed(),
        "production-old-audio-loan-blocks-new-host"
    );
    runtime.stop.released = true;
    owner.tick(&mut runtime, StopIntent::Graceful);
    assert!(owner.release_confirmed(), "production-stop-confirmed");
    assert_eq!(
        owner.state(),
        RunState::Completed(Translation::Ready),
        "production-normal-stop-outcome"
    );
}

#[test]
fn production_cleanup_failure_kills_before_releasing_the_host_and_pipe_loss_is_fatal() {
    for failure in [true, false] {
        let (mut owner, mut runtime) = startup();
        if failure {
            runtime
                .messages
                .push_back(Reply::Error(Failure::CleanupFailed));
        } else {
            runtime.disconnected = true;
        }
        owner.tick(&mut runtime, StopIntent::None);
        assert!(
            runtime
                .stop
                .history
                .ends_with(&["seal", "control", "cancel-io", "kill"]),
            "production-abort-order"
        );
        assert!(!owner.release_confirmed(), "production-kill-is-not-release");
        runtime.stop.root = true;
        runtime.stop.released = true;
        runtime.advance(2000);
        owner.tick(&mut runtime, StopIntent::Cancel);
        assert_eq!(
            owner.state(),
            RunState::CleanupBlocked,
            "production-active-job-tree-blocks"
        );
        runtime.stop.tree = true;
        owner.tick(&mut runtime, StopIntent::Cancel);
        assert!(owner.release_confirmed(), "production-exit-confirmed-late");
        assert_eq!(
            owner.state(),
            RunState::Failed(if failure {
                SidecarError::Cleanup
            } else {
                SidecarError::Pipe
            }),
            "production-no-success-on-abort"
        );
    }
}

#[test]
fn cold_sidecar_can_verify_after_a_fresh_clock_probe() {
    let config = Connect::new(Intent::Verify, "workspace", "beijing", "zh", None).unwrap();
    let mut owner = Controller::new([1; 16], config);
    let mut runtime = Runtime::new();
    owner.tick(&mut runtime, StopIntent::None);

    runtime.advance(6_700);
    owner.tick(&mut runtime, StopIntent::None);
    assert_eq!(owner.state(), RunState::Preparing);
    runtime.messages.push_back(Reply::Clock {
        attempt: 1, frequency: 10_000_000, ticks: runtime.ticks,
    });
    owner.tick(&mut runtime, StopIntent::None);
    assert_eq!(runtime.commands, ["clock", "clock"]);

    runtime.advance(4);
    runtime.messages.push_back(Reply::Clock {
        attempt: 2, frequency: 10_000_000, ticks: runtime.ticks,
    });
    owner.tick(&mut runtime, StopIntent::None);
    assert_eq!(runtime.commands, ["clock", "clock", "connect"]);
    runtime.ready = true;
    runtime.messages.push_back(Reply::Stopped(Outcome::Completed, Translation::Off));
    runtime.stop.root = true;
    runtime.stop.tree = true;
    runtime.stop.released = true;
    owner.tick(&mut runtime, StopIntent::None);
    assert_eq!(verification_status(owner.state()), "source_ready");
    assert_eq!(runtime.captures, 0);
    assert!(owner.release_confirmed());
}

#[test]
fn missing_first_clock_reply_reports_local_startup_failure() {
    let config = Connect::new(Intent::Verify, "workspace", "beijing", "zh", None).unwrap();
    let mut owner = Controller::new([1; 16], config);
    let mut runtime = Runtime::new();
    owner.tick(&mut runtime, StopIntent::None);
    runtime.advance(15_000);
    owner.tick(&mut runtime, StopIntent::None);
    assert!(runtime.stop.history.contains(&"kill"));
    runtime.stop.root = true;
    runtime.stop.tree = true;
    runtime.stop.released = true;
    owner.tick(&mut runtime, StopIntent::None);
    assert_eq!(verification_status(owner.state()), "sidecar_unavailable");
    assert_eq!(runtime.commands, ["clock"]);
}

#[test]
fn production_clock_probes_stop_after_three_bad_brackets() {
    let config = Connect::new(Intent::Start, "workspace", "beijing", "en", None).expect("config");
    let mut owner = Controller::new([1; 16], config);
    let mut runtime = Runtime::new();
    owner.tick(&mut runtime, StopIntent::None);
    for attempt in 1..=3 {
        let before = runtime.ticks;
        runtime.advance(21);
        runtime.messages.push_back(Reply::Clock {
            attempt,
            frequency: 10_000_000,
            ticks: before + 100,
        });
        owner.tick(&mut runtime, StopIntent::None);
    }
    assert_eq!(
        runtime.commands,
        ["clock", "clock", "clock"],
        "production-three-clock-attempts"
    );
    assert_eq!(
        runtime.captures, 0,
        "production-clock-failure-prevents-startup"
    );
    assert!(
        runtime.stop.history.contains(&"kill"),
        "production-clock-failure-ends-job"
    );
}

mod audio_fixture;

#[test]
fn real_w2_frames_through_production_controller_block_second_write_and_abort_when_ack_is_lost() {
    use audio_fixture::{Packet, input, origin_at, start};
    use matinier_desktop::audio::wasapi::begin_capture;
    let (mut owner, mut runtime) = startup();
    let (control, ingress, mut processor) =
        begin_capture(start(1), input(48_000)).expect("real-w2");
    let mut packet = Packet::f32(48_000, 0, 2880, |_| 0.2);
    let batch = ingress
        .read(&mut packet)
        .expect("real-w2-read")
        .expect("real-w2-batch");
    let mut clock = || Ok(origin_at(2880, 48_000));
    processor
        .process(batch, &mut clock)
        .expect("real-w2-convert");
    while let Some(frame) = control.next_frame(&mut clock).expect("real-w2-next") {
        runtime.frames.push_back(frame);
    }
    runtime.ticks = origin_at(2880, 48_000) as i64;
    owner.tick(&mut runtime, StopIntent::None);
    owner.tick(&mut runtime, StopIntent::None);
    assert_eq!(runtime.writes, 1, "parent-only-one-physical-write");
    runtime.advance(100);
    owner.tick(&mut runtime, StopIntent::None);
    assert!(
        !owner.release_confirmed() && runtime.stop.history.contains(&"kill"),
        "parent-lost-credit-escalates"
    );
    assert_eq!(
        runtime.writes, 1,
        "parent-no-replay-of-unconfirmed-sequence"
    );
    let seal = runtime.stop.history.iter().position(|step| *step == "seal").expect("credit-fault-seals-capture");
    let kill = runtime.stop.history.iter().position(|step| *step == "kill").expect("credit-fault-kills-job");
    assert!(seal < kill, "credit-fault-seals-before-kill");
    runtime.messages.push_back(Reply::Credit(0));
    owner.tick(&mut runtime, StopIntent::None);
    assert_eq!(runtime.writes, 1, "late-credit-does-not-replay");
    assert!(!owner.release_confirmed(), "late-credit-not-exit-confirmation");
}

#[test]
fn production_cancel_keeps_processing_cleanup_failure_instead_of_reporting_clean_cancel() {
    let (mut owner, mut runtime) = startup();
    owner.tick(&mut runtime, StopIntent::Cancel);
    assert!(
        runtime.stop.history.ends_with(&["seal", "control"]),
        "production-cancel-first"
    );
    runtime
        .messages
        .push_back(Reply::Error(Failure::CleanupFailed));
    runtime.stop.root = true;
    runtime.stop.tree = true;
    runtime.stop.released = true;
    owner.tick(&mut runtime, StopIntent::Cancel);
    assert!(
        runtime.stop.history.contains(&"kill"),
        "cancel-late-cleanup-failure-escalated"
    );
    assert_eq!(
        owner.state(),
        RunState::Failed(SidecarError::Cleanup),
        "cancel-late-failure-sticky"
    );
    assert!(
        owner.release_confirmed(),
        "cancel-after-kill-then-real-exit"
    );
}

#[test]
fn missing_sidecar_audio_release_hits_one_second_even_during_graceful_stop() {
    let (mut owner, mut runtime) = startup();
    owner.tick(&mut runtime, StopIntent::Graceful);
    runtime.capture_complete = true;
    owner.tick(&mut runtime, StopIntent::Graceful);
    runtime.advance(999);
    owner.tick(&mut runtime, StopIntent::Graceful);
    assert!(
        !runtime.stop.history.contains(&"kill"),
        "production-audio-before-target"
    );
    runtime.advance(1);
    owner.tick(&mut runtime, StopIntent::Graceful);
    assert!(
        runtime.stop.history.contains(&"kill"),
        "production-audio-target-triggers-escalation"
    );
    assert!(
        !owner.release_confirmed(),
        "production-audio-target-not-an-exit-proof"
    );
}
