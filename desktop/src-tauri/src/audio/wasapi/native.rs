use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{NonNull, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, E_NOINTERFACE, HANDLE, PROPERTYKEY, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RAW_MODE_UNSUPPORTED, AUDCLNT_E_RESOURCES_INVALIDATED,
    AUDCLNT_E_SERVICE_NOT_RUNNING,
    AUDCLNT_S_BUFFER_EMPTY, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMOPTIONS_RAW, AudioCategory_Other,
    AudioClientProperties, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
    IAudioCaptureClient, IAudioClient, IAudioClient2, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, PKEY_AudioEngine_DeviceFormat,
    PKEY_AudioEngine_OEMFormat, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PropVariantClear, PropVariantToString,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY, PowerRegisterSuspendResumeNotification,
    PowerUnregisterSuspendResumeNotification,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};
use windows::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMECRITICAL, PBT_APMRESUMESUSPEND,
    PBT_APMSUSPEND,
};
use windows::core::{GUID, HRESULT, Interface, PCWSTR, implement};

use super::*;
use crate::audio::clock::QpcClock;
use crate::audio::format::SampleKind;
use crate::audio::timeline::NormalizedFrame;
use crate::contract::RAW_POOL_SLOTS;

static NATIVE_EPOCH: Mutex<Option<Weak<EpochState>>> = Mutex::new(None);
const POLL_SHUTDOWN_MS: u32 = 100;

pub struct NativeCapture;

impl NativeCapture {
    /// Starts only on explicit user intent and source Provider readiness.
    /// Construction itself has no device or COM side effects.
    pub fn start(request: StartRequest) -> AudioResult<NativeRun> {
        let control = CaptureControl::new(request)?;
        {
            let mut previous = lock(&NATIVE_EPOCH);
            if previous.as_ref().and_then(Weak::upgrade).is_some() {
                return Err(AudioError::NotReady);
            }
            *previous = Some(Arc::downgrade(&control.shared.epoch));
        }
        let wake = Arc::new(Wake {
            control,
            command: Event::new(true)?,
            label: Mutex::new(None),
            started: AtomicBool::new(false),
        });
        let thread_wake = Arc::clone(&wake);
        let worker = thread::Builder::new()
            .name("matinier-wasapi".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| capture(&thread_wake)))
                    .unwrap_or(Err(AudioError::CaptureFailed));
                if let Err(error) = result {
                    thread_wake.fail(error);
                }
                result
            })
            .map_err(|_| AudioError::CaptureFailed)?;
        Ok(NativeRun {
            wake,
            worker: Some(worker),
            exit: None,
        })
    }

    /// One explicit UI query, e.g. after a device-change stop. Never opens an audio client.
    pub fn default_endpoint_label() -> AudioResult<String> {
        thread::Builder::new()
            .name("matinier-endpoint-label".into())
            .spawn(|| {
                let _apartment = Apartment::enter()?;
                let enumerator = enumerator()?;
                let endpoint = default_render(&enumerator)?;
                Ok(friendly_name(&endpoint))
            })
            .map_err(|_| AudioError::CaptureFailed)?
            .join()
            .map_err(|_| AudioError::CaptureFailed)?
    }
}

pub struct NativeRun {
    wake: Arc<Wake>,
    worker: Option<JoinHandle<AudioResult<()>>>,
    exit: Option<AudioResult<()>>,
}

impl NativeRun {
    pub fn status(&self) -> CaptureStatus {
        let status = self.wake.control.status();
        if status == CaptureStatus::Active && !self.wake.started.load(Ordering::Acquire) {
            CaptureStatus::Preparing
        } else {
            status
        }
    }
    pub fn endpoint_label(&self) -> Option<String> {
        lock(&self.wake.label).clone()
    }

    pub fn stop(&self) {
        self.wake.control.stop();
        self.wake.command.signal();
    }

    pub fn cancel(&self) {
        self.wake.fail(AudioError::EpochClosed);
    }
    pub fn next_frame(&self, clock: &mut impl AudioClock) -> AudioResult<Option<NormalizedFrame>> {
        let result = self.wake.control.next_frame(clock);
        if let Err(error) = result {
            self.wake.fail(error);
        }
        result
    }

    /// Non-blocking poll. The host must observe completion before starting
    /// again. The claim also lasts as long as an old frame loan.
    pub fn join_if_finished(&mut self) -> AudioResult<bool> {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return Ok(false);
        }
        if let Some(worker) = self.worker.take() {
            self.exit = Some(worker.join().unwrap_or(Err(AudioError::CaptureFailed)));
        }
        self.exit.unwrap_or(Ok(())).map(|_| true)
    }
}

impl Drop for NativeRun {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Wake {
    control: CaptureControl,
    command: Event,
    label: Mutex<Option<String>>,
    started: AtomicBool,
}

impl Wake {
    fn fail(&self, error: AudioError) {
        self.control.invalidate(error);
        self.command.signal();
    }

    fn notice(&self, notice: DeviceNotice) {
        self.control
            .device_notice(self.control.shared.epoch.epoch(), notice);
        if matches!(self.control.status(), CaptureStatus::Invalid(_)) {
            self.command.signal();
        }
    }
}

struct Event(HANDLE);
impl Event {
    fn new(manual_reset: bool) -> AudioResult<Self> {
        unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }
            .map(Self)
            .map_err(|_| AudioError::CaptureFailed)
    }

    fn signal(&self) {
        // The capture owner also checks the gate on its bounded wait.
        let _ = unsafe { SetEvent(self.0) };
    }
}
// These are kernel event handles, valid until the last owning Event is dropped.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}
impl Drop for Event {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct Apartment;
impl Apartment {
    fn enter() -> AudioResult<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|_| AudioError::CaptureFailed)?;
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct TaskMem<T>(NonNull<T>);
impl<T> TaskMem<T> {
    fn new(pointer: *mut T) -> AudioResult<Self> {
        NonNull::new(pointer)
            .map(Self)
            .ok_or(AudioError::CaptureFailed)
    }
}
impl<T> Drop for TaskMem<T> {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.as_ptr().cast())) };
    }
}

struct Property(PROPVARIANT);
impl Drop for Property {
    fn drop(&mut self) {
        let _ = unsafe { PropVariantClear(&mut self.0) };
    }
}

fn enumerator() -> AudioResult<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(|error| native_error(error.code()))
}

fn default_render(enumerator: &IMMDeviceEnumerator) -> AudioResult<IMMDevice> {
    unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|error| {
        if error.code() == HRESULT::from_win32(1168) {
            AudioError::NoEndpoint
        } else {
            native_error(error.code())
        }
    })
}

fn device_id(device: &IMMDevice) -> AudioResult<Box<[u16]>> {
    let raw = unsafe { device.GetId() }.map_err(|error| native_error(error.code()))?;
    let owned = TaskMem::new(raw.0)?;
    let pointer = PCWSTR(owned.0.as_ptr());
    let text = unsafe { pointer.as_wide() };
    if text.is_empty() || text.len() > 2048 {
        return Err(AudioError::CaptureFailed);
    }
    Ok(text.into())
}

fn friendly_name(device: &IMMDevice) -> String {
    let name = (|| -> windows::core::Result<String> {
        let store = unsafe { device.OpenPropertyStore(STGM_READ) }?;
        let property = Property(unsafe { store.GetValue(&PKEY_Device_FriendlyName) }?);
        let mut units = [0_u16; 256];
        unsafe { PropVariantToString(&property.0, &mut units) }?;
        Ok(
            char::decode_utf16(units.into_iter().take_while(|unit| *unit != 0))
                .map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER))
                .filter(|ch| !ch.is_control())
                .take(128)
                .collect(),
        )
    })();
    match name {
        Ok(value) if !value.trim().is_empty() => value,
        _ => "默认播放设备".into(),
    }
}

#[implement(IMMNotificationClient)]
struct Notifications {
    id: Box<[u16]>,
    wake: Arc<Wake>,
}

impl Notifications_Impl {
    fn matches(&self, id: &PCWSTR) -> bool {
        !id.is_null() && unsafe { id.as_wide() == &*self.id }
    }
}

impl IMMNotificationClient_Impl for Notifications_Impl {
    fn OnDeviceStateChanged(&self, id: &PCWSTR, state: DEVICE_STATE) -> windows::core::Result<()> {
        if state != DEVICE_STATE_ACTIVE && self.matches(id) {
            self.wake.notice(DeviceNotice::CurrentDeviceDisabled);
        }
        Ok(())
    }
    fn OnDeviceAdded(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, id: &PCWSTR) -> windows::core::Result<()> {
        if self.matches(id) {
            self.wake.notice(DeviceNotice::CurrentDeviceDisabled);
        }
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        id: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            self.wake.notice(DeviceNotice::DefaultChanged {
                render_console: true,
                same_id: self.matches(id),
            });
        }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, id: &PCWSTR, key: &PROPERTYKEY) -> windows::core::Result<()> {
        if (*key == PKEY_AudioEngine_DeviceFormat || *key == PKEY_AudioEngine_OEMFormat)
            && self.matches(id)
        {
            self.wake.notice(DeviceNotice::CurrentFormatChanged);
        }
        Ok(())
    }
}

struct EndpointWatch<'a> {
    enumerator: &'a IMMDeviceEnumerator,
    callback: Option<IMMNotificationClient>,
}
impl EndpointWatch<'_> {
    fn close(&mut self) -> AudioResult<()> {
        if let Some(callback) = self.callback.take() {
            unsafe {
                self.enumerator
                    .UnregisterEndpointNotificationCallback(&callback)
            }
            .map_err(|_| AudioError::StopFailed)?;
        }
        Ok(())
    }
}
impl Drop for EndpointWatch<'_> {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

// Pass an opaque numeric token, not a pointer that a stale callback could dereference.
static POWER_TOKEN: AtomicUsize = AtomicUsize::new(1);
static POWER_OWNER: Mutex<Option<(usize, Weak<Wake>)>> = Mutex::new(None);

struct PowerWatch {
    handle: Option<HPOWERNOTIFY>,
    token: usize,
}
impl PowerWatch {
    fn register(wake: &Arc<Wake>) -> AudioResult<Self> {
        let token = POWER_TOKEN.fetch_add(1, Ordering::Relaxed);
        *lock(&POWER_OWNER) = Some((token, Arc::downgrade(wake)));
        let mut params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(power_notice),
            Context: token as *mut c_void,
        };
        let mut handle = null_mut();
        let result = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                HANDLE((&mut params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast()),
                &mut handle,
            )
        };
        if result.0 != 0 {
            *lock(&POWER_OWNER) = None;
            return Err(AudioError::CaptureFailed);
        }
        Ok(Self {
            handle: Some(HPOWERNOTIFY(handle as isize)),
            token,
        })
    }

    fn close(&mut self) -> AudioResult<()> {
        {
            let mut owner = lock(&POWER_OWNER);
            if owner
                .as_ref()
                .is_some_and(|(token, _)| *token == self.token)
            {
                *owner = None;
            }
        }
        if let Some(handle) = self.handle.take() {
            if unsafe { PowerUnregisterSuspendResumeNotification(handle) }.0 != 0 {
                return Err(AudioError::StopFailed);
            }
        }
        Ok(())
    }
}
impl Drop for PowerWatch {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

unsafe extern "system" fn power_notice(context: *const c_void, kind: u32, _: *const c_void) -> u32 {
    if matches!(
        kind,
        PBT_APMSUSPEND | PBT_APMRESUMESUSPEND | PBT_APMRESUMECRITICAL | PBT_APMRESUMEAUTOMATIC
    ) {
        let wake = lock(&POWER_OWNER)
            .as_ref()
            .filter(|(token, _)| *token == context as usize)
            .and_then(|(_, owner)| owner.upgrade());
        if let Some(wake) = wake {
            wake.notice(DeviceNotice::PowerInterrupted);
        }
    }
    0
}

fn native_error(code: HRESULT) -> AudioError {
    if code == AUDCLNT_E_DEVICE_INVALIDATED || code == AUDCLNT_E_RESOURCES_INVALIDATED {
        AudioError::DeviceInvalidated
    } else if code == AUDCLNT_E_SERVICE_NOT_RUNNING {
        AudioError::ServiceInterrupted
    } else {
        AudioError::CaptureFailed
    }
}

fn loopback_error(error: windows::core::Error) -> AudioError {
    match error.code() {
        E_NOINTERFACE | AUDCLNT_E_RAW_MODE_UNSUPPORTED => AudioError::LoopbackInterfaceUnavailable,
        code => native_error(code),
    }
}

fn open_loopback(
    endpoint: &IMMDevice,
    available: &Event,
    use_raw: bool,
) -> AudioResult<(IAudioClient, IAudioCaptureClient, InputFormat)> {
    let audio: IAudioClient = if use_raw {
        let client: IAudioClient2 = unsafe { endpoint.Activate(CLSCTX_ALL, None) }
            .map_err(loopback_error)?;
        let properties = AudioClientProperties {
            cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
            bIsOffload: false.into(),
            eCategory: AudioCategory_Other,
            Options: AUDCLNT_STREAMOPTIONS_RAW,
        };
        unsafe { client.SetClientProperties(&properties) }.map_err(loopback_error)?;
        // IAudioClient2 inherits these methods. Reuse its vtable without querying
        // IAudioClient from a device that may have just rejected that interface.
        (*client).clone()
    } else {
        unsafe { endpoint.Activate(CLSCTX_ALL, None) }.map_err(loopback_error)?
    };
    let raw = TaskMem::new(unsafe { audio.GetMixFormat() }.map_err(loopback_error)?)?;
    let format = input_format(&raw)?;
    unsafe {
        audio.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            0,
            0,
            raw.0.as_ptr(),
            None,
        )
    }
    .map_err(loopback_error)?;
    unsafe { audio.SetEventHandle(available.0) }.map_err(loopback_error)?;
    let client = unsafe { audio.GetService::<IAudioCaptureClient>() }.map_err(loopback_error)?;
    Ok((audio, client, format))
}

fn input_format(raw: &TaskMem<WAVEFORMATEX>) -> AudioResult<InputFormat> {
    const PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
    const FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
    let base = unsafe { raw.0.as_ptr().read_unaligned() };
    let (kind, mask) = match base.wFormatTag {
        1 if base.wBitsPerSample == 16 => (SampleKind::Pcm16, 0),
        3 if base.wBitsPerSample == 32 => (SampleKind::Float32, 0),
        0xfffe if base.cbSize >= 22 => {
            let extended = unsafe {
                raw.0
                    .as_ptr()
                    .cast::<WAVEFORMATEXTENSIBLE>()
                    .read_unaligned()
            };
            let valid = unsafe { extended.Samples.wValidBitsPerSample };
            let subtype = extended.SubFormat;
            let kind = match (subtype, base.wBitsPerSample, valid) {
                (PCM, 16, 16) => SampleKind::Pcm16,
                (FLOAT, 32, 32) => SampleKind::Float32,
                _ => return Err(AudioError::UnsupportedFormat),
            };
            if extended.dwChannelMask == 0 {
                return Err(AudioError::UnsupportedFormat);
            }
            (kind, extended.dwChannelMask)
        }
        _ => return Err(AudioError::UnsupportedFormat),
    };
    if u64::from(base.nAvgBytesPerSec)
        != u64::from(base.nSamplesPerSec) * u64::from(base.nBlockAlign)
    {
        return Err(AudioError::UnsupportedFormat);
    }
    InputFormat::new(
        base.nSamplesPerSec as usize,
        base.nChannels as usize,
        kind,
        mask,
        base.nBlockAlign as usize,
    )
}

struct Driver {
    client: IAudioCaptureClient,
    data: *mut u8,
    bytes: usize,
    block_align: usize,
}

impl PacketSource for Driver {
    fn acquire(&mut self) -> AudioResult<Option<PacketInfo>> {
        let mut info = PacketInfo {
            frames: 0,
            position: 0,
            qpc_100ns: 0,
            flags: 0,
        };
        self.data = null_mut();
        self.bytes = 0;
        // The Result<()> wrapper loses AUDCLNT_S_BUFFER_EMPTY. Observe the
        // HRESULT first so only a real successful loan reaches ReleaseBuffer.
        let result = unsafe {
            (self.client.vtable().GetBuffer)(
                self.client.as_raw(),
                &mut self.data,
                &mut info.frames,
                &mut info.flags,
                &mut info.position,
                &mut info.qpc_100ns,
            )
        };
        if result == AUDCLNT_S_BUFFER_EMPTY {
            return Ok(None);
        }
        if result.is_err() {
            return Err(native_error(result));
        }
        self.bytes = info.frames as usize * self.block_align;
        Ok(Some(info))
    }

    fn bytes(&self, length: usize) -> AudioResult<&[u8]> {
        if self.data.is_null() || length != self.bytes {
            return Err(AudioError::Truncated);
        }
        // The packet guard holds the client. SILENT never calls this method.
        Ok(unsafe { std::slice::from_raw_parts(self.data, length) })
    }

    fn release(&mut self, frames: u32) -> AudioResult<()> {
        self.data = null_mut();
        self.bytes = 0;
        unsafe { self.client.ReleaseBuffer(frames) }.map_err(|_| AudioError::ReleaseFailed)
    }
}

struct Started<'a>(&'a IAudioClient, bool);
impl Started<'_> {
    fn stop(&mut self) -> AudioResult<()> {
        if std::mem::replace(&mut self.1, false) {
            unsafe { self.0.Stop() }.map_err(|_| AudioError::StopFailed)?;
        }
        Ok(())
    }
}
impl Drop for Started<'_> {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn capture(wake: &Arc<Wake>) -> AudioResult<()> {
    {
        let mut state = lock(&wake.control.shared.epoch.status);
        if *state == CaptureStatus::Stopping {
            *state = CaptureStatus::Stopped;
            return Ok(());
        }
        if let CaptureStatus::Invalid(error) = *state {
            return Err(error);
        }
    }
    let _apartment = Apartment::enter()?;
    let enumerator = enumerator()?;
    let endpoint = default_render(&enumerator)?;
    let id = device_id(&endpoint)?;
    let callback: IMMNotificationClient = Notifications {
        id: id.clone(),
        wake: Arc::clone(wake),
    }
    .into();
    unsafe { enumerator.RegisterEndpointNotificationCallback(&callback) }
        .map_err(|error| native_error(error.code()))?;
    let mut watch = EndpointWatch {
        enumerator: &enumerator,
        callback: Some(callback),
    };
    let mut power = PowerWatch::register(wake)?;
    // One binding recheck closes the enumerate/register race. The run then
    // relies on notifications and never polls or changes the role.
    if device_id(&default_render(&enumerator)?)? != id {
        return Err(AudioError::DeviceChanged);
    }
    wake.control.shared.epoch.check()?;
    *lock(&wake.label) = Some(friendly_name(&endpoint));
    let available = Event::new(false)?;
    let (audio, client, format) = match open_loopback(&endpoint, &available, false) {
        Err(AudioError::LoopbackInterfaceUnavailable) => {
            wake.control.shared.epoch.check()?;
            open_loopback(&endpoint, &available, true)?
        }
        result => result?,
    };
    let mut driver = Driver {
        client,
        data: null_mut(),
        bytes: 0,
        block_align: format.block_align(),
    };
    let (ingress, processor) = components(&wake.control, format, true);
    let (sender, receiver) = mpsc::sync_channel(RAW_POOL_SLOTS);
    let processing_wake = Arc::clone(wake);
    let conversion = thread::Builder::new()
        .name("matinier-audio-conversion".into())
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                convert(&processing_wake, processor, receiver)
            }))
            .unwrap_or(Err(AudioError::CaptureFailed));
            if let Err(error) = result {
                processing_wake.fail(error);
            }
            result
        })
        .map_err(|_| AudioError::CaptureFailed)?;

    let result = (|| {
        if wake.control.status() != CaptureStatus::Active {
            return wake.control.shared.epoch.check();
        }
        unsafe { audio.Start() }.map_err(|error| native_error(error.code()))?;
        let mut started = Started(&audio, true);
        wake.started.store(true, Ordering::Release);
        let result = read_loop(wake, &available, &ingress, &mut driver, &sender);
        let stop = started.stop();
        if stop.is_err() {
            wake.fail(AudioError::StopFailed);
        }
        result.and(stop)
    })();
    if let Err(error) = result {
        wake.fail(error);
    }
    drop(sender);
    let converted = conversion.join().unwrap_or(Err(AudioError::CaptureFailed));
    let endpoint_released = watch.close();
    let power_released = power.close();
    result
        .and(converted)
        .and(endpoint_released)
        .and(power_released)
}

fn read_loop(
    wake: &Wake,
    available: &Event,
    ingress: &CaptureIngress,
    driver: &mut Driver,
    sender: &mpsc::SyncSender<AcquiredBatch>,
) -> AudioResult<()> {
    while wake.control.status() == CaptureStatus::Active {
        let signal = unsafe {
            WaitForMultipleObjects(&[wake.command.0, available.0], false, POLL_SHUTDOWN_MS)
        };
        if signal == WAIT_OBJECT_0 || signal == WAIT_TIMEOUT {
            continue;
        }
        if signal.0 != WAIT_OBJECT_0.0 + 1 {
            return Err(AudioError::CaptureFailed);
        }
        while let Some(batch) = ingress.read(driver)? {
            sender.try_send(batch).map_err(|error| match error {
                mpsc::TrySendError::Full(_) => AudioError::PoolFull,
                mpsc::TrySendError::Disconnected(_) => AudioError::Downstream,
            })?;
        }
    }
    wake.control.shared.epoch.check()
}

fn convert(
    wake: &Wake,
    mut processor: CaptureProcessor,
    receiver: mpsc::Receiver<AcquiredBatch>,
) -> AudioResult<()> {
    let mut clock = QpcClock::new()?;
    loop {
        let remaining = processor.idle_lifetime_100ns(&mut clock)?;
        let wait = remaining.map_or(Duration::from_millis(100), |units| {
            Duration::from_nanos(units.min(1_000_000) * 100)
        });
        match receiver.recv_timeout(wait) {
            Ok(batch) => processor.process(batch, &mut clock)?,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if wake.control.status() == CaptureStatus::Stopping {
        processor.finish(&mut clock)?;
        // Leave normal Stop output available only within its existing age
        // budget. Never retain a stopped queue indefinitely without a reader.
        while let Some(units) = wake.control.output_lifetime_100ns(&mut clock)? {
            thread::sleep(Duration::from_nanos(units.min(200_000) * 100));
        }
        Ok(())
    } else {
        processor.discard();
        wake.control.shared.epoch.check()
    }
}
