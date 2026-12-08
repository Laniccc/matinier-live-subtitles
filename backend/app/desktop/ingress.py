from __future__ import annotations

import asyncio
import json
from collections.abc import Callable

from app.audio_memory import AudioCleanupError, AudioEventConsumerError
from app.transcription.errors import (
    ASRAuthenticationError, ASRBackpressureError, ASRError, ASRIdleTimeoutError,
    ASRProtocolError, ASRRemoteTaskError, ASRStateError, ASRTimeoutError, ASRTransportError,
)
from app.translation.errors import (
    TranslationAuthenticationError, TranslationBackpressureError, TranslationProtocolError,
    TranslationStateError, TranslationTimeoutError, TranslationTransportError,
)
from .auth import CredentialPurpose, CredentialUnavailable
from .config import Connect, control_message
from .protocol import AGE, MAX_LINE, Audio, PipeError, ProtocolError, Reader, write_exact
from .text_translation import TextTranslationSession


_SOURCE_FAILURE_CODES = {
    ASRAuthenticationError: "credential_unavailable",
    ASRIdleTimeoutError: "source_idle_timeout",
    ASRTimeoutError: "source_timeout",
    ASRTransportError: "source_transport",
    ASRRemoteTaskError: "source_service_failed",
    ASRProtocolError: "source_protocol",
    ASRStateError: "source_audio",
    ASRBackpressureError: "source_audio",
}

_TRANSLATION_FAILURE_CODES = {
    TranslationAuthenticationError: "translation_auth",
    TranslationTimeoutError: "translation_timeout",
    TranslationTransportError: "translation_transport",
    TranslationProtocolError: "translation_protocol",
    TranslationStateError: "translation_audio",
    TranslationBackpressureError: "translation_audio",
}


def _translation_failure_code(error):
    if isinstance(error, AudioEventConsumerError):
        return "translation_caption"
    return _TRANSLATION_FAILURE_CODES.get(type(error), "translation_provider")


def sessions(config: Connect, epoch: str, clock, credentials, *, source_handler=None, translation_handler=None):
    # Clock synchronization is also needed when provider modules are slow to load.
    from app.audio_memory import DesktopAudio
    from app.transcription.bailian import BailianConfig, BailianSpeechRecognitionProvider
    from app.transcription.session import TranscriptionSession

    verify = config.intent == "verify"
    audio = DesktopAudio(epoch, lambda: clock.now_100ns() / 10_000)
    translation = (TextTranslationSession(config, credentials, translation_handler)
                   if config.target is not None else None)

    async def handle_source(event):
        caption = await source_handler(event) if source_handler is not None else None
        if caption is not None and caption.is_final and translation is not None:
            translation.enqueue(caption)

    source = TranscriptionSession(
        event_handler=handle_source if source_handler is not None else None,
        desktop_audio=audio,
        startup_retries=0 if verify else 1,
        provider_factory=lambda: BailianSpeechRecognitionProvider(
            BailianConfig(None, config.workspace, region=config.region, language=config.source, heartbeat=not verify),
            auth_supplier=credentials,
            credential_purpose=CredentialPurpose.VERIFY_ASR if verify else CredentialPurpose.ASR,
        ),
    )
    return source, translation


class Output:
    def __init__(self, wire, worker=asyncio.to_thread):
        self._wire = wire
        self._worker = worker
        self._sequence = 0
        self._lock = asyncio.Lock()
        self._closed = False

    async def emit(self, epoch: bytes, kind: str, **payload) -> None:
        async with self._lock:
            if self._closed:
                raise PipeError()
            await self._emit(epoch, kind, **payload)

    async def _emit(self, epoch: bytes, kind: str, **payload) -> None:
        # All callers construct typed/fixed payloads; the input body is never echoed.
        reply = dict(protocol_version=2, epoch=epoch.hex(), sequence=self._sequence, kind=kind, **payload)
        line = (json.dumps(reply, separators=(",", ":"), ensure_ascii=False) + "\n").encode("utf-8")
        if len(line) > MAX_LINE:
            raise ProtocolError()

        def send():
            with memoryview(line) as view:
                write_exact(self._wire, view)

        writing = asyncio.create_task(self._worker(send))
        try:
            async with asyncio.timeout(.1):
                await asyncio.shield(writing)
        except BaseException:
            # Cancelling to_thread does not cancel its Win32 write. Permanently
            # seal this output before releasing the coroutine lock. No terminal
            # or retry is allowed to race the still-owned physical write.
            self._closed = True
            writing.add_done_callback(lambda task: task.exception() if not task.cancelled() else None)
            raise
        self._sequence += 1


class Ingress:
    def __init__(
        self, reader: Reader, clock, output: Output, credentials: Callable,
        *, session_factory=sessions, worker=asyncio.to_thread, runtime_factory=None,
    ):
        self.reader = reader
        self.clock = clock
        self.output = output
        self._credential_factory = credentials
        self._session_factory = session_factory
        self._runtime_factory = runtime_factory
        self.runtime = None
        self._text_pump = None
        self._text_idle = asyncio.Event()
        self._text_idle.set()
        self._worker = worker
        self.credentials = None
        self.source = self.translation = None
        self._closing_translation = None
        self._epoch = None
        self._phase = "clock"
        self._attempt = 0
        self._verify = False
        self._accepting = False
        self._translation_status = "off"

    async def _emit(self, kind: str, **fields):
        await self.output.emit(self._epoch, kind, **fields)

    async def _prepare(self, config: Connect) -> str:
        self.credentials = self._credential_factory(self._epoch)
        if self._runtime_factory is not None and config.intent != 'verify':
            self.runtime = self._runtime_factory(config, self._epoch.hex(), self.clock, self.credentials, self._session_factory)
            self.source, self.translation = self.runtime.sessions()
            self._text_pump = asyncio.create_task(self._pump_text())
        else:
            self.source, self.translation = self._session_factory(
                config, self._epoch.hex(), self.clock, self.credentials,
            )
        await self.source.start()
        state = "off"
        if self.translation is not None:
            try:
                await self.translation.start()
            except Exception as error:
                if self.runtime is not None:
                    await self.runtime.translation_failed(_translation_failure_code(error))
                await self.translation.aclose()
                self.translation = None
                state = "degraded"
            else:
                state = "ready"
        await self.credentials.settle()
        self._translation_status = state
        if self.runtime is not None:
            self.runtime.repository.state(self._epoch.hex(), 'running')
            self.runtime.translation_state('running' if state == 'ready' else ('failed' if state == 'degraded' else 'disabled'))
        return state

    async def _pump_text(self):
        while True:
            kind, payload = await self.runtime.publisher.next()
            self._text_idle.clear()
            try:
                await self._emit(kind, **payload)
            finally:
                self._text_idle.set()

    def _text_wrap(self, data):
        return dict(protocol_version=2, epoch=self._epoch.hex(), sequence=2**64-1, kind='snapshot_page', data=data)

    async def _finish(self):
        if isinstance(self.translation, TextTranslationSession):
            deadline = asyncio.get_running_loop().time() + 19.5
            await self.source.finish()
            try:
                async with asyncio.timeout_at(deadline):
                    await self.translation.finish()
            except Exception as error:
                if self.runtime is not None:
                    code = "translation_timeout" if isinstance(error, TimeoutError) else _translation_failure_code(error)
                    await self.runtime.translation_failed(code)
                self._translation_status = "degraded"
            if self.runtime is not None:
                async with asyncio.timeout(1):
                    while self.runtime.publisher.has_pending or not self._text_idle.is_set():
                        await self._text_idle.wait()
                        await asyncio.sleep(.001)
            return self._translation_status
        lanes = (self.source, self.translation)
        outcomes = await asyncio.gather(
            *(lane.finish() for lane in lanes if lane is not None), return_exceptions=True,
        )
        if not outcomes:
            raise ProtocolError()
        if isinstance(outcomes[0], BaseException):
            raise outcomes[0]
        if len(outcomes) > 1 and isinstance(outcomes[1], BaseException):
            if self.runtime is not None:
                await self.runtime.translation_failed(_translation_failure_code(outcomes[1]))
            return "degraded"
        return self._translation_status

    async def _wait_audio_release(self):
        lanes = (self.source, self.translation)
        await asyncio.gather(
            *(lane.wait_audio_released() for lane in lanes
              if lane is not None and not isinstance(lane, TextTranslationSession)),
            *((self._closing_translation,) if self._closing_translation else ()),
        )

    async def _close(self, graceful: bool):
        self._accepting = False
        if self.credentials is not None:
            self.credentials.cancel()
        lanes = tuple(lane for lane in (self.source, self.translation) if lane is not None)
        if not graceful:
            for lane in lanes:
                if not isinstance(lane, TextTranslationSession):
                    lane.invalidate_epoch(self._epoch.hex())
        results = await asyncio.gather(
            *(lane.aclose() for lane in lanes),
            *((self._closing_translation,) if self._closing_translation else ()),
            return_exceptions=True,
        )
        return not any(isinstance(result, BaseException) for result in results)

    def _route(self, packet: Audio) -> None:
        try:
            now = self.clock.now_100ns()
            if (
                not self._accepting
                or (packet.short_tail and self._phase != "draining")
                or packet.oldest_100ns > now or now - packet.oldest_100ns >= AGE
                or packet.signal_100ns > now + 20_000
            ):
                raise ProtocolError()
            with self.reader.borrow(packet) as pcm:
                args = dict(epoch=self._epoch.hex(), captured_ms=packet.oldest_100ns / 10_000)
                self.source.send_frame(pcm, **args)
                if self.translation is not None and not isinstance(self.translation, TextTranslationSession):
                    try:
                        self.translation.send_frame(pcm, **args)
                    except Exception as error:
                        self._degrade_translation(_translation_failure_code(error))
        finally:
            self.reader.release()

    def _degrade_translation(self, code):
        lane, self.translation = self.translation, None
        self._translation_status = "degraded"

        async def close():
            try:
                if self.runtime is not None:
                    await self.runtime.translation_failed(code)
            finally:
                await lane.aclose()

        self._closing_translation = asyncio.create_task(close())

    async def run(self) -> int:
        reading = operation = source_failed = translation_failed = audio_release = None
        failure = None
        graceful = False
        terminal = "off"
        try:
            while True:
                if reading is None:
                    reading = asyncio.create_task(self._worker(self.reader.read))
                watch = (reading, operation, source_failed, translation_failed, self._closing_translation, audio_release, self._text_pump)
                done, _ = await asyncio.wait(
                    tuple(task for task in watch if task is not None),
                    return_when=asyncio.FIRST_COMPLETED,
                )
                if self._text_pump is not None and self._text_pump in done:
                    self._text_pump.result()
                    raise PipeError()
                if self._closing_translation in done:
                    self._closing_translation.result()
                    self._closing_translation = None
                    await self._emit("error", code="translation_degraded")
                if source_failed in done:
                    source_failed.result()
                    raise ProtocolError()
                if translation_failed in done:
                    # _route may already have started closing this same lane.
                    error = translation_failed.exception()
                    translation_failed = None
                    if self.translation is not None:
                        self._degrade_translation(_translation_failure_code(error))
                if reading in done and operation in done:
                    arrived = reading.result()
                    if arrived is None:
                        failure = "pipe_closed"
                        break
                    # The parent cannot send audio or a new phase before Ready.
                    # A concurrent Cancel is an earlier transport terminal.
                    if isinstance(arrived, dict) and control_message(arrived)[0] == "cancel":
                        failure = "device_changed" if control_message(arrived)[1] == 'device_changed' else "cancelled"
                        break
                    raise ProtocolError()
                if audio_release is not None and (
                    audio_release in done or (operation in done and self._phase == "finishing")
                ):
                    if operation in done:
                        operation.result()
                    async with asyncio.timeout(1):
                        await audio_release
                    audio_release = None
                    await self._emit("ready", stage="finalizing")
                if operation in done:
                    terminal = operation.result()
                    operation = None
                    if self._phase == "finishing" or self._verify:
                        graceful = True
                        break
                    self._phase = "streaming"
                    self._accepting = True
                    source_failed = asyncio.create_task(self.source.wait_failure())
                    if self.translation is not None:
                        translation_failed = asyncio.create_task(self.translation.wait_failure())
                    await self._emit("ready", stage="providers", translation=terminal)
                if reading not in done:
                    continue
                message = reading.result()
                reading = None
                if message is None:
                    failure = "pipe_closed"
                    break
                self._epoch = self.reader.epoch
                if isinstance(message, Audio):
                    self._route(message)
                    await self._emit("credit", audio_sequence=message.sequence)
                    continue
                command, content = control_message(message)
                del message
                if command == "cancel":
                    failure = "device_changed" if content == 'device_changed' else "cancelled"
                    break
                if command == "clock" and self._phase == "clock" and content == self._attempt + 1:
                    self._attempt += 1
                    await self._emit("ready", stage="clock", attempt=self._attempt, frequency=self.clock.frequency, ticks=self.clock.raw())
                elif command == "connect" and self._phase == "clock" and self._attempt:
                    self._phase = "connecting"
                    self._verify = content.intent == "verify"
                    operation = asyncio.create_task(self._prepare(content))
                elif command == "drain" and self._phase == "streaming":
                    self._phase = "draining"
                elif command == "finish" and self._phase == "draining":
                    self._accepting = False
                    self._phase = "finishing"
                    if self.runtime is not None:
                        self.runtime.repository.state(self._epoch.hex(), 'finalizing')
                    for watcher in (source_failed, translation_failed):
                        if watcher is not None:
                            watcher.cancel()
                    source_failed = translation_failed = None
                    audio_release = asyncio.create_task(self._wait_audio_release())
                    operation = asyncio.create_task(self._finish())
                elif command in ('snapshot', 'text_chunk') and self.runtime is not None:
                    kind, payload = self.runtime.request(command, content, self._text_wrap)
                    await self._emit(kind, **({'data': payload} if kind != 'error' else payload))
                elif command in ('text_reserved', 'snapshot', 'text_chunk'):
                    await self._emit('error', code='text_unavailable')
                else:
                    raise ProtocolError()
        except AudioCleanupError:
            failure = "cleanup_failed"
        except ProtocolError:
            self._epoch = self.reader.epoch
            failure = "protocol_failed"
        except PipeError:
            failure = "pipe_closed"
        except CredentialUnavailable:
            failure = "credential_unavailable"
        except ASRError as error:
            failure = _SOURCE_FAILURE_CODES.get(type(error), "source_failed")
        except AudioEventConsumerError:
            failure = "source_caption"
        except asyncio.CancelledError:
            failure = "cancelled"
        except Exception:
            failure = "source_failed"
        finally:
            self._accepting = False
            if self.runtime is not None and not graceful:
                self.runtime.terminal = True
            if reading is not None:
                # A blocked FileIO read owns the slot until its native call returns.
                if reading.done():
                    self._retire_read(reading)
                else:
                    reading.add_done_callback(self._retire_read)
            else:
                self.reader.release()
            for task in (operation, source_failed, translation_failed, audio_release):
                if task is not None:
                    task.cancel()
            business_failure = failure
            cleanup_failed = not await self._close(graceful)
            if cleanup_failed:
                failure = "cleanup_failed"
            await asyncio.gather(
                *(task for task in (operation, source_failed, translation_failed, audio_release) if task is not None and task.done()),
                return_exceptions=True,
            )
            if self.runtime is not None:
                self.runtime.finish_state(graceful, business_failure, cleanup_failed=cleanup_failed)
            if self._text_pump is not None:
                self._text_pump.cancel()
                await asyncio.gather(self._text_pump, return_exceptions=True)
        if self._epoch is not None:
            if failure == "cleanup_failed":
                await self._emit("error", code=failure)
            elif graceful or failure in ("cancelled", "device_changed"):
                await self._emit("stopped", outcome="completed" if graceful else "cancelled", translation=terminal)
            else:
                await self._emit("error", code=failure or "protocol_failed")
        return 70 if failure == "cleanup_failed" else int(failure not in (None, "cancelled", "device_changed"))

    def _retire_read(self, task):
        if not task.cancelled():
            task.exception()
        self.reader.release()
