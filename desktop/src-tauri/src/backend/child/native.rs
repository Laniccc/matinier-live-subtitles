mod win;

use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::IO::CancelSynchronousIo;

use super::{Controller, Controls, ParentRuntime, RunState, StopIntent, Teardown};
use crate::audio::wasapi::{CaptureStatus, NativeCapture, NativeRun, StartRequest};
use crate::audio::{AudioError, Epoch, clock::QpcClock, timeline::NormalizedFrame};
use crate::backend::credential_channel::{ChannelStep, ChildMessage, dispatch, read_timed_message};
use crate::backend::history::{HistoryBoundary, HistoryController, HistoryGate, HistoryState};
use crate::backend::protocol::{
    self, Connect, Control, Credit, Intent, PIPE_LIMIT, Reply, Translation, Writer,
};
use crate::backend::{SidecarError as Error, SidecarResult as Result};
use crate::contract::STDOUT_LINE_BYTES;
use crate::credentials::{
    Change, CredentialError, CredentialInput, CredentialManager, CredentialStatus,
    Intent as CredentialIntent, Purpose, SessionStop, SystemClock, WindowsCredentialStore,
};

type Manager = CredentialManager<WindowsCredentialStore, SystemClock>;

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|error| error.into_inner())
}

struct RunControl {
    epoch: Epoch,
    stop: AtomicU8,
    capture: Mutex<Option<NativeRun>>,
    state: Mutex<RunState>,
    released: AtomicBool,
    stats: Mutex<TransportStats>,
    text: Mutex<crate::backend::text::Mailbox>,
    requests: Mutex<Controls<Control>>,
}

// An unconfirmed run stays latched across Host/command-owner replacement.
static HOST_RUN: Mutex<Option<Arc<RunControl>>> = Mutex::new(None);
static HISTORY_GATE: HistoryGate = HistoryGate::new();

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TransportStats {
    pub acknowledgements: u64,
    pub last_credit_100ns: u64,
    pub max_credit_100ns: u64,
    pub audio_high_water: u8,
    pub control_high_water: usize,
    pub stderr_bytes: u64,
}

#[derive(Clone)]
pub struct StopRequest(Arc<RunControl>);

impl StopRequest {
    pub fn epoch_hex(&self) -> String {
        String::from_utf8_lossy(&protocol::epoch_hex(self.0.epoch)).into_owned()
    }
    pub fn release_confirmed(&self) -> bool {
        self.0.released.load(Ordering::Acquire)
    }
    pub fn next_text(&self) -> Option<crate::backend::text::Message> {
        lock(&self.0.text).pop()
    }
    pub fn snapshot_required(&self) -> bool {
        lock(&self.0.text).snapshot_required
    }
    pub fn clear_snapshot_required(&self) {
        lock(&self.0.text).snapshot_required = false;
    }
    pub fn request_text(&self, request: Control) -> Result<()> {
        match &request {
            Control::Snapshot { cursor, .. } if cursor.len() <= 256 => {}
            Control::TextChunk { reference, .. } if reference.len() <= 256 => {}
            _ => return Err(Error::Protocol),
        }
        lock(&self.0.requests).push(request)
    }
    pub fn stop(&self) {
        lock(&self.0.text).snapshot_required = true;
        self.0.stop.fetch_max(1, Ordering::AcqRel);
        if let Some(capture) = lock(&self.0.capture).as_ref() {
            capture.stop();
        }
    }

    pub fn cancel(&self) {
        lock(&self.0.text).snapshot_required = true;
        self.0.stop.store(2, Ordering::Release);
        if let Some(capture) = lock(&self.0.capture).as_ref() {
            capture.cancel();
        }
    }

    pub fn state(&self) -> RunState {
        *lock(&self.0.state)
    }
    pub fn stats(&self) -> TransportStats {
        *lock(&self.0.stats)
    }

    pub fn endpoint_label(&self) -> Option<String> {
        lock(&self.0.capture)
            .as_ref()
            .and_then(NativeRun::endpoint_label)
    }
}

pub struct Host {
    credentials: Arc<Mutex<Manager>>,
    next_child: u64,
    last_epoch: Option<Epoch>,
    worker: Option<(StopRequest, JoinHandle<()>)>,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            credentials: Arc::new(Mutex::new(Manager::windows())),
            next_child: 0,
            last_epoch: None,
            worker: None,
        }
    }
}

impl Host {
    pub fn new() -> Self {
        Self::default()
    }

    /// One bounded read-only request against an existing session. This path
    /// does not open the credential store or create a capture run.
    pub fn recover_text(
        &mut self,
        root: &Path,
        epoch: Epoch,
        request: Control,
    ) -> Result<HistoryRequest> {
        if epoch == [0; 16]
            || !root.is_absolute()
            || !matches!(
                request,
                Control::Snapshot { .. } | Control::TextChunk { .. }
            )
        {
            return Err(Error::Protocol);
        }
        if lock(&HOST_RUN)
            .as_ref()
            .is_some_and(|run| !run.released.load(Ordering::Acquire))
        {
            return Err(Error::Busy);
        }
        if !HISTORY_GATE.acquire() {
            return Err(Error::Busy);
        }
        let state = Arc::new(Mutex::new(HistoryResult {
            state: HistoryState::Pending,
            message: None,
        }));
        let shared = Arc::clone(&state);
        let root = root.to_owned();
        thread::Builder::new()
            .name("matinier-history".into())
            .spawn(move || {
                let (process, pipes) = match win::launch_history(&root, epoch) {
                    Ok(value) => value,
                    Err(Error::Cleanup) => {
                        lock(&shared).state = HistoryState::CleanupBlocked;
                        return;
                    }
                    Err(_) => {
                        lock(&shared).state = HistoryState::Failed;
                        HISTORY_GATE.release_confirmed();
                        return;
                    }
                };
                let (tx, rx) = mpsc::sync_channel(1);
                let writer = thread::spawn(move || {
                    let mut input = pipes.input;
                    let result = Writer::new(epoch).control(
                        &mut input,
                        &request,
                        Instant::now() + PIPE_LIMIT,
                    );
                    drop(input);
                    result
                });
                let reader = thread::spawn(move || {
                    let mut output = pipes.output;
                    let mut slot = [0; STDOUT_LINE_BYTES];
                    let result = match protocol::read_line(&mut output, &mut slot, |_| {}) {
                        Ok(Some(length)) => {
                            match crate::backend::text::receive(&slot[..length], epoch, 0) {
                                Ok(Some(message)) => Ok(message),
                                _ => Err(Error::Protocol),
                            }
                        }
                        _ => Err(Error::Pipe),
                    };
                    protocol::wipe(&mut slot);
                    let _ = tx.send(result);
                    drop((pipes.errors, pipes.requests, pipes.responses));
                });
                let mut boundary = HistoryIo {
                    process,
                    writer: Some(writer),
                    reader: Some(reader),
                    rx,
                    message: None,
                };
                let mut controller = HistoryController::new(Instant::now());
                loop {
                    controller.tick(Instant::now(), &mut boundary);
                    let current = controller.state();
                    if matches!(current, HistoryState::Available | HistoryState::Failed) {
                        let mut result = lock(&shared);
                        result.message = boundary.message.take();
                        result.state = current;
                        HISTORY_GATE.release_confirmed();
                        break;
                    }
                    {
                        let mut result = lock(&shared);
                        result.state = current;
                    }
                    if current == HistoryState::CleanupBlocked {
                        // Retain the Job and keep polling until actual tree and I/O exit.
                        boundary.cancel_io();
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            })
            .map_err(|_| {
                HISTORY_GATE.release_confirmed();
                Error::Launch
            })?;
        Ok(HistoryRequest(state))
    }

    // Status querying never asks the store to read a key.
    pub fn credential_status(&self) -> Result<CredentialStatus> {
        self.credentials
            .try_lock()
            .map(|manager| manager.status())
            .map_err(|_| Error::Busy)
    }

    pub fn start(
        &mut self,
        bundled_sidecar: &Path,
        epoch: Epoch,
        config: Connect,
    ) -> Result<StopRequest> {
        let mut global = HOST_RUN.try_lock().map_err(|_| Error::Busy)?;
        if global
            .as_ref()
            .is_some_and(|run| !run.released.load(Ordering::Acquire))
        {
            return Err(Error::Busy);
        }
        if let Some((request, thread)) = self.worker.as_ref() {
            if !request.0.released.load(Ordering::Acquire) || !thread.is_finished() {
                return Err(Error::Busy);
            }
        }
        if let Some((_, worker)) = self.worker.take() {
            worker.join().map_err(|_| Error::Cleanup)?;
        }
        if !bundled_sidecar.is_absolute() {
            return Err(Error::Launch);
        }
        if self.last_epoch == Some(epoch)
            || epoch == [0; 16]
            || global.as_ref().is_some_and(|run| run.epoch == epoch)
        {
            return Err(Error::Protocol);
        }
        self.next_child = self.next_child.checked_add(1).ok_or(Error::Launch)?;
        let child = self.next_child;
        let root = bundled_sidecar.to_owned();
        let intent = match config.intent() {
            Intent::Start => CredentialIntent::Start,
            Intent::Verify => CredentialIntent::Verify,
        };
        lock(&self.credentials)
            .begin(intent, epoch, child)
            .map_err(|_| Error::Credentials)?;
        self.last_epoch = Some(epoch);
        let control = StopRequest(Arc::new(RunControl {
            epoch,
            stop: AtomicU8::new(0),
            capture: Mutex::new(None),
            state: Mutex::new(RunState::Preparing),
            released: AtomicBool::new(false),
            stats: Mutex::new(TransportStats::default()),
            text: Mutex::new(crate::backend::text::Mailbox::default()),
            requests: Mutex::new(Controls::default()),
        }));
        *global = Some(Arc::clone(&control.0));
        let process_control = control.clone();
        let credentials = Arc::clone(&self.credentials);
        let created = thread::Builder::new()
            .name("matinier-sidecar".into())
            .spawn(move || {
                if process_control.0.stop.load(Ordering::Acquire) != 0 {
                    complete(
                        &credentials,
                        &process_control,
                        child,
                        epoch,
                        RunState::Cancelled,
                    );
                    return;
                }
                match win::launch(&root) {
                    Ok((process, pipes)) => supervise(
                        process,
                        pipes,
                        process_control,
                        credentials,
                        epoch,
                        child,
                        config,
                    ),
                    Err(error) => {
                        *lock(&process_control.0.state) = if error == Error::Cleanup {
                            RunState::CleanupBlocked
                        } else {
                            RunState::Failed(error)
                        };
                        if error != Error::Cleanup {
                            let _ = lock(&credentials).child_exited(child, epoch);
                            process_control.0.released.store(true, Ordering::Release);
                        }
                    }
                }
            });
        match created {
            Ok(worker) => {
                self.worker = Some((control.clone(), worker));
                Ok(control)
            }
            Err(_) => {
                let _ = lock(&self.credentials).child_exited(child, epoch);
                control.0.released.store(true, Ordering::Release);
                Err(Error::Launch)
            }
        }
    }

    pub fn setup_key(
        &mut self,
        input: &mut impl CredentialInput,
    ) -> std::result::Result<Change, CredentialError> {
        self.change_key(|store| store.setup(input, &mut Released))
    }

    pub fn replace_key(
        &mut self,
        input: &mut impl CredentialInput,
    ) -> std::result::Result<Change, CredentialError> {
        self.change_key(|store| store.replace(input, &mut Released))
    }

    pub fn delete_key(&mut self) -> std::result::Result<Change, CredentialError> {
        self.change_key(|store| store.delete(&mut Released))
    }

    fn change_key(
        &mut self,
        change: impl FnOnce(&mut Manager) -> std::result::Result<Change, CredentialError>,
    ) -> std::result::Result<Change, CredentialError> {
        self.stop_and_release()?;
        // Serialize actual store mutation with native run admission, including
        // a different command owner created while the old one was winding down.
        let gate = lock(&HOST_RUN);
        if gate
            .as_ref()
            .is_some_and(|run| !run.released.load(Ordering::Acquire))
        {
            return Err(CredentialError::StopFailed);
        }
        change(&mut lock(&self.credentials))
    }
}

struct HistoryResult {
    state: HistoryState,
    message: Option<crate::backend::text::Message>,
}
pub struct HistoryRequest(Arc<Mutex<HistoryResult>>);
impl HistoryRequest {
    pub fn state(&self) -> HistoryState {
        lock(&self.0).state
    }
    pub fn take(&self) -> Option<crate::backend::text::Message> {
        let mut result = lock(&self.0);
        if result.state != HistoryState::Available {
            return None;
        }
        result.state = HistoryState::Consumed;
        result.message.take()
    }
    pub fn clear_failure(&self) -> bool {
        let mut result = lock(&self.0);
        if result.state != HistoryState::Failed {
            return false;
        }
        result.state = HistoryState::Consumed;
        true
    }
}

struct HistoryIo {
    process: win::Process,
    writer: Option<JoinHandle<Result<()>>>,
    reader: Option<JoinHandle<()>>,
    rx: mpsc::Receiver<Result<crate::backend::text::Message>>,
    message: Option<crate::backend::text::Message>,
}
impl HistoryIo {
    fn cancel_io(&self) {
        if let Some(thread) = self.writer.as_ref() {
            let _ = unsafe { CancelSynchronousIo(HANDLE(thread.as_raw_handle())) };
        }
        if let Some(thread) = self.reader.as_ref() {
            let _ = unsafe { CancelSynchronousIo(HANDLE(thread.as_raw_handle())) };
        }
    }
}
impl HistoryBoundary for HistoryIo {
    fn send(&mut self) -> Result<()> {
        Ok(())
    }
    fn response(&mut self) -> Result<bool> {
        match self.rx.try_recv() {
            Ok(Ok(message)) => {
                self.message = Some(message);
                Ok(true)
            }
            Ok(Err(error)) => Err(error),
            Err(mpsc::TryRecvError::Empty) => Ok(false),
            Err(mpsc::TryRecvError::Disconnected) => Err(Error::Pipe),
        }
    }
    fn close_input(&mut self) {}
    fn terminate(&mut self) -> Result<()> {
        self.cancel_io();
        self.process.terminate()
    }
    fn exited(&mut self) -> bool {
        self.process.exited()
    }
    fn io_finished(&mut self) -> bool {
        self.writer.as_ref().is_some_and(JoinHandle::is_finished)
            && self.reader.as_ref().is_some_and(JoinHandle::is_finished)
    }
}

struct Released;
impl SessionStop for Released {
    fn stop_and_release(&mut self) -> std::result::Result<(), CredentialError> {
        Ok(())
    }
}

impl SessionStop for Host {
    fn stop_and_release(&mut self) -> std::result::Result<(), CredentialError> {
        if lock(&HOST_RUN).as_ref().is_some_and(|run| {
            !run.released.load(Ordering::Acquire)
                && self
                    .worker
                    .as_ref()
                    .is_none_or(|(owner, _)| !Arc::ptr_eq(run, &owner.0))
        }) {
            return Err(CredentialError::StopFailed);
        }
        if let Some((request, worker)) = self.worker.as_ref() {
            if !request.0.released.load(Ordering::Acquire) {
                request.cancel();
            }
            let until = Instant::now() + Duration::from_millis(2000);
            while !request.0.released.load(Ordering::Acquire) || !worker.is_finished() {
                if Instant::now() >= until {
                    return Err(CredentialError::StopFailed);
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
        if let Some((_, worker)) = self.worker.take() {
            worker.join().map_err(|_| CredentialError::StopFailed)?;
        }
        Ok(())
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some((request, _)) = self.worker.as_ref() {
            request.cancel();
        }
    }
}

#[derive(Default)]
struct Work {
    controls: Controls<Control>,
    audio: Option<NormalizedFrame>,
    closed: bool,
}
#[derive(Default)]
struct Signals {
    writer: Mutex<Option<Instant>>,
    stdout: Mutex<Option<Instant>>,
    credential_io: Mutex<Option<Instant>>,
    credential_partial: Mutex<Option<Instant>>,
    credential_armed: AtomicBool,
    source_released: AtomicBool,
    translation_released: AtomicBool,
    credential_pending: AtomicBool,
    failure: Mutex<Option<Error>>,
    stderr_bytes: AtomicU64,
}

struct Io {
    work: Arc<(Mutex<Work>, Condvar)>,
    signals: Arc<Signals>,
    threads: [Option<JoinHandle<()>>; 4],
    replies: mpsc::Receiver<Reply>,
}

impl Io {
    fn new(
        pipes: win::Pipes,
        epoch: Epoch,
        child: u64,
        credentials: Arc<Mutex<Manager>>,
        control: StopRequest,
        translation_enabled: bool,
    ) -> Self {
        let work = Arc::new((Mutex::new(Work::default()), Condvar::new()));
        let signals = Arc::new(Signals::default());
        let (tx, replies) = mpsc::sync_channel(8);
        let win::Pipes {
            input,
            output,
            errors,
            requests,
            responses,
        } = pipes;
        let writer = spawn(Arc::clone(&signals), {
            let work = Arc::clone(&work);
            let signals = Arc::clone(&signals);
            let control = control.clone();
            move || write_worker(input, work, signals, epoch, control)
        });
        let reader = spawn(Arc::clone(&signals), {
            let signals = Arc::clone(&signals);
            let control = control.clone();
            move || read_worker(output, tx, signals, epoch, control)
        });
        let errors = spawn(Arc::clone(&signals), {
            let signals = Arc::clone(&signals);
            move || errors_worker(errors, signals)
        });
        let key = spawn(Arc::clone(&signals), {
            let signals = Arc::clone(&signals);
            move || {
                credential_worker(
                    requests,
                    responses,
                    epoch,
                    child,
                    credentials,
                    control,
                    signals,
                    translation_enabled,
                )
            }
        });
        let threads = [writer, reader, errors, key];
        if threads.iter().any(Option::is_none) {
            *lock(&signals.failure) = Some(Error::Launch);
        }
        Self {
            work,
            signals,
            threads,
            replies,
        }
    }

    fn control(&self, command: Control) -> Result<()> {
        let mut work = lock(&self.work.0);
        if work.closed {
            return Err(Error::Pipe);
        }
        work.controls.push(command)?;
        self.work.1.notify_one();
        Ok(())
    }

    fn offer(&self, frame: NormalizedFrame) -> Result<()> {
        let mut work = lock(&self.work.0);
        if work.closed || work.audio.is_some() {
            return Err(Error::QueueFull);
        }
        work.audio = Some(frame);
        self.work.1.notify_one();
        Ok(())
    }

    fn close_input(&self) {
        let mut work = lock(&self.work.0);
        work.closed = true;
        work.controls.clear();
        work.audio = None;
        self.work.1.notify_one();
    }

    fn cancel_control(&self, device_changed: bool) {
        let mut work = lock(&self.work.0);
        work.controls.clear();
        work.audio = None;
        if !work.closed {
            let _ = work.controls.push(if device_changed {
                Control::CancelDevice
            } else {
                Control::Cancel
            });
        }
        self.work.1.notify_one();
    }

    fn cancel_io(&self) {
        self.close_input();
        for thread in self.threads.iter().flatten() {
            if !thread.is_finished() {
                let _ = unsafe { CancelSynchronousIo(HANDLE(thread.as_raw_handle())) };
            }
        }
    }

    fn done(&mut self) -> bool {
        for slot in &mut self.threads {
            if slot.as_ref().is_some_and(JoinHandle::is_finished) {
                let _ = slot.take().unwrap().join();
            }
        }
        self.threads.iter().all(Option::is_none)
    }

    fn watchdog(&self, now: Instant) -> Result<()> {
        if let Some(error) = *lock(&self.signals.failure) {
            return Err(error);
        }
        for alarm in [
            &self.signals.writer,
            &self.signals.stdout,
            &self.signals.credential_io,
            &self.signals.credential_partial,
        ] {
            if lock(alarm).is_some_and(|limit| now >= limit) {
                return Err(Error::Deadline);
            }
        }
        Ok(())
    }
}

fn spawn(
    signals: Arc<Signals>,
    work: impl FnOnce() -> Result<()> + Send + 'static,
) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .spawn(move || {
            if let Err(error) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .unwrap_or(Err(Error::Pipe))
            {
                let mut fault = lock(&signals.failure);
                if fault.is_none() {
                    *fault = Some(error);
                }
            }
        })
        .ok()
}

enum WriteWork {
    Control(Control),
    Audio(NormalizedFrame),
}

fn write_worker(
    mut wire: std::fs::File,
    work: Arc<(Mutex<Work>, Condvar)>,
    signals: Arc<Signals>,
    epoch: Epoch,
    control: StopRequest,
) -> Result<()> {
    let mut writer = Writer::new(epoch);
    let mut clock = QpcClock::new().map_err(|_| Error::Clock)?;
    loop {
        let mut pending = lock(&work.0);
        let next = loop {
            if pending.closed {
                return Ok(());
            }
            if let Some(control) = pending.controls.pop() {
                break WriteWork::Control(control);
            }
            if let Some(frame) = pending.audio.take() {
                break WriteWork::Audio(frame);
            }
            pending = work
                .1
                .wait(pending)
                .unwrap_or_else(|error| error.into_inner());
        };
        drop(pending);
        let deadline = Instant::now() + PIPE_LIMIT;
        *lock(&signals.writer) = Some(deadline);
        match next {
            WriteWork::Control(control) => writer.control(&mut wire, &control, deadline)?,
            WriteWork::Audio(frame) => {
                writer.audio_guarded(&mut wire, frame, &mut clock, deadline, || {
                    control.0.stop.load(Ordering::Acquire) != 2
                        && lock(&control.0.capture)
                            .as_ref()
                            .is_some_and(|run| !matches!(run.status(), CaptureStatus::Invalid(_)))
                })?
            }
        }
        *lock(&signals.writer) = None;
    }
}

fn read_worker(
    mut wire: std::fs::File,
    send: mpsc::SyncSender<Reply>,
    signals: Arc<Signals>,
    epoch: Epoch,
    control: StopRequest,
) -> Result<()> {
    let mut sequence = 0;
    struct Line([u8; STDOUT_LINE_BYTES]);
    impl Drop for Line {
        fn drop(&mut self) {
            protocol::wipe(&mut self.0);
        }
    }
    let mut slot = Line([0; STDOUT_LINE_BYTES]);
    while let Some(length) = protocol::read_line(&mut wire, &mut slot.0, |alarm| {
        *lock(&signals.stdout) = alarm
    })? {
        if let Some(message) = crate::backend::text::receive(&slot.0[..length], epoch, sequence)? {
            lock(&control.0.text).put(message);
            protocol::wipe(&mut slot.0[..length]);
            sequence += 1;
            continue;
        }
        let reply = protocol::reply(&slot.0[..length], epoch, sequence);
        if matches!(
            reply,
            Ok(Reply::Error(
                protocol::Failure::FinalSnapshotRequired | protocol::Failure::SnapshotStale
            ))
        ) {
            lock(&control.0.text).snapshot_required = true;
            protocol::wipe(&mut slot.0[..length]);
            sequence += 1;
            continue;
        }
        protocol::wipe(&mut slot.0[..length]);
        send.try_send(reply?).map_err(|_| Error::QueueFull)?;
        sequence += 1;
    }
    Err(Error::Pipe)
}

fn errors_worker(mut wire: std::fs::File, signals: Arc<Signals>) -> Result<()> {
    let mut scratch = [0; 256];
    loop {
        let result = wire.read(&mut scratch).map_err(|_| Error::Pipe);
        protocol::wipe(&mut scratch);
        let size = result?;
        if size == 0 {
            return Ok(());
        }
        if signals
            .stderr_bytes
            .fetch_add(size as u64, Ordering::Relaxed)
            + size as u64
            > 4096
        {
            return Err(Error::Protocol);
        }
    }
}

fn credential_worker(
    mut requests: std::fs::File,
    mut responses: std::fs::File,
    epoch: Epoch,
    child: u64,
    credentials: Arc<Mutex<Manager>>,
    control: StopRequest,
    signals: Arc<Signals>,
    translation_enabled: bool,
) -> Result<()> {
    while let Some(message) = read_timed_message(&mut requests, child, epoch, |alarm| {
        *lock(&signals.credential_partial) = alarm
    })? {
        let (delivery, purpose) = match message {
            ChildMessage::Request(request) => (true, request.purpose),
            ChildMessage::Done(request) => (false, request.purpose),
        };
        let translation = matches!(
            purpose,
            Purpose::TranslationConnect | Purpose::VerifyTranslation | Purpose::TranslationRequest
        );
        if !signals.credential_armed.load(Ordering::Acquire)
            || (translation
                && (!translation_enabled || !signals.source_released.load(Ordering::Acquire)))
            || delivery == signals.credential_pending.load(Ordering::Acquire)
        {
            return Err(Error::Credentials);
        }
        if delivery {
            *lock(&signals.credential_io) = Some(Instant::now() + Duration::from_millis(5000));
        }
        let mut manager = lock(&credentials);
        let step = dispatch(&mut manager, &mut responses, message, || {
            let stop = control.0.stop.load(Ordering::Acquire);
            stop == 0 || (stop == 1 && purpose == Purpose::TranslationRequest)
        })?;
        match step {
            ChannelStep::Delivered => {
                signals.credential_pending.store(true, Ordering::Release);
            }
            ChannelStep::Rejected | ChannelStep::Released => {
                if step == ChannelStep::Released {
                    let released = if translation {
                        &signals.translation_released
                    } else {
                        &signals.source_released
                    };
                    released.store(true, Ordering::Release);
                }
                signals.credential_pending.store(false, Ordering::Release);
                *lock(&signals.credential_io) = None;
            }
        }
    }
    Err(Error::Pipe)
}

struct NativeTeardown<'a> {
    process: &'a win::Process,
    io: &'a mut Io,
    stop: &'a StopRequest,
}
impl Teardown for NativeTeardown<'_> {
    fn seal_capture(&mut self) {
        self.stop.cancel();
    }
    fn try_cancel_control(&mut self) {
        self.io.cancel_control(false);
    }
    fn try_device_cancel(&mut self) {
        self.io.cancel_control(true);
    }
    fn cancel_io(&mut self) {
        self.io.cancel_io();
    }
    fn terminate_job(&mut self) -> Result<()> {
        self.process.terminate()
    }
    fn tree_exited(&mut self) -> bool {
        self.process.exited()
    }
    fn audio_released(&mut self) -> bool {
        capture_released(self.stop) && self.io.done()
    }
}

fn capture_released(stop: &StopRequest) -> bool {
    let mut raw = lock(&stop.0.capture);
    if let Some(run) = raw.as_mut() {
        match run.join_if_finished() {
            Ok(false) | Err(AudioError::StopFailed) => return false,
            Ok(true) | Err(_) => {
                *raw = None;
            }
        }
    }
    true
}

struct Runtime<'a> {
    boundary: NativeTeardown<'a>,
    credentials: &'a Mutex<Manager>,
    clock: QpcClock,
    epoch: Epoch,
    child: u64,
}

impl Teardown for Runtime<'_> {
    fn seal_capture(&mut self) {
        self.boundary.seal_capture();
    }
    fn try_cancel_control(&mut self) {
        self.boundary.try_cancel_control();
    }
    fn try_device_cancel(&mut self) {
        self.boundary.try_device_cancel();
    }
    fn cancel_io(&mut self) {
        self.boundary.cancel_io();
    }
    fn terminate_job(&mut self) -> Result<()> {
        self.boundary.terminate_job()
    }
    fn tree_exited(&mut self) -> bool {
        self.boundary.tree_exited()
    }
    fn audio_released(&mut self) -> bool {
        self.boundary.audio_released()
    }
}

impl ParentRuntime for Runtime<'_> {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn qpc(&mut self) -> Result<(i64, i64)> {
        Ok((
            self.clock.frequency(),
            self.clock.raw_ticks().map_err(|_| Error::Clock)?,
        ))
    }

    fn receive(&mut self) -> Option<Reply> {
        self.boundary.io.replies.try_recv().ok()
    }
    fn control(&mut self, command: Control) -> Result<()> {
        self.boundary.io.control(command)
    }
    fn credentials_arm(&mut self) {
        self.boundary
            .io
            .signals
            .credential_armed
            .store(true, Ordering::Release);
    }

    fn providers_admitted(&mut self, verify: bool, translation: Translation) -> Result<bool> {
        let signals = &self.boundary.io.signals;
        if !signals.source_released.load(Ordering::Acquire)
            || signals.credential_pending.load(Ordering::Acquire)
            || (translation == Translation::Ready
                && !signals.translation_released.load(Ordering::Acquire))
        {
            return Ok(false);
        }
        if verify {
            return Ok(true);
        }
        let Ok(mut manager) = self.credentials.try_lock() else {
            return Ok(false);
        };
        if manager.expire_due() {
            return Err(Error::Credentials);
        }
        if manager.next_deadline().is_some() {
            return Ok(false);
        }
        manager
            .mark_listening(self.child, self.epoch)
            .map_err(|_| Error::Credentials)?;
        Ok(true)
    }

    fn capture_start(&mut self, epoch: Epoch) -> Result<()> {
        let mut capture = lock(&self.boundary.stop.0.capture);
        if self.boundary.stop.0.stop.load(Ordering::Acquire) != 0 {
            return Err(Error::Capture);
        }
        *capture = Some(
            NativeCapture::start(StartRequest {
                epoch,
                user_started: true,
                source_ready: true,
            })
            .map_err(capture_error)?,
        );
        Ok(())
    }
    fn capture_stop(&mut self) {
        if let Some(run) = lock(&self.boundary.stop.0.capture).as_ref() {
            run.stop();
        }
    }
    fn capture_running(&mut self) -> Result<bool> {
        match lock(&self.boundary.stop.0.capture)
            .as_ref()
            .map(NativeRun::status)
        {
            Some(CaptureStatus::Invalid(error)) => Err(capture_error(error)),
            Some(CaptureStatus::Active) => Ok(true),
            _ => Ok(false),
        }
    }
    fn capture_finished(&mut self) -> Result<bool> {
        lock(&self.boundary.stop.0.capture)
            .as_mut()
            .map_or(Ok(true), |run| {
                run.join_if_finished().map_err(capture_error)
            })
    }
    fn frame(&mut self) -> Result<Option<NormalizedFrame>> {
        lock(&self.boundary.stop.0.capture)
            .as_mut()
            .map_or(Ok(None), |run| {
                run.next_frame(&mut self.clock).map_err(capture_error)
            })
    }

    fn offer(&mut self, frame: NormalizedFrame) -> Result<()> {
        self.boundary.io.offer(frame)
    }

    fn watchdog(&mut self, now: Instant) -> Result<()> {
        while let Some(request) = lock(&self.boundary.stop.0.requests).pop() {
            self.boundary.io.control(request)?;
        }
        self.boundary.io.watchdog(now)?;
        if let Ok(mut manager) = self.credentials.try_lock() {
            if manager.expire_due() {
                return Err(Error::Credentials);
            }
        }
        Ok(())
    }

    fn root_exited(&mut self) -> bool {
        self.boundary.process.root_exited()
    }
    fn close_input(&mut self) {
        self.boundary.io.close_input();
    }
    fn observe_credit(&mut self, credit: &Credit) {
        let io = &self.boundary.io;
        *lock(&self.boundary.stop.0.stats) = TransportStats {
            acknowledgements: credit.acknowledged,
            last_credit_100ns: credit.last_latency_100ns,
            max_credit_100ns: credit.max_latency_100ns,
            audio_high_water: credit.high_water,
            control_high_water: lock(&io.work.0).controls.high_water,
            stderr_bytes: io.signals.stderr_bytes.load(Ordering::Relaxed),
        };
    }
}

fn capture_error(error: AudioError) -> Error {
    match error {
        AudioError::DeviceChanged | AudioError::DeviceInvalidated => Error::DeviceChanged,
        _ => Error::Audio(error),
    }
}

fn supervise(
    process: win::Process,
    pipes: win::Pipes,
    control: StopRequest,
    credentials: Arc<Mutex<Manager>>,
    epoch: Epoch,
    child: u64,
    config: Connect,
) {
    let mut io = Io::new(
        pipes,
        epoch,
        child,
        Arc::clone(&credentials),
        control.clone(),
        config.has_translation(),
    );
    let mut boundary = NativeTeardown {
        process: &process,
        io: &mut io,
        stop: &control,
    };
    let Ok(clock) = QpcClock::new() else {
        use super::{StopBarrier, StopState};
        let mut failed = StopBarrier::begin(Instant::now(), true, &mut boundary);
        loop {
            let state = failed.poll(Instant::now(), &mut boundary);
            if matches!(state, StopState::Confirmed { .. }) {
                complete(
                    &credentials,
                    &control,
                    child,
                    epoch,
                    RunState::Failed(Error::Clock),
                );
                return;
            }
            if state == StopState::Blocked {
                *lock(&control.0.state) = RunState::CleanupBlocked;
            }
            thread::sleep(Duration::from_millis(2));
        }
    };
    let mut runtime = Runtime {
        boundary,
        credentials: &credentials,
        clock,
        epoch,
        child,
    };
    let mut controller = Controller::new(epoch, config);
    loop {
        let request = match control.0.stop.load(Ordering::Acquire) {
            0 => StopIntent::None,
            1 => StopIntent::Graceful,
            _ => StopIntent::Cancel,
        };
        controller.tick(&mut runtime, request);
        *lock(&control.0.state) = controller.state();
        if controller.release_confirmed() {
            complete(&credentials, &control, child, epoch, controller.state());
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn complete(
    credentials: &Mutex<Manager>,
    control: &StopRequest,
    child: u64,
    epoch: Epoch,
    state: RunState,
) {
    if lock(credentials).child_exited(child, epoch).is_err() {
        *lock(&control.0.state) = RunState::CleanupBlocked;
    } else {
        *lock(&control.0.state) = state;
        control.0.released.store(true, Ordering::Release);
    }
}
