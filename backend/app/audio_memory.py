from __future__ import annotations

import asyncio
import logging
import math
import time
from collections import deque
from collections.abc import Awaitable, Callable
from dataclasses import dataclass, field, replace

from app.errors import CategorizedError, error_category
from app.transcription import errors as asr_errors
from app.transcription.chunker import AudioChunker, zeroes
from app.translation import errors as translation_errors


_DOMAIN_ERRORS = frozenset(
    kind
    for module in (asr_errors, translation_errors)
    for kind in vars(module).values()
    if isinstance(kind, type)
    and issubclass(kind, (asr_errors.ASRError, translation_errors.TranslationError))
)


class AudioEventConsumerError(CategorizedError, RuntimeError):
    code = "event_consumer_failed"
    category = "asr_stream_error"


class _CaptionPersistenceError(AudioEventConsumerError):
    category = "persistence_error"


class _CaptionPublicationError(AudioEventConsumerError):
    category = "livekit_error"


_CONSUMER_ERRORS = {
    "persistence_error": _CaptionPersistenceError,
    "livekit_error": _CaptionPublicationError,
}


@dataclass(frozen=True, slots=True)
class DesktopAudio:
    epoch: str
    clock_ms: Callable[[], float] = lambda: time.monotonic() * 1_000


@dataclass(frozen=True, slots=True)
class AudioCleanupReport:
    """At shutdown deadline. Counts cover Session tasks and managed PCM only."""

    provider_close_ok: bool
    abort_failed: bool
    pending_tasks: int
    unreleased_audio_slots: int
    unreleased_audio_bytes: int

    @property
    def escalation_required(self) -> bool:
        return (
            not self.provider_close_ok
            or self.abort_failed
            or self.pending_tasks > 0
            or self.unreleased_audio_slots > 0
            or self.unreleased_audio_bytes > 0
        )


class AudioCleanupError(RuntimeError):
    code = "audio_cleanup_failed"

    def __init__(self, report: AudioCleanupReport) -> None:
        super().__init__(self.code)
        self.report = report


@dataclass(slots=True)
class _Block:
    data: bytearray = field(repr=False)
    size: int = 0
    epoch: str | None = None
    captured_ms: float | None = None
    deadline_ms: float = math.inf
    sequence: int = 0

    def release(self) -> None:
        with memoryview(self.data) as view:
            view[:self.size] = zeroes(len(self.data))[:self.size]
        self.size = 0
        self.epoch = None
        self.captured_ms = None
        self.deadline_ms = math.inf
        self.sequence = 0


class AudioSession:
    """One supervised lane. The caller owns its input and each slot has one owner."""

    def __init__(
        self, *, provider_factory, queue_max_chunks, chunk_duration_ms,
        startup_retries, event_handler, desktop_audio, clock_ms,
        state_error, provider_error, timeout_error, backpressure_error,
        start_timeout, finish_timeout, log_context=None,
    ):
        if queue_max_chunks <= 0 or startup_retries < 0:
            raise ValueError("invalid audio session limits")
        self._desktop = desktop_audio
        self._clock = (
            desktop_audio.clock_ms if desktop_audio is not None
            else clock_ms or (lambda: time.monotonic() * 1_000)
        )
        self._capacity = 5 if desktop_audio is not None else queue_max_chunks
        if desktop_audio is not None and chunk_duration_ms != 100:
            raise ValueError("desktop audio requires 100 ms chunks")
        if desktop_audio is not None and startup_retries > 1:
            raise ValueError("desktop audio allows at most two startup attempts")
        if not all(math.isfinite(limit) and limit > 0 for limit in (start_timeout, finish_timeout)):
            raise ValueError("invalid audio operation deadline")
        self._chunker = AudioChunker(chunk_duration_ms=chunk_duration_ms)
        self._free = [
            _Block(bytearray(self._chunker.bytes_per_chunk))
            for _ in range(self._capacity + 1)
        ]
        self._queued: deque[_Block] = deque()
        self._in_flight: _Block | None = None
        self._legacy_copy_bytes = 0
        self._max_queue_size = 0
        self._sequence = 0
        self._last_capture_ms: float | None = None
        self._factory = provider_factory
        self._retries = startup_retries
        self._event_handler = event_handler
        self._state_error = state_error
        self._provider_error = provider_error
        self._timeout_error = timeout_error
        self._backpressure_error = backpressure_error
        self._start_timeout = start_timeout
        self._finish_timeout = finish_timeout
        self._provider = None
        self._state = "idle"
        self._ready = asyncio.Event()
        self._space = asyncio.Event()
        self._failure_signal = asyncio.Event()
        self._audio_released = asyncio.Event()
        self._failure: type[Exception] | None = None
        self._tasks: set[asyncio.Task] = set()
        self._close_task: asyncio.Task[AudioCleanupReport] | None = None
        self._cleanup_report: AudioCleanupReport | None = None
        self._provider_close_ok = True
        self._abort_failed = False
        self._age_timer: asyncio.TimerHandle | None = None
        self._draining = False
        self._accepting_terminal = False
        self._log_context = {
            key: (log_context or {}).get(key)
            for key in ("session_id", "room_name", "participant_identity")
        }

    @property
    def queue_size(self) -> int:
        return len(self._queued)

    @property
    def max_queue_size(self) -> int:
        return self._max_queue_size

    @property
    def cleanup_report(self) -> AudioCleanupReport | None:
        return self._cleanup_report

    def _error(self):
        kind = self._failure or self._state_error
        return kind(kind.code)

    async def wait_failure(self) -> None:
        await self._failure_signal.wait()
        raise self._error()

    async def wait_audio_released(self) -> None:
        """W3 stop handshake for the Session-managed PCM, before text completion."""
        await self._audio_released.wait()
        report = self._cleanup_report
        if report is not None and report.escalation_required:
            raise AudioCleanupError(report)

    def _classify(self, error: Exception) -> type[Exception]:
        if isinstance(error, TimeoutError):
            return self._timeout_error
        kind = type(error)
        if kind in _DOMAIN_ERRORS or isinstance(error, AudioEventConsumerError):
            return kind
        return self._provider_error

    async def _operation(self, callback, *args) -> type[Exception] | None:
        try:
            await callback(*args)
        except Exception as error:
            return self._classify(error)
        return None

    def _forget(self, task: asyncio.Task) -> None:
        self._tasks.discard(task)
        if not task.cancelled():
            task.exception()

    def _spawn(self, callback, *args) -> asyncio.Task:
        task = asyncio.create_task(self._operation(callback, *args))
        self._tasks.add(task)
        task.add_done_callback(self._forget)
        return task

    async def _bounded(self, callback, timeout: float) -> type[Exception] | None:
        task = self._spawn(callback)
        try:
            done, _ = await asyncio.wait((task,), timeout=timeout)
            if done:
                if task.cancelled() and self._failure is not None:
                    return self._failure
                return task.result()
            return self._timeout_error
        finally:
            if not task.done():
                self._abort(self._provider)
                task.cancel()

    async def start(self) -> None:
        if self._state != "idle":
            raise self._state_error(self._state_error.code)
        self._state = "starting"
        for _ in range(self._retries + 1):
            kind = self._provider_error
            try:
                self._provider = self._factory()
                if self._desktop is not None and not (
                    getattr(self._provider, "supports_borrowed_audio", False)
                    and callable(getattr(self._provider, "abort", None))
                    and getattr(self._provider, "uses_supplied_credentials", True)
                ):
                    kind = self._state_error
                else:
                    kind = await self._bounded(self._provider.start, self._start_timeout)
            except asyncio.CancelledError:
                await self._wait_cleanup()
                raise
            except Exception as error:
                kind = self._classify(error)
            if kind is None and self._state == "starting":
                self._state = "started"
                self._sender = self._spawn(self._send)
                self._consumer = self._spawn(self._consume)
                self._sender.add_done_callback(self._lane_done)
                self._consumer.add_done_callback(self._lane_done)
                monitor = getattr(self._provider, "wait_transport_failure", None)
                if monitor is not None:
                    self._spawn(monitor).add_done_callback(self._lane_done)
                return
            if self._state != "starting":
                raise self._error()
            self.metrics.provider_error_count += 1
            provider, self._provider = self._provider, None
            try:
                if not await self._close_provider(provider, abort=True):
                    self._provider_close_ok = False
                    break
                if any(not task.done() for task in self._tasks):
                    # A startup that ignored cancellation must not overlap a retry.
                    break
            except asyncio.CancelledError:
                self._provider_close_ok = False
                await self._wait_cleanup()
                raise
        self._fail(kind or self._provider_error, count=False)
        await self._wait_cleanup()
        raise self._error()

    def send_frame(self, pcm, *, epoch: str | None = None, captured_ms: float | None = None) -> None:
        if self._state != "started":
            raise self._error()
        if self._desktop is not None:
            now = self._clock()
            if epoch != self._desktop.epoch:
                raise self._state_error(self._state_error.code)
            if (
                captured_ms is None
                or not math.isfinite(captured_ms)
                or not math.isfinite(now)
                or captured_ms > now
                or (self._last_capture_ms is not None and captured_ms < self._last_capture_ms)
                or memoryview(pcm).nbytes > 640
            ):
                self._fail(self._state_error)
                raise self._error()
            if self._expired(captured_ms):
                self._fail(self._timeout_error)
                raise self._error()
            self._discard_expired_partial()
            self._last_capture_ms = captured_ms
        else:
            captured_ms = None
        try:
            self._chunker.push(pcm, self._enqueue, captured_ms)
        except self._backpressure_error:
            self._fail(self._backpressure_error)
            raise
        except self._timeout_error:
            self._fail(self._timeout_error)
            raise
        except (ValueError, TypeError, BufferError):
            self._fail(self._state_error)
        if self._failure is not None:
            raise self._error()
        self._schedule_age_check()

    def invalidate_epoch(self, epoch: str) -> None:
        """Synchronously close admission and discard this Desktop epoch."""
        if (
            self._desktop is not None
            and self._desktop.epoch == epoch
            and self._state in ("idle", "starting", "started", "finishing")
        ):
            self._fail(self._state_error, count=False)

    def _expired(self, stamp: float | None) -> bool:
        return stamp is not None and stamp + 750 <= self._clock()

    def _schedule_age_check(self) -> None:
        if self._age_timer is not None:
            self._age_timer.cancel()
            self._age_timer = None
        if self._chunker.oldest_ms is not None:
            delay = max(0, (self._chunker.oldest_ms + 750 - self._clock()) / 1_000)
            self._age_timer = asyncio.get_running_loop().call_later(delay, self._check_age)

    def _discard_expired_partial(self) -> None:
        if self._expired(self._chunker.oldest_ms):
            # A paused playback endpoint can leave an incomplete chunk.
            # Queued and in-flight data retain their own deadlines.
            self._chunker.discard()

    def _check_age(self) -> None:
        self._discard_expired_partial()
        self._schedule_age_check()

    def _enqueue(self, pcm: memoryview, captured_ms: float | None) -> None:
        if self._expired(captured_ms):
            raise self._timeout_error(self._timeout_error.code)
        if len(self._queued) >= self._capacity:
            raise self._backpressure_error(self._backpressure_error.code)
        block = self._free.pop()
        block.size = pcm.nbytes
        block.captured_ms = captured_ms
        block.deadline_ms = math.inf if captured_ms is None else captured_ms + 750
        block.epoch = self._desktop.epoch if self._desktop is not None else None
        block.sequence = self._sequence
        self._sequence += 1
        with memoryview(block.data) as destination:
            destination[:block.size] = pcm
        self._queued.append(block)
        self._max_queue_size = max(self._max_queue_size, len(self._queued))
        if len(self._queued) == self._capacity:
            self._space.clear()
        self._ready.set()

    async def _send(self) -> None:
        provider = self._provider
        while True:
            if not self._queued:
                if self._draining:
                    return
                self._ready.clear()
                await self._ready.wait()
                continue
            block = self._queued.popleft()
            self._in_flight = block
            self._space.set()
            try:
                await self._send_block(provider, block)
            finally:
                block.release()
                self._in_flight = None
                self._free.append(block)
                del block

    async def _send_block(self, provider, block: _Block) -> None:
        seconds = min(.250, (block.deadline_ms - self._clock()) / 1_000)
        if seconds <= 0 or (
            self._desktop is not None and block.epoch != self._desktop.epoch
        ):
            raise self._timeout_error(self._timeout_error.code)
        self._mark_audio_started()

        async def send():
            with memoryview(block.data)[:block.size].toreadonly() as view:
                # The legacy Provider protocol accepts an immutable bytes object.
                if getattr(provider, "supports_borrowed_audio", False):
                    await provider.send_audio(view)
                else:
                    legacy_copy = bytes(view)
                    self._legacy_copy_bytes = len(legacy_copy)
                    try:
                        await provider.send_audio(legacy_copy)
                    finally:
                        del legacy_copy
                        self._legacy_copy_bytes = 0

        # Only the sender owns the block. A timer aborts the transport before
        # cancelling the sender; no separate send task may outlive its slot.
        sender = asyncio.current_task()

        def abort_send() -> None:
            self._fail(self._timeout_error)
            sender.cancel()

        timer = asyncio.get_running_loop().call_later(seconds, abort_send)
        try:
            await send()
            if self._state in ("started", "finishing"):
                self.metrics.mark_audio_sent(block.size)
        finally:
            timer.cancel()

    async def _consume(self) -> None:
        async for event in self._provider.events():
            failed = event.event_type == "stream_error"
            if event.raw_payload is not None or (failed and event.text is not None):
                event = replace(event, raw_payload=None, text=None if failed else event.text)
            if failed:
                transport_failure = getattr(self._provider, "transport_failure", None)
                if transport_failure is not None:
                    failure = transport_failure()
                    if type(failure) in _DOMAIN_ERRORS:
                        raise failure
                raise self._provider_error(self._provider_error.code)
            self._observe(event)
            if self._event_handler is not None:
                kind = None
                try:
                    await self._event_handler(event)
                except Exception as error:
                    category = error_category(error, default="asr_stream_error")
                    kind = _CONSUMER_ERRORS.get(category, AudioEventConsumerError)
                if kind is not None:
                    raise kind(kind.code)

    def _lane_done(self, task: asyncio.Task) -> None:
        if self._state not in ("started", "finishing"):
            return
        kind = self._provider_error if task.cancelled() else task.result()
        expected = self._draining if task is self._sender else self._accepting_terminal
        if kind is not None or not expected:
            failure = kind or self._provider_error
            self._fail(failure, count=not issubclass(failure, AudioEventConsumerError))

    async def _drain(self) -> None:
        while self._chunker.buffered_bytes and len(self._queued) >= self._capacity:
            await self._space.wait()
        self._discard_expired_partial()
        self._chunker.finish_into(self._enqueue)
        self._schedule_age_check()
        self._draining = True
        self._ready.set()
        kind = await asyncio.shield(self._sender)
        if kind is not None:
            self._fail(kind)
        if self._failure is not None:
            return
        self._accepting_terminal = True
        self._audio_released.set()

    async def _finish_provider(self) -> None:
        finish_input = getattr(self._provider, "finish_input", self._provider.finish)
        await finish_input()
        await asyncio.shield(self._consumer)

    async def finish(self):
        if self._state == "completed":
            return self.metrics
        if self._state != "started":
            if self._failure is not None:
                await self._wait_cleanup()
            raise self._error()
        self._state = "finishing"
        try:
            kind = await self._bounded(self._drain, .750 if self._desktop else 6)
            if kind is None and self._failure is None:
                kind = await self._bounded(self._finish_provider, self._finish_timeout)
            if kind is not None:
                self._fail(kind)
            if self._failure is None:
                self._state = "completed"
        finally:
            await self._wait_cleanup()
        if self._failure is not None:
            raise self._error()
        return self.metrics

    def _discard(self) -> None:
        self._chunker.discard()
        self._schedule_age_check()
        while self._queued:
            block = self._queued.popleft()
            block.release()
            self._free.append(block)
        self._space.set()
        self._ready.set()

    def _abort(self, provider) -> None:
        try:
            abort = getattr(provider, "abort", None)
            if callable(abort):
                abort()
        except Exception:
            self._abort_failed = True

    def _fail(self, kind: type[Exception], *, count: bool = True) -> None:
        if self._failure is None:
            if count:
                self.metrics.provider_error_count += 1
            self._failure = kind
            self._failure_signal.set()
            self._state = "failed"
            self._begin_close()

    def _begin_close(self) -> None:
        if self._close_task is None:
            self._discard()
            completed = self._state == "completed"
            if not completed:
                self._abort(self._provider)
            if self._state not in ("failed", "completed"):
                self._state = "closed"
            current = asyncio.current_task()
            tasks = tuple(task for task in self._tasks if task is not current)
            for task in tasks:
                task.cancel()
            self._close_task = asyncio.create_task(self._cleanup(tasks))

    async def _close_provider(self, provider, *, abort: bool = False) -> bool:
        if provider is None:
            return True
        if abort:
            self._abort(provider)
        close = self._spawn(provider.aclose)
        try:
            done, _ = await asyncio.wait((close,), timeout=.750)
        finally:
            if not close.done():
                self._abort(provider)
                close.cancel()
        ok = bool(done and not close.cancelled() and close.result() is None)
        if not ok and done:
            self._abort(provider)
        return ok

    async def _cleanup(self, tasks) -> AudioCleanupReport:
        provider, self._provider = self._provider, None
        close_ok = await self._close_provider(provider)
        # Include a close task that ignored cancellation as well as the work
        # known when shutdown began. The total wait remains bounded.
        pending = {task for task in (*tasks, *self._tasks) if not task.done()}
        if pending:
            await asyncio.wait(pending, timeout=.200)
        self._event_handler = None
        self._factory = None
        self._sender = None
        self._consumer = None
        report = AudioCleanupReport(
            provider_close_ok=self._provider_close_ok and close_ok,
            abort_failed=self._abort_failed,
            pending_tasks=sum(not task.done() for task in pending),
            unreleased_audio_slots=self._capacity + 1 - len(self._free),
            unreleased_audio_bytes=(
                self._chunker.buffered_bytes
                + sum(block.size for block in self._queued)
                + (self._in_flight.size if self._in_flight is not None else 0)
                + self._legacy_copy_bytes
            ),
        )
        self._cleanup_report = report
        self._audio_released.set()
        try:
            logging.getLogger(type(self).__module__).info(
                "audio session summary",
                extra={
                    **self._log_context,
                    "process_name": "worker",
                    "event": self._summary_event,
                    "error_type": self._failure.code if self._failure else None,
                    "queue_high_water": self._max_queue_size,
                    "provider_close_ok": report.provider_close_ok,
                    "cleanup_status": "failed" if report.escalation_required else "completed",
                    "cleanup_pending_tasks": report.pending_tasks,
                    "cleanup_unreleased_audio_slots": report.unreleased_audio_slots,
                    "cleanup_unreleased_audio_bytes": report.unreleased_audio_bytes,
                    "cleanup_abort_failed": report.abort_failed,
                    **self.metrics.log_fields(),
                },
            )
        except Exception:
            # A broken diagnostic handler must not change the lane outcome.
            pass
        return report

    async def _wait_cleanup(self) -> AudioCleanupReport:
        self._begin_close()
        return await asyncio.shield(self._close_task)

    async def aclose(self) -> AudioCleanupReport:
        """Fail explicitly when the supervisor must terminate the owning process."""
        report = await self._wait_cleanup()
        if report.escalation_required:
            raise AudioCleanupError(report)
        return report

    def _mark_audio_started(self) -> None:
        pass
