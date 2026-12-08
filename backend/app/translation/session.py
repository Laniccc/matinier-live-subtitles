from __future__ import annotations

from collections.abc import Awaitable, Callable

from app.audio_memory import AudioSession, DesktopAudio
from app.translation.errors import (
    TranslationBackpressureError,
    TranslationProviderError,
    TranslationStateError,
    TranslationTimeoutError,
)
from app.translation.models import TranslationEvent, TranslationMetrics
from app.translation.provider import SpeechTranslationProvider


ProviderFactory = Callable[[], SpeechTranslationProvider]
EventHandler = Callable[[TranslationEvent], Awaitable[None]]


class TranslationSession(AudioSession):
    _summary_event = "translation_summary"

    def __init__(
        self,
        *,
        provider_factory: ProviderFactory,
        queue_max_chunks: int = 20,
        chunk_duration_ms: int = 100,
        event_handler: EventHandler | None = None,
        desktop_audio: DesktopAudio | None = None,
        start_timeout_seconds: float = 20,
        finish_timeout_seconds: float = 20,
    ) -> None:
        super().__init__(
            provider_factory=provider_factory, queue_max_chunks=queue_max_chunks,
            chunk_duration_ms=chunk_duration_ms, startup_retries=0,
            event_handler=event_handler, desktop_audio=desktop_audio, clock_ms=None,
            state_error=TranslationStateError, provider_error=TranslationProviderError,
            timeout_error=TranslationTimeoutError,
            backpressure_error=TranslationBackpressureError,
            start_timeout=start_timeout_seconds,
            finish_timeout=20 if desktop_audio is not None else finish_timeout_seconds,
        )
        self.metrics = TranslationMetrics()

    def _observe(self, event: TranslationEvent) -> None:
        self.metrics.observe(event)
