from __future__ import annotations

import asyncio
import base64
import json
import uuid
from collections.abc import AsyncIterator, Awaitable, Callable
from dataclasses import dataclass, field
from typing import Any
from urllib.parse import quote
from websockets.exceptions import ConnectionClosed

from app.desktop.auth import (
    AuthSupplier,
    CredentialPurpose,
    CredentialUnavailable,
    abort_socket,
    close_socket,
    open_bailian_socket,
    valid_workspace,
)
from app.provider_events import EventOverflow, ProviderEvents, normalized_id

from app.languages import provider_language_code, validate_translation_pair
from app.translation.errors import (
    TranslationAuthenticationError,
    TranslationConfigurationError,
    TranslationError,
    TranslationProtocolError,
    TranslationProviderError,
    TranslationStateError,
    TranslationTimeoutError,
    TranslationTransportError,
)
from app.translation.models import TranslationEvent, TranslationEventType
from app.translation.provider import SpeechTranslationProvider


Connector = Callable[..., Awaitable[Any]]
_ENCODING_ZEROES = memoryview(bytes(5120))
_REGION_CODES = {
    "beijing": "cn-beijing",
    "cn-beijing": "cn-beijing",
    "singapore": "ap-southeast-1",
    "ap-southeast-1": "ap-southeast-1",
}


def build_livetranslate_endpoint(
    workspace_id: str,
    region: str,
    model: str,
    *,
    override: str | None = None,
) -> str:
    if override:
        if not override.startswith(("ws://", "wss://")):
            raise TranslationConfigurationError(
                "LiveTranslate endpoint override must use ws:// or wss://"
            )
        return override
    if not valid_workspace(workspace_id.strip()):
        raise TranslationConfigurationError("Bailian workspace_id is required")
    if not model or not model.strip():
        raise TranslationConfigurationError("LiveTranslate model is required")
    region_code = _REGION_CODES.get(region.strip().lower())
    if region_code is None:
        raise TranslationConfigurationError(
            "Unsupported Bailian region; use beijing or singapore"
        )
    return (
        f"wss://{workspace_id.strip()}.{region_code}.maas.aliyuncs.com"
        f"/api-ws/v1/realtime?model={quote(model.strip(), safe='.-_')}"
    )


@dataclass(frozen=True, slots=True)
class BailianLiveTranslateConfig:
    api_key: str | None = field(repr=False)
    workspace_id: str | None
    source_language: str
    target_language: str
    region: str = "beijing"
    model: str = "qwen3.5-livetranslate-flash-realtime"
    websocket_url: str | None = None
    proxy_url: str | None = field(default=None, repr=False)
    sample_rate: int = 16_000
    start_timeout_seconds: float = 10.0
    finish_timeout_seconds: float = 20.0
    manual_commit_seconds: int | None = None

    def validate(self, *, supplied_auth: bool = False) -> None:
        if supplied_auth and (self.api_key is not None or self.websocket_url or self.proxy_url):
            raise TranslationConfigurationError("invalid desktop connection settings")
        if not supplied_auth and (not self.api_key or not self.api_key.strip()):
            raise TranslationConfigurationError("Bailian api_key is required")
        if not self.workspace_id or not self.workspace_id.strip():
            raise TranslationConfigurationError("Bailian workspace_id is required")
        if self.sample_rate != 16_000:
            raise TranslationConfigurationError(
                "LiveTranslate input sample_rate must be 16000"
            )
        if self.start_timeout_seconds <= 0:
            raise TranslationConfigurationError(
                "LiveTranslate start timeout must be positive"
            )
        if self.finish_timeout_seconds <= 0:
            raise TranslationConfigurationError(
                "LiveTranslate finish timeout must be positive"
            )
        if self.manual_commit_seconds is not None and self.manual_commit_seconds <= 0:
            raise TranslationConfigurationError("LiveTranslate commit interval must be positive")
        try:
            validate_translation_pair(
                self.source_language,
                self.target_language,
            )
        except ValueError:
            raise TranslationConfigurationError("invalid language configuration") from None
        build_livetranslate_endpoint(
            self.workspace_id,
            self.region,
            self.model,
            override=self.websocket_url,
        )

    @property
    def endpoint(self) -> str:
        return build_livetranslate_endpoint(
            self.workspace_id or "",
            self.region,
            self.model,
            override=self.websocket_url,
        )

    @property
    def source_code(self) -> str:
        value = provider_language_code(self.source_language, allow_auto=False)
        assert value is not None
        return value

    @property
    def target_code(self) -> str:
        value = provider_language_code(self.target_language, allow_auto=False)
        assert value is not None
        return value


class BailianLiveTranslateProvider(SpeechTranslationProvider):
    """Qwen3.5 LiveTranslate realtime text stream over WebSocket."""

    def __init__(
        self,
        config: BailianLiveTranslateConfig,
        *,
        connector: Connector | None = None,
        auth_supplier: AuthSupplier | None = None,
        credential_purpose: CredentialPurpose = CredentialPurpose.TRANSLATION,
    ) -> None:
        if credential_purpose not in (CredentialPurpose.TRANSLATION, CredentialPurpose.VERIFY_TRANSLATION):
            raise TranslationConfigurationError("invalid credential purpose")
        self._auth_supplier = auth_supplier
        self.uses_supplied_credentials = auth_supplier is not None
        self._credential_purpose = credential_purpose
        self._config = config
        self._connector = connector
        self._websocket: Any | None = None
        self._receiver_task: asyncio.Task[None] | None = None
        self._transport_failed = asyncio.Event()
        self._start_signal: asyncio.Future[type[TranslationError] | None] | None = None
        self._finish_signal: asyncio.Future[type[TranslationError] | None] | None = None
        self._session_created_signal: asyncio.Future[type[TranslationError] | None] | None = None
        self._events: ProviderEvents[TranslationEvent] = ProviderEvents()
        self._state = "idle"
        self._event_sequence = 0
        self._terminal_error: type[TranslationError] | None = None
        self._terminal_event_emitted = False
        self._transport_close_result: asyncio.Future[bool] | None = None
        self._close_called = False
        self._encoding = bytearray(5120)
        self._audio_bytes = 0
        self._committed_audio_bytes = 0
        self._last_final_end_ms = 0
        self._segment_start_ms: dict[str, int] = {}

    supports_borrowed_audio = True

    async def start(self) -> None:
        if self._state != "idle":
            raise TranslationStateError(
                "LiveTranslate provider can only be started once"
            )
        self._config.validate(supplied_auth=self.uses_supplied_credentials)
        if self._connector is None and (
            self._config.endpoint != build_livetranslate_endpoint(self._config.workspace_id, self._config.region, self._config.model)
        ):
            raise TranslationConfigurationError("invalid production connection settings")
        loop = asyncio.get_running_loop()
        self._session_created_signal = loop.create_future()
        self._start_signal = loop.create_future()
        self._finish_signal = loop.create_future()
        self._state = "connecting"
        supplier, self._auth_supplier = self._auth_supplier, None
        failure = None
        try:
            self._websocket = await open_bailian_socket(
                connector=self._connector,
                endpoint=self._config.endpoint,
                workspace=None,
                web_key=self._config.api_key,
                auth_supplier=supplier,
                web_proxy=self._config.proxy_url,
                purpose=self._credential_purpose,
                start_timeout=self._config.start_timeout_seconds,
            )
        except asyncio.CancelledError:
            await self.aclose()
            raise
        except Exception as error:
            failure = self._normalize_connection_error(error)
        finally:
            del supplier
        if failure is not None:
            self._publish_failure(failure)
            raise failure

        self._state = "creating"
        self._receiver_task = asyncio.create_task(
            self._receive_messages(),
            name="bailian-livetranslate-receiver",
        )
        try:
            created = await asyncio.wait_for(
                asyncio.shield(self._session_created_signal),
                timeout=self._config.start_timeout_seconds,
            )
            if created is not None:
                raise created(created.code)
            assert self._websocket is not None
            self._state = "configuring"
            await self._websocket.send(self._session_update_message())
            started = await asyncio.wait_for(
                asyncio.shield(self._start_signal),
                timeout=self._config.start_timeout_seconds,
            )
            if started is not None:
                raise started(started.code)
            if self._state != "started":
                raise TranslationProtocolError(
                    "LiveTranslate session updated in an invalid state"
                )
        except asyncio.CancelledError:
            await self.aclose()
            raise
        except Exception as error:
            normalized = self._normalize_runtime_error(error)
        else:
            return
        self._publish_failure(normalized)
        await self._close_transport()
        raise normalized

    async def send_audio(self, pcm: bytes | memoryview) -> None:
        if self._state not in {"started", "finishing"}:
            if self._terminal_error is not None:
                raise self._terminal_error(self._terminal_error.code)
            raise TranslationStateError(
                "LiveTranslate session is not accepting audio"
            )
        if not isinstance(pcm, (bytes, memoryview)):
            raise TypeError("invalid PCM buffer")
        if not pcm:
            return
        assert self._websocket is not None
        try:
            if isinstance(pcm, memoryview):
                await self._send_borrowed(pcm)
            else:
                # Low-level Web bytes contract remains usable by direct callers.
                await self._websocket.send(
                    json.dumps(
                        {
                            "event_id": self._next_event_id(),
                            "type": "input_audio_buffer.append",
                            "audio": base64.b64encode(pcm).decode("ascii"),
                        },
                        separators=(",", ":"),
                    )
                )
            self._audio_bytes += len(pcm)
            interval = self._config.manual_commit_seconds
            if interval is not None and self._audio_bytes - self._committed_audio_bytes >= interval * self._config.sample_rate * 2:
                await self._commit_audio()
        except asyncio.CancelledError:
            raise
        except Exception as error:
            normalized = self._normalize_runtime_error(error)
        else:
            return
        self._publish_failure(normalized)
        self.abort()
        raise normalized

    async def _send_borrowed(self, pcm: memoryview) -> None:
        # Web may customize its chunk duration. Desktop can only supply <=3200B.
        if pcm.nbytes > 3200:
            if self.uses_supplied_credentials:
                raise TranslationProtocolError("translation PCM block too large")
            await self._websocket.send(
                json.dumps(
                    {
                        "event_id": self._next_event_id(),
                        "type": "input_audio_buffer.append",
                        "audio": base64.b64encode(pcm).decode("ascii"),
                    },
                    separators=(",", ":"),
                )
            )
            return
        head = (
            '{"event_id":"' + self._next_event_id()
            + '","type":"input_audio_buffer.append","audio":"'
        ).encode("ascii")
        encoded = base64.b64encode(pcm)
        end = len(head) + len(encoded)
        with memoryview(self._encoding) as workspace:
            workspace[:len(head)] = head
            workspace[len(head):end] = encoded
            workspace[end:end + 2] = b'"}'
            del encoded
            try:
                with workspace[:end + 2] as payload:
                    await self._websocket.send(payload, text=True)
            finally:
                workspace[:end + 2] = _ENCODING_ZEROES[:end + 2]

    async def finish(self) -> None:
        try:
            await self.finish_input()
        finally:
            await self._close_transport()

    async def _commit_audio(self) -> None:
        assert self._websocket is not None
        await self._websocket.send(json.dumps({
            "event_id": self._next_event_id(),
            "type": "input_audio_buffer.commit",
        }, separators=(",", ":")))
        self._committed_audio_bytes = self._audio_bytes

    async def finish_input(self) -> None:
        # The Session records the vendor's terminal reply separately from
        # transport cleanup. Direct legacy consumers still use finish().
        if self._terminal_error is not None:
            raise self._terminal_error(self._terminal_error.code)
        if self._state == "completed":
            return
        if self._state != "started":
            raise TranslationStateError(
                "LiveTranslate session cannot finish before it starts"
            )
        assert self._websocket is not None
        assert self._finish_signal is not None
        self._state = "finishing"
        failure = None
        try:
            if self._config.manual_commit_seconds is not None and self._audio_bytes > self._committed_audio_bytes:
                await self._commit_audio()
            await self._websocket.send(
                json.dumps(
                    {
                        "event_id": self._next_event_id(),
                        "type": "session.finish",
                    },
                    separators=(",", ":"),
                )
            )
            result = await asyncio.wait_for(
                asyncio.shield(self._finish_signal),
                timeout=self._config.finish_timeout_seconds,
            )
            if result is not None:
                raise result(result.code)
        except asyncio.CancelledError:
            self.abort()
            raise
        except Exception as error:
            failure = self._normalize_runtime_error(error)
        if failure is not None:
            self._publish_failure(failure)
            self.abort()
            raise failure

    def events(self) -> AsyncIterator[TranslationEvent]:
        return self._events.events()

    async def wait_transport_failure(self) -> None:
        await self._transport_failed.wait()
        raise self._terminal_error(self._terminal_error.code)

    def transport_failure(self) -> TranslationError | None:
        return self._terminal_error(self._terminal_error.code) if self._terminal_error else None

    def abort(self) -> None:
        abort_socket(self._websocket)

    async def aclose(self) -> None:
        if self._close_called:
            await self._close_transport()
            return
        self._close_called = True
        self._auth_supplier = None
        if self._state not in {"completed", "failed"}:
            self._state = "closed"
        closed = TranslationStateError
        self._resolve_signal(self._session_created_signal, closed)
        self._resolve_signal(self._start_signal, closed)
        self._resolve_signal(self._finish_signal, closed)
        self._events.discard()
        await self._close_transport()

    async def _receive_messages(self) -> None:
        assert self._websocket is not None
        try:
            async for message in self._websocket:
                try:
                    should_stop = self._handle_server_message(message)
                finally:
                    del message
                if should_stop:
                    return
            if self._state not in {"completed", "failed", "closed"}:
                self._publish_failure(
                    TranslationTransportError(
                        "LiveTranslate WebSocket closed before completion"
                    )
                )
        except asyncio.CancelledError:
            raise
        except Exception as error:
            failure = self._normalize_runtime_error(error)
        else:
            return
        self._publish_failure(failure)

    def _handle_server_message(self, message: str | bytes) -> bool:
        if isinstance(message, bytes):
            raise TranslationProtocolError(
                "LiveTranslate returned unexpected binary data"
            )
        try:
            data = json.loads(message)
        except (TypeError, json.JSONDecodeError) as error:
            raise TranslationProtocolError(
                "LiveTranslate returned invalid JSON"
            ) from error
        if not isinstance(data, dict):
            raise TranslationProtocolError(
                "LiveTranslate payload must be a JSON object"
            )
        event_type = data.get("type")
        if not isinstance(event_type, str):
            raise TranslationProtocolError(
                "LiveTranslate payload is missing an event type"
            )

        if event_type == "session.created":
            if self._state != "creating":
                raise TranslationProtocolError(
                    "LiveTranslate session.created arrived out of order"
                )
            self._resolve_signal(self._session_created_signal, None)
            return False

        if event_type == "session.updated":
            if self._state != "configuring":
                raise TranslationProtocolError(
                    "LiveTranslate session.updated arrived out of order"
                )
            self._state = "started"
            self._publish_event(
                TranslationEvent(
                    event_type=TranslationEventType.STREAM_STARTED,
                    provider_event_id=self._provider_event_id(data),
                    target_language=self._config.target_code,
                )
            )
            self._resolve_signal(self._start_signal, None)
            return False

        if event_type == "response.text.text":
            if self._state not in {"started", "finishing"}:
                raise TranslationProtocolError(
                    "LiveTranslate result arrived before session.updated"
                )
            text = data.get("text")
            stash = data.get("stash", "")
            if not isinstance(text, str) or not isinstance(stash, str):
                raise TranslationProtocolError(
                    "LiveTranslate response text fields must be strings"
                )
            segment_id = self._segment_id(data)
            self._publish_event(
                TranslationEvent(
                    event_type=TranslationEventType.PARTIAL_RESULT,
                    provider_event_id=self._provider_event_id(data),
                    target_language=self._config.target_code,
                    segment_id=segment_id,
                    text=text + stash,
                    begin_time_ms=self._segment_start(segment_id),
                    end_time_ms=(self._audio_bytes * 1_000 // (self._config.sample_rate * 2)),
                )
            )
            return False

        if event_type == "response.text.done":
            if self._state not in {"started", "finishing"}:
                raise TranslationProtocolError("LiveTranslate final arrived before session.updated")
            text = data.get("text")
            if not isinstance(text, str):
                raise TranslationProtocolError(
                    "LiveTranslate final text must be a string"
                )
            segment_id = self._segment_id(data)
            end_time_ms = (self._audio_bytes * 1_000 // (self._config.sample_rate * 2))
            self._publish_event(
                TranslationEvent(
                    event_type=TranslationEventType.FINAL_RESULT,
                    provider_event_id=self._provider_event_id(data),
                    target_language=self._config.target_code,
                    segment_id=segment_id,
                    text=text,
                    begin_time_ms=self._segment_start(segment_id),
                    end_time_ms=end_time_ms,
                )
            )
            self._last_final_end_ms = end_time_ms
            self._segment_start_ms.pop(segment_id, None)
            return False

        if event_type == "session.finished":
            if self._state != "finishing":
                raise TranslationProtocolError("LiveTranslate session finished outside normal stop")
            self._state = "completed"
            self._publish_event(
                TranslationEvent(
                    event_type=TranslationEventType.STREAM_COMPLETED,
                    provider_event_id=self._provider_event_id(data),
                    target_language=self._config.target_code,
                )
            )
            self._terminal_event_emitted = True
            self._resolve_signal(self._finish_signal, None)
            self._close_events()
            return True

        if event_type == "error":
            self._publish_failure(TranslationProviderError("translation_stream_error"))
            return True

        return False

    def _session_update_message(self) -> str:
        return json.dumps(
            {
                "event_id": self._next_event_id(),
                "type": "session.update",
                "session": {
                    "modalities": ["text"],
                    "sample_rate": self._config.sample_rate,
                    "input_audio_format": "pcm",
                    **({"turn_detection": None} if self._config.manual_commit_seconds is not None else {}),
                    "input_audio_transcription": {
                        "language": self._config.source_code,
                    },
                    "translation": {
                        "language": self._config.target_code,
                    },
                },
            },
            ensure_ascii=False,
            separators=(",", ":"),
        )

    def _publish_event(self, event: TranslationEvent) -> None:
        self._events.put(event)

    def _publish_failure(self, error: TranslationError) -> None:
        if self._terminal_event_emitted:
            return
        kind = type(error)
        self._terminal_error = kind
        self._transport_failed.set()
        self._state = "failed"
        self._terminal_event_emitted = True
        self._events.close(
            TranslationEvent(
                event_type=TranslationEventType.STREAM_ERROR,
                provider_event_id=self._next_event_id(),
                target_language=self._config.target_code,
            )
        )
        self._resolve_signal(self._session_created_signal, kind)
        self._resolve_signal(self._start_signal, kind)
        self._resolve_signal(self._finish_signal, kind)

    async def _close_transport(self) -> None:
        result = self._transport_close_result
        if result is None:
            result = asyncio.get_running_loop().create_future()
            self._transport_close_result = result
            receiver, self._receiver_task = self._receiver_task, None
            socket, self._websocket = self._websocket, None
            ok = False
            try:
                await close_socket(socket, receiver)
                ok = True
            except Exception:
                pass
            finally:
                result.set_result(ok)
        if not await asyncio.shield(result):
            raise TranslationProviderError(TranslationProviderError.code)

    def _close_events(self) -> None:
        self._events.close()

    def _segment_id(self, data: dict[str, Any]) -> str:
        for key in ("item_id", "response_id"):
            value = data.get(key)
            if value is not None:
                return normalized_id(value, self._next_event_id)
        return f"translation:{self._event_sequence + 1}"

    def _segment_start(self, segment_id: str) -> int:
        if segment_id not in self._segment_start_ms and len(self._segment_start_ms) >= 64:
            raise TranslationProtocolError("too many active translation segments")
        return self._segment_start_ms.setdefault(
            segment_id,
            self._last_final_end_ms,
        )

    def _provider_event_id(self, data: dict[str, Any]) -> str:
        value = data.get("event_id")
        if value is not None:
            return normalized_id(value, self._next_event_id)
        return self._next_event_id()

    def _next_event_id(self) -> str:
        self._event_sequence += 1
        return f"event_{uuid.uuid4().hex}_{self._event_sequence}"

    @staticmethod
    def _resolve_signal(
        signal: asyncio.Future[type[TranslationError] | None] | None,
        result: type[TranslationError] | None,
    ) -> None:
        if signal is not None and not signal.done():
            signal.set_result(result)

    @staticmethod
    def _normalize_connection_error(
        error: BaseException,
    ) -> TranslationError:
        status_code = getattr(error, "status_code", None)
        response = getattr(error, "response", None)
        if status_code is None and response is not None:
            status_code = getattr(response, "status_code", None)
        if isinstance(error, CredentialUnavailable) or status_code in (401, 403):
            return TranslationAuthenticationError(
                "LiveTranslate authentication failed"
            )
        if isinstance(error, TimeoutError):
            return TranslationTimeoutError(
                "LiveTranslate WebSocket connection timed out"
            )
        return TranslationProviderError(
            "LiveTranslate WebSocket connection failed"
        )

    @staticmethod
    def _normalize_runtime_error(error: BaseException) -> TranslationError:
        if isinstance(error, TranslationError):
            return type(error)(error.code)
        if isinstance(error, EventOverflow):
            return TranslationProtocolError(str(error))
        if isinstance(error, TimeoutError):
            return TranslationTimeoutError(
                "LiveTranslate WebSocket operation timed out"
            )
        if isinstance(error, (ConnectionClosed, OSError)):
            return TranslationTransportError("LiveTranslate WebSocket connection interrupted")
        return TranslationProviderError(
            "LiveTranslate WebSocket operation failed"
        )
