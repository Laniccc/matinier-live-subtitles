from __future__ import annotations

from collections.abc import Awaitable, Callable
from typing import Any

from app.audio_memory import AudioSession, DesktopAudio
from app.transcription.errors import (
    ASRBackpressureError,
    ASRProviderError,
    ASRStateError,
    ASRTimeoutError,
)
from app.transcription.models import ASREvent, TranscriptionMetrics
from app.transcription.provider import SpeechRecognitionProvider


ProviderFactory = Callable[[], SpeechRecognitionProvider]
EventHandler = Callable[[ASREvent], Awaitable[None]]


class TranscriptionSession(AudioSession):
    _summary_event = "asr_summary"

    def __init__(
        self,
        *,
        provider_factory: ProviderFactory,
        queue_max_chunks: int = 20,
        chunk_duration_ms: int = 100,
        startup_retries: int = 1,
        event_handler: EventHandler | None = None,
        log_context: dict[str, Any] | None = None,
        clock_ms: Callable[[], float] | None = None,
        log_provider_payloads: bool = False,
        desktop_audio: DesktopAudio | None = None,
        start_timeout_seconds: float = 15,
        finish_timeout_seconds: float = 15,
    ) -> None:
        # Keep accepting the legacy debug option. Payload logs remain disabled.
        super().__init__(
            provider_factory=provider_factory, queue_max_chunks=queue_max_chunks,
            chunk_duration_ms=chunk_duration_ms, startup_retries=startup_retries,
            event_handler=event_handler, desktop_audio=desktop_audio, clock_ms=clock_ms,
            state_error=ASRStateError, provider_error=ASRProviderError,
            timeout_error=ASRTimeoutError, backpressure_error=ASRBackpressureError,
            start_timeout=start_timeout_seconds,
            finish_timeout=15 if desktop_audio is not None else finish_timeout_seconds,
            log_context=log_context,
        )
        self.metrics = TranscriptionMetrics(bounded_latency=desktop_audio is not None)

    def _mark_audio_started(self) -> None:
        self.metrics.mark_audio_started(self._clock())

    def _observe(self, event: ASREvent) -> None:
        self.metrics.observe(event, observed_at_ms=self._clock())
