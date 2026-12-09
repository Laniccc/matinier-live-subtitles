use std::time::{Duration, Instant};

use super::{SidecarError as Error, SidecarResult as Result};
use crate::contract::{AUDIO_RELEASE_TARGET_MS, CHILD_EXIT_TARGET_MS, CONTROL_SLOTS};

#[cfg(all(windows, feature = "windows-runtime"))]
mod native;
#[cfg(all(windows, feature = "windows-runtime"))]
pub use native::{HistoryRequest, Host, StopRequest, TransportStats};

pub trait Teardown {
    fn seal_capture(&mut self);
    fn try_cancel_control(&mut self);
    fn try_device_cancel(&mut self) {
        self.try_cancel_control();
    }
    fn cancel_io(&mut self);
    fn terminate_job(&mut self) -> Result<()>;
    /// The process and every process owned by the job have exited.
    fn tree_exited(&mut self) -> bool;
    /// Capture, thread-local I/O slots, and old loans have been released.
    fn audio_released(&mut self) -> bool;
}

pub trait SuspendedChild {
    fn assign_to_job(&mut self) -> Result<()>;
    fn resume_child(&mut self) -> Result<()>;
    fn abort_and_confirm(&mut self) -> bool;
}

/// No resume is attempted without job membership. A failed launch still
/// needs a confirmed rollback before the next run can be admitted.
pub fn activate_suspended(child: &mut impl SuspendedChild) -> Result<()> {
    if child
        .assign_to_job()
        .and_then(|_| child.resume_child())
        .is_ok()
    {
        return Ok(());
    }
    Err(if child.abort_and_confirm() {
        Error::Launch
    } else {
        Error::Cleanup
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopState {
    Pending,
    Confirmed {
        forced: bool,
        audio_target_missed: bool,
    },
    Blocked,
}

pub struct StopBarrier {
    requested: Instant,
    force_at: Instant,
    force: bool,
    job_terminate_issued: bool,
    audio_target_missed: bool,
    state: StopState,
}

impl StopBarrier {
    pub fn begin(now: Instant, immediate: bool, runtime: &mut impl Teardown) -> Self {
        runtime.seal_capture();
        runtime.try_cancel_control();
        Self {
            requested: now,
            force_at: now + Duration::from_millis(100),
            force: immediate,
            job_terminate_issued: false,
            audio_target_missed: false,
            state: StopState::Pending,
        }
    }

    fn device(now: Instant, runtime: &mut impl Teardown) -> Self {
        runtime.seal_capture();
        runtime.try_device_cancel();
        Self {
            requested: now,
            force_at: now + Duration::from_millis(100),
            force: false,
            job_terminate_issued: false,
            audio_target_missed: false,
            state: StopState::Pending,
        }
    }

    pub fn escalate(&mut self) {
        self.force = true;
    }

    pub fn state(&self) -> StopState {
        self.state
    }

    pub fn poll(&mut self, now: Instant, runtime: &mut impl Teardown) -> StopState {
        if matches!(self.state, StopState::Confirmed { .. }) {
            return self.state;
        }
        if self.force || now >= self.force_at {
            runtime.cancel_io();
        }
        let mut exited = runtime.tree_exited();
        if self.force || (!exited && now >= self.force_at) {
            self.force = true;
            if !self.job_terminate_issued {
                self.job_terminate_issued = runtime.terminate_job().is_ok();
            }
            exited = runtime.tree_exited();
        }
        let audio_released = runtime.audio_released();
        if !audio_released
            && now.saturating_duration_since(self.requested)
                >= Duration::from_millis(AUDIO_RELEASE_TARGET_MS)
        {
            self.audio_target_missed = true;
        }
        if exited && audio_released {
            self.state = StopState::Confirmed {
                forced: self.force,
                audio_target_missed: self.audio_target_missed,
            };
        } else if now.saturating_duration_since(self.requested)
            >= Duration::from_millis(CHILD_EXIT_TARGET_MS)
        {
            self.state = StopState::Blocked;
        }
        self.state
    }
}

pub struct Controls<T> {
    items: std::collections::VecDeque<T>,
    pub high_water: usize,
}

impl<T> Default for Controls<T> {
    fn default() -> Self {
        Self {
            items: std::collections::VecDeque::with_capacity(CONTROL_SLOTS),
            high_water: 0,
        }
    }
}

impl<T> Controls<T> {
    pub fn push(&mut self, value: T) -> Result<()> {
        if self.items.len() == CONTROL_SLOTS {
            return Err(Error::QueueFull);
        }
        self.items.push_back(value);
        self.high_water = self.high_water.max(self.items.len());
        Ok(())
    }
    pub fn pop(&mut self) -> Option<T> {
        self.items.pop_front()
    }
    pub fn clear(&mut self) {
        self.items.clear();
    }
}

pub const CHILD_HANDLE_COUNT: usize = 5;

/// Indices: stdin read, stdout write, stderr write, MKEY request write, MKEY response read.
pub fn validate_handles(
    handles: [usize; CHILD_HANDLE_COUNT],
) -> Result<[usize; CHILD_HANDLE_COUNT]> {
    if handles
        .iter()
        .enumerate()
        .any(|(i, value)| *value == 0 || *value == usize::MAX || handles[..i].contains(value))
    {
        Err(Error::Launch)
    } else {
        Ok(handles)
    }
}

use super::protocol::{
    self, Connect, Control, Credit, Failure, Intent, Outcome, PIPE_LIMIT, Reply, Translation,
};
use crate::audio::{Epoch, timeline::NormalizedFrame};
use crate::contract::AUDIO_RELEASE_TARGET_MS as AUDIO_RELEASE_MS;

const SIDECAR_STARTUP_LIMIT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunState {
    Preparing,
    Listening(Translation),
    Stopping,
    Finalizing,
    Completed(Translation),
    Cancelled,
    DeviceChanged,
    Failed(Error),
    CleanupBlocked,
}

/// Fixed, non-sensitive categories for a user-requested connection check.
pub fn verification_status(state: RunState) -> &'static str {
    match state {
        RunState::Completed(Translation::Ready) => "source_and_translation_ready",
        RunState::Completed(Translation::Off) => "source_ready",
        RunState::Completed(Translation::Degraded) => "source_ready_translation_failed",
        RunState::Failed(Error::Credentials) => "credential_unavailable",
        RunState::Failed(Error::Launch | Error::Clock) => "sidecar_unavailable",
        RunState::Failed(Error::Capture) => "source_failed",
        RunState::Failed(Error::Source(failure)) => failure.source_code().unwrap_or("source_failed"),
        RunState::Failed(Error::Deadline) => "timeout",
        RunState::Failed(Error::Cleanup) | RunState::CleanupBlocked => "cleanup_failed",
        RunState::Failed(_) => "failed",
        RunState::Cancelled => "cancelled",
        _ => "pending",
    }
}

pub fn listening_error(state: RunState) -> Option<&'static str> {
    use crate::audio::AudioError;
    Some(match state {
        RunState::Failed(Error::Audio(AudioError::NoEndpoint)) => "audio_no_endpoint",
        RunState::Failed(Error::Audio(AudioError::UnsupportedFormat)) => "audio_format",
        RunState::Failed(Error::Audio(AudioError::LoopbackInterfaceUnavailable)) => "audio_loopback_unavailable",
        RunState::Failed(Error::Audio(AudioError::ServiceInterrupted)) => "audio_service",
        RunState::Failed(Error::Audio(AudioError::Timestamp | AudioError::Discontinuity | AudioError::Drift)) => "audio_timing",
        RunState::Failed(Error::Audio(AudioError::Expired | AudioError::PoolFull) | Error::Expired | Error::NoCredit | Error::QueueFull) => "audio_backpressure",
        RunState::Failed(Error::Audio(_)) => "audio_capture",
        RunState::Failed(Error::Capture) => "source_failed",
        RunState::Failed(Error::Source(failure)) => failure.source_code().unwrap_or("source_failed"),
        RunState::Failed(Error::Credentials) => "credential_unavailable",
        RunState::Failed(Error::Launch | Error::Clock | Error::Exited) => "sidecar_unavailable",
        RunState::Failed(Error::Deadline) => "timeout",
        RunState::Failed(Error::Cleanup) | RunState::CleanupBlocked => "cleanup_failed",
        RunState::Failed(Error::Pipe | Error::Protocol) => "sidecar_protocol",
        RunState::Failed(_) => "failed",
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopIntent {
    None,
    Graceful,
    Cancel,
}

/// Windows only implements effects. The same controller orders the effects in G1.
pub trait ParentRuntime: Teardown {
    fn now(&self) -> Instant;
    fn qpc(&mut self) -> Result<(i64, i64)>;
    fn receive(&mut self) -> Option<Reply>;
    fn control(&mut self, message: Control) -> Result<()>;
    fn credentials_arm(&mut self);
    fn providers_admitted(&mut self, verify: bool, translation: Translation) -> Result<bool>;
    fn capture_start(&mut self, epoch: Epoch) -> Result<()>;
    fn capture_stop(&mut self);
    fn capture_running(&mut self) -> Result<bool>;
    fn capture_finished(&mut self) -> Result<bool>;
    fn frame(&mut self) -> Result<Option<NormalizedFrame>>;
    fn offer(&mut self, frame: NormalizedFrame) -> Result<()>;
    fn watchdog(&mut self, now: Instant) -> Result<()>;
    fn root_exited(&mut self) -> bool;
    fn close_input(&mut self);
    fn observe_credit(&mut self, credit: &Credit);
}

#[derive(Clone, Copy)]
enum Stage {
    Boot,
    Clock {
        attempt: u8,
        before: i64,
        frequency: i64,
        until: Instant,
    },
    Preparing {
        until: Instant,
        ready: Option<Translation>,
    },
    VerifyDone {
        until: Instant,
        translation: Translation,
    },
    Live(Translation),
    Drain {
        audio_until: Instant,
    },
    Final {
        until: Instant,
        audio_until: Instant,
        released: bool,
    },
}

enum Stop {
    Graceful {
        started: Instant,
        until: Instant,
        translation: Translation,
    },
    Barrier {
        barrier: StopBarrier,
        failure: Option<Error>,
        device_ack: bool,
    },
}

pub struct Controller {
    epoch: Epoch,
    connect: Connect,
    phase: Stage,
    credit: Credit,
    stop: Option<Stop>,
    state: RunState,
    confirmed: bool,
    root_seen: Option<Instant>,
}

impl Controller {
    pub fn new(epoch: Epoch, connect: Connect) -> Self {
        Self {
            epoch,
            connect,
            phase: Stage::Boot,
            credit: Credit::new(epoch),
            stop: None,
            state: RunState::Preparing,
            confirmed: false,
            root_seen: None,
        }
    }

    pub fn state(&self) -> RunState {
        self.state
    }

    // The production host releases its credential/start barrier only on this proof.
    pub fn release_confirmed(&self) -> bool {
        self.confirmed
    }

    pub fn tick(&mut self, runtime: &mut impl ParentRuntime, request: StopIntent) {
        if self.confirmed {
            return;
        }
        if request == StopIntent::Cancel && self.stop.is_none() {
            self.abort(runtime, None);
        }
        if self.stop.is_none() {
            if let Err(error) = self.drive(runtime, request) {
                self.abort(runtime, Some(error));
            }
        }
        if self.stop.is_some() {
            self.progress_shutdown(runtime, request);
        }
        runtime.observe_credit(&self.credit);
    }

    fn abort(&mut self, runtime: &mut impl ParentRuntime, failure: Option<Error>) {
        self.abort_at(runtime, failure, runtime.now());
    }

    fn abort_at(
        &mut self,
        runtime: &mut impl ParentRuntime,
        failure: Option<Error>,
        started: Instant,
    ) {
        self.credit.cancel();
        self.state = RunState::Stopping;
        self.stop = Some(Stop::Barrier {
            barrier: if failure == Some(Error::DeviceChanged) {
                StopBarrier::device(started, runtime)
            } else {
                StopBarrier::begin(started, failure.is_some(), runtime)
            },
            failure,
            device_ack: false,
        });
    }

    fn graceful_exit(&mut self, runtime: &mut impl ParentRuntime, translation: Translation) {
        runtime.close_input();
        let started = runtime.now();
        self.stop = Some(Stop::Graceful {
            started,
            until: started + Duration::from_millis(500),
            translation,
        });
    }

    fn progress_shutdown(&mut self, runtime: &mut impl ParentRuntime, request: StopIntent) {
        let now = runtime.now();
        match self.stop.as_mut() {
            Some(Stop::Graceful {
                started,
                until,
                translation,
            }) => {
                let started = *started;
                if let Some(extra) = runtime.receive() {
                    self.abort_at(
                        runtime,
                        Some(if extra == Reply::Error(Failure::CleanupFailed) {
                            Error::Cleanup
                        } else {
                            Error::Protocol
                        }),
                        started,
                    );
                    self.progress_shutdown(runtime, request);
                } else if matches!(
                    runtime.watchdog(now),
                    Err(Error::Protocol | Error::QueueFull | Error::Credentials)
                ) {
                    self.abort_at(runtime, Some(Error::Protocol), started);
                    self.progress_shutdown(runtime, request);
                } else if runtime.tree_exited() && runtime.audio_released() {
                    self.state = RunState::Completed(*translation);
                    self.confirmed = true;
                } else if now >= *until || request == StopIntent::Cancel {
                    self.abort_at(runtime, Some(Error::Cleanup), started);
                    self.progress_shutdown(runtime, request);
                }
            }
            Some(Stop::Barrier { barrier, failure, device_ack }) => {
                while let Some(reply) = runtime.receive() {
                    if *failure == Some(Error::DeviceChanged) && matches!(reply, Reply::Stopped(Outcome::Cancelled, _)) {
                        *device_ack = true;
                    }
                    if reply == Reply::Error(Failure::CleanupFailed) {
                        *failure = Some(Error::Cleanup);
                        barrier.escalate();
                    }
                }
                match barrier.poll(now, runtime) {
                    StopState::Pending => {}
                    StopState::Blocked => self.state = RunState::CleanupBlocked,
                    StopState::Confirmed {
                        forced,
                        audio_target_missed,
                    } => {
                        self.state = if *failure == Some(Error::DeviceChanged) && *device_ack
                            && !forced
                            && !audio_target_missed
                        {
                            RunState::DeviceChanged
                        } else if let Some(error) = *failure {
                            RunState::Failed(error)
                        } else if forced || audio_target_missed {
                            RunState::Failed(Error::Cleanup)
                        } else {
                            RunState::Cancelled
                        };
                        self.confirmed = true;
                    }
                }
            }
            None => {}
        }
    }

    fn clock_probe(&mut self, runtime: &mut impl ParentRuntime, attempt: u8) -> Result<Stage> {
        let (frequency, before) = runtime.qpc()?;
        runtime.control(Control::Clock(attempt))?;
        // The first reply includes Python startup and imports. If it falls
        // outside the clock bracket, subsequent probes use the warm pipe limit.
        let reply_budget = if attempt == 1 { SIDECAR_STARTUP_LIMIT } else { PIPE_LIMIT };
        Ok(Stage::Clock {
            attempt,
            before,
            frequency,
            until: runtime.now() + reply_budget,
        })
    }

    fn now_qpc(runtime: &mut impl ParentRuntime) -> Result<u64> {
        let (frequency, raw) = runtime.qpc()?;
        crate::audio::clock::qpc_100ns(raw, frequency).map_err(|_| Error::Clock)
    }

    fn drive(&mut self, runtime: &mut impl ParentRuntime, request: StopIntent) -> Result<()> {
        if matches!(self.phase, Stage::Boot) {
            if request != StopIntent::None {
                self.abort(runtime, None);
                return Ok(());
            }
            self.phase = self.clock_probe(runtime, 1)?;
        }
        if request == StopIntent::Graceful {
            match self.phase {
                Stage::Live(_) => {
                    runtime.capture_stop();
                    runtime.control(Control::Drain)?;
                    self.phase = Stage::Drain {
                        audio_until: runtime.now() + Duration::from_millis(AUDIO_RELEASE_MS),
                    };
                    self.state = RunState::Stopping;
                }
                Stage::Clock { .. } | Stage::Preparing { .. } | Stage::VerifyDone { .. } => {
                    self.abort(runtime, None);
                    return Ok(());
                }
                _ => {}
            }
        }
        while let Some(message) = runtime.receive() {
            self.phase = match (self.phase, message) {
                (
                    Stage::Clock {
                        attempt,
                        before,
                        frequency,
                        ..
                    },
                    Reply::Clock {
                        attempt: received,
                        frequency: child_freq,
                        ticks,
                    },
                ) if attempt == received => {
                    let (parent_freq, after) = runtime.qpc()?;
                    if parent_freq != frequency
                        || protocol::clock_bracket(frequency, before, after, child_freq, ticks)
                            .is_err()
                    {
                        if attempt == 3 {
                            return Err(Error::Clock);
                        }
                        self.clock_probe(runtime, attempt + 1)?
                    } else {
                        runtime.credentials_arm();
                        runtime.control(Control::Connect(self.connect.clone()))?;
                        Stage::Preparing {
                            until: runtime.now()
                                + Duration::from_secs(if self.connect.intent() == Intent::Verify {
                                    30
                                } else {
                                    52
                                }),
                            ready: None,
                        }
                    }
                }
                (Stage::Preparing { until, ready: None }, Reply::Providers(translation))
                    if self.connect.intent() == Intent::Start
                        && self.valid_translation(translation) =>
                {
                    Stage::Preparing {
                        until,
                        ready: Some(translation),
                    }
                }
                (stage @ (Stage::Live(_) | Stage::Drain { .. }), Reply::Credit(sequence)) => {
                    self.credit
                        .ack(self.epoch, sequence, Self::now_qpc(runtime)?)?;
                    stage
                }
                (
                    Stage::Final {
                        until,
                        audio_until,
                        released: false,
                    },
                    Reply::AudioReleased,
                ) => {
                    if runtime.now() >= audio_until {
                        return Err(Error::Cleanup);
                    }
                    Stage::Final {
                        until,
                        audio_until,
                        released: true,
                    }
                }
                (
                    Stage::Final { released: true, .. },
                    Reply::Stopped(Outcome::Completed, translation),
                ) if self.valid_translation(translation) => {
                    self.graceful_exit(runtime, translation);
                    return Ok(());
                }
                (
                    Stage::Preparing { until, ready: None },
                    Reply::Stopped(Outcome::Completed, translation),
                ) if self.connect.intent() == Intent::Verify
                    && self.valid_translation(translation) =>
                {
                    Stage::VerifyDone { until, translation }
                }
                (_, Reply::Error(Failure::CleanupFailed)) => return Err(Error::Cleanup),
                (Stage::Live(_), Reply::Error(Failure::TranslationDegraded)) => {
                    Stage::Live(Translation::Degraded)
                }
                (
                    stage @ (Stage::Drain { .. } | Stage::Final { .. }),
                    Reply::Error(Failure::TranslationDegraded),
                ) => stage,
                (_, Reply::Error(Failure::CredentialUnavailable)) => {
                    return Err(Error::Credentials);
                }
                (_, Reply::Error(Failure::SourceFailed)) => return Err(Error::Capture),
                (_, Reply::Error(failure)) if failure.source_code().is_some() => return Err(Error::Source(failure)),
                (_, Reply::Error(Failure::PipeClosed)) => return Err(Error::Pipe),
                _ => return Err(Error::Protocol),
            };
        }
        if let Stage::VerifyDone { translation, .. } = self.phase {
            if runtime.providers_admitted(true, translation)? {
                self.graceful_exit(runtime, translation);
                return Ok(());
            }
        }
        let time = runtime.now();
        if runtime.root_exited() {
            // An already-written terminal can arrive in stdout after the
            // process signal. Capture is already sealed in these phases.
            let tail = matches!(self.phase, Stage::Final { .. } | Stage::VerifyDone { .. })
                || (matches!(self.phase, Stage::Preparing { .. })
                    && self.connect.intent() == Intent::Verify);
            let noticed = self.root_seen.get_or_insert(time);
            if !tail || time.saturating_duration_since(*noticed) >= PIPE_LIMIT {
                return Err(Error::Exited);
            }
            return Ok(());
        }
        runtime.watchdog(time)?;
        match self.phase {
            Stage::Clock { attempt, until, .. } if time >= until => {
                return Err(if attempt == 1 { Error::Launch } else { Error::Clock });
            }
            Stage::Preparing { until, .. }
            | Stage::VerifyDone { until, .. }
            | Stage::Final { until, .. }
                if time >= until =>
            {
                return Err(Error::Deadline);
            }
            Stage::Drain { audio_until }
            | Stage::Final {
                audio_until,
                released: false,
                ..
            } if time >= audio_until => return Err(Error::Cleanup),
            Stage::Preparing {
                ready: Some(translation),
                ..
            } if runtime.providers_admitted(false, translation)? => {
                runtime.capture_start(self.epoch)?;
                self.phase = Stage::Live(translation);
            }
            _ => {}
        }
        let now = Self::now_qpc(runtime)?;
        self.credit.tick(now)?;
        if let Stage::Live(translation) = self.phase {
            if runtime.capture_running()? {
                self.state = RunState::Listening(translation);
            }
        }
        if matches!(self.phase, Stage::Live(_) | Stage::Drain { .. }) {
            if self.credit.available(now) {
                if let Some(frame) = runtime.frame()? {
                    let info = frame.info();
                    self.credit.reserve(
                        info.epoch,
                        info.sequence,
                        info.oldest_input_qpc_100ns,
                        Self::now_qpc(runtime)?,
                    )?;
                    runtime.offer(frame)?;
                }
            }
            if let Stage::Drain { audio_until } = self.phase
                && self.credit.idle()
                && runtime.capture_finished()?
            {
                runtime.control(Control::Finish)?;
                self.state = RunState::Finalizing;
                self.phase = Stage::Final {
                    until: time + Duration::from_secs(21),
                    audio_until,
                    released: false,
                };
            }
        }
        Ok(())
    }

    fn valid_translation(&self, translation: Translation) -> bool {
        (translation != Translation::Off) == self.connect.has_translation()
    }
}
