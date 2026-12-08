from __future__ import annotations

import asyncio
import json
import uuid
from collections.abc import AsyncIterator, Awaitable, Callable
from dataclasses import dataclass, field
from typing import Any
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

from app.transcription.errors import (
    ASRAuthenticationError,
    ASRConfigurationError,
    ASRError,
    ASRIdleTimeoutError,
    ASRProtocolError,
    ASRProviderError,
    ASRRemoteTaskError,
    ASRStateError,
    ASRTimeoutError,
    ASRTransportError,
)
from app.transcription.models import ASREvent, ASREventType
from app.transcription.provider import SpeechRecognitionProvider
from app.languages import provider_language_code


Connector = Callable[..., Awaitable[Any]]
_REGION_CODES = {
    "beijing": "cn-beijing",
    "cn-beijing": "cn-beijing",
    "singapore": "ap-southeast-1",
    "ap-southeast-1": "ap-southeast-1",
}


def build_bailian_endpoint(
    workspace_id: str,
    region: str,
    *,
    override: str | None = None,
) -> str:
    if override:
        if not override.startswith(("ws://", "wss://")):
            raise ASRConfigurationError(
                "Bailian WebSocket endpoint override must use ws:// or wss://"
            )
        return override
    if not valid_workspace(workspace_id.strip()):
        raise ASRConfigurationError("Bailian workspace_id is required")
    region_code = _REGION_CODES.get(region.strip().lower())
    if region_code is None:
        raise ASRConfigurationError(
            "Unsupported Bailian region; use beijing or singapore"
        )
    return (
        f"wss://{workspace_id.strip()}.{region_code}.maas.aliyuncs.com"
        "/api-ws/v1/inference"
    )


@dataclass(frozen=True, slots=True)
class BailianConfig:
    api_key: str | None = field(repr=False)
    workspace_id: str | None
    region: str = "beijing"
    model: str = "fun-asr-realtime"
    websocket_url: str | None = None
    proxy_url: str | None = field(default=None, repr=False)
    sample_rate: int = 16_000
    start_timeout_seconds: float = 10.0
    finish_timeout_seconds: float = 15.0
    language: str = "auto"
    heartbeat: bool = False

    def validate(self, *, supplied_auth: bool = False) -> None:
        if supplied_auth and (self.api_key is not None or self.websocket_url or self.proxy_url):
            raise ASRConfigurationError("invalid desktop connection settings")
        if not supplied_auth and (not self.api_key or not self.api_key.strip()):
            raise ASRConfigurationError("Bailian api_key is required")
        if not self.workspace_id or not self.workspace_id.strip():
            raise ASRConfigurationError("Bailian workspace_id is required")
        if not self.model or not self.model.strip():
            raise ASRConfigurationError("Bailian ASR model is required")
        if self.sample_rate != 16_000:
            raise ASRConfigurationError("Bailian stage 2 input sample_rate must be 16000")
        if self.start_timeout_seconds <= 0:
            raise ASRConfigurationError("Bailian start timeout must be positive")
        if self.finish_timeout_seconds <= 0:
            raise ASRConfigurationError("Bailian finish timeout must be positive")
        try:
            provider_language_code(self.language, allow_auto=True)
        except ValueError:
            raise ASRConfigurationError("invalid language configuration") from None
        build_bailian_endpoint(
            self.workspace_id,
            self.region,
            override=self.websocket_url,
        )

    @property
    def endpoint(self) -> str:
        return build_bailian_endpoint(
            self.workspace_id or "",
            self.region,
            override=self.websocket_url,
        )


class BailianSpeechRecognitionProvider(SpeechRecognitionProvider):
    """One duplex Bailian real-time ASR task over an async WebSocket."""

    def __init__(
        self,
        config: BailianConfig,
        *,
        connector: Connector | None = None,
        auth_supplier: AuthSupplier | None = None,
        credential_purpose: CredentialPurpose = CredentialPurpose.ASR,
    ) -> None:
        if credential_purpose not in (CredentialPurpose.ASR, CredentialPurpose.VERIFY_ASR):
            raise ASRConfigurationError("invalid credential purpose")
        self._auth_supplier = auth_supplier
        self.uses_supplied_credentials = auth_supplier is not None
        self._credential_purpose = credential_purpose
        self._config = config
        self._connector = connector
        self._websocket: Any | None = None
        self._receiver_task: asyncio.Task[None] | None = None
        self._transport_failed = asyncio.Event()
        self._start_signal: asyncio.Future[type[ASRError] | None] | None = None
        self._finish_signal: asyncio.Future[type[ASRError] | None] | None = None
        self._events: ProviderEvents[ASREvent] = ProviderEvents()
        self._task_id: str | None = None
        self._state = "idle"
        self._event_sequence = 0
        self._terminal_error: type[ASRError] | None = None
        self._terminal_event_emitted = False
        self._transport_close_result: asyncio.Future[bool] | None = None
        self._close_called = False
        self._generated_segment_sequence = 0
        self._active_generated_segment_id: str | None = None

    supports_borrowed_audio = True

    async def start(self) -> None:
        if self._state != "idle":
            raise ASRStateError("Bailian provider can only be started once")
        self._config.validate(supplied_auth=self.uses_supplied_credentials)
        if self._connector is None and (
            self._config.endpoint != build_bailian_endpoint(self._config.workspace_id, self._config.region)
        ):
            raise ASRConfigurationError("invalid production connection settings")
        self._task_id = str(uuid.uuid4())
        loop = asyncio.get_running_loop()
        self._start_signal = loop.create_future()
        self._finish_signal = loop.create_future()
        self._state = "connecting"

        supplier, self._auth_supplier = self._auth_supplier, None
        failure = None
        try:
            self._websocket = await open_bailian_socket(
                connector=self._connector,
                endpoint=self._config.endpoint,
                workspace=self._config.workspace_id,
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

        self._state = "starting"
        self._receiver_task = asyncio.create_task(
            self._receive_messages(),
            name=f"bailian-asr-receiver-{self._task_id}",
        )
        try:
            await self._websocket.send(self._run_task_message())
            signal = await asyncio.wait_for(
                asyncio.shield(self._start_signal),
                timeout=self._config.start_timeout_seconds,
            )
            if signal is not None:
                raise signal(signal.code)
            if self._state != "started":
                raise ASRProtocolError(
                    "Bailian task start completed in an invalid state"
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
            raise ASRStateError("Bailian task is not ready for audio")
        if not isinstance(pcm, (bytes, memoryview)):
            raise TypeError("invalid PCM buffer")
        if not pcm:
            return
        assert self._websocket is not None
        try:
            await self._websocket.send(pcm)
        except asyncio.CancelledError:
            raise
        except Exception as error:
            normalized = self._normalize_runtime_error(error)
        else:
            return
        self._publish_failure(normalized)
        self.abort()
        raise normalized

    async def finish(self) -> None:
        try:
            await self.finish_input()
        finally:
            await self._close_transport()

    async def finish_input(self) -> None:
        # The Session records the vendor's terminal reply separately from
        # transport cleanup. Direct legacy consumers still use finish().
        if self._terminal_error is not None:
            raise self._terminal_error(self._terminal_error.code)
        if self._state != "started":
            if self._state == "completed":
                return
            raise ASRStateError("Bailian task cannot finish before it starts")
        assert self._websocket is not None
        assert self._finish_signal is not None
        self._state = "finishing"
        failure = None
        try:
            await self._websocket.send(self._finish_task_message())
            signal = await asyncio.wait_for(
                asyncio.shield(self._finish_signal),
                timeout=self._config.finish_timeout_seconds,
            )
            if signal is not None:
                raise signal(signal.code)
        except asyncio.CancelledError:
            self.abort()
            raise
        except Exception as error:
            failure = self._normalize_runtime_error(error)
        if failure is not None:
            self._publish_failure(failure)
            self.abort()
            raise failure

    def events(self) -> AsyncIterator[ASREvent]:
        return self._events.events()

    async def wait_transport_failure(self) -> None:
        await self._transport_failed.wait()
        raise self._terminal_error(self._terminal_error.code)

    def transport_failure(self) -> ASRError | None:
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
        self._resolve_signal(self._start_signal, ASRStateError)
        self._resolve_signal(self._finish_signal, ASRStateError)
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
                    ASRTransportError("Bailian WebSocket closed before task completion")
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
            raise ASRProtocolError("Bailian server returned unexpected binary data")
        try:
            data = json.loads(message)
        except (TypeError, json.JSONDecodeError):
            raise ASRProtocolError("Bailian server returned invalid JSON") from None
        if not isinstance(data, dict):
            raise ASRProtocolError("Bailian server payload must be a JSON object")
        header = data.get("header")
        payload = data.get("payload", {})
        if not isinstance(header, dict) or not isinstance(payload, dict):
            raise ASRProtocolError("Bailian server payload is missing header or payload")
        event_name = header.get("event")
        if not isinstance(event_name, str):
            raise ASRProtocolError("Bailian server payload is missing an event name")

        if event_name == "task-started":
            if self._state != "starting":
                raise ASRProtocolError("Bailian task-started arrived out of order")
            self._state = "started"
            self._publish_event(
                ASREvent(
                    event_type=ASREventType.STREAM_STARTED,
                    provider_event_id=self._provider_event_id(header),
                )
            )
            self._resolve_signal(self._start_signal, None)
            return False

        if event_name == "result-generated":
            if self._state not in {"started", "finishing"}:
                raise ASRProtocolError("Bailian result arrived before task-started")
            sentence = payload.get("output", {}).get("sentence")
            if not isinstance(sentence, dict):
                raise ASRProtocolError("Bailian result is missing output.sentence")
            if sentence.get("heartbeat") is True:
                return False
            text = sentence.get("text")
            if not isinstance(text, str):
                raise ASRProtocolError("Bailian result sentence text must be a string")
            is_final = sentence.get("sentence_end") is True
            confidence = sentence.get("confidence")
            segment_id = self._segment_id(sentence, is_final=is_final)
            self._publish_event(
                ASREvent(
                    event_type=(
                        ASREventType.FINAL_RESULT
                        if is_final
                        else ASREventType.PARTIAL_RESULT
                    ),
                    provider_event_id=self._provider_event_id(header),
                    segment_id=segment_id,
                    text=text,
                    is_final=is_final,
                    begin_time_ms=self._optional_int(sentence.get("begin_time")),
                    end_time_ms=self._optional_int(sentence.get("end_time")),
                    confidence=self._optional_float(confidence),
                )
            )
            return False

        if event_name == "task-finished":
            if self._state != "finishing":
                raise ASRProtocolError("Bailian task finished outside normal stop")
            self._state = "completed"
            self._publish_event(
                ASREvent(
                    event_type=ASREventType.STREAM_COMPLETED,
                    provider_event_id=self._provider_event_id(header),
                )
            )
            self._terminal_event_emitted = True
            self._resolve_signal(self._finish_signal, None)
            self._close_events()
            return True

        if event_name == "task-failed":
            message = header.get("error_message")
            kind = ASRIdleTimeoutError if message == "request timeout after 23 seconds." else ASRRemoteTaskError
            self._publish_failure(kind(kind.code))
            return True

        return False

    def _publish_event(self, event: ASREvent) -> None:
        self._events.put(event)

    def _publish_failure(self, error: ASRError) -> None:
        if self._terminal_event_emitted:
            return
        kind = type(error)
        self._terminal_error = kind
        self._transport_failed.set()
        self._state = "failed"
        self._terminal_event_emitted = True
        self._events.close(
            ASREvent(
                event_type=ASREventType.STREAM_ERROR,
                provider_event_id=self._next_generated_event_id(),
            )
        )
        self._resolve_signal(self._start_signal, kind)
        self._resolve_signal(self._finish_signal, kind)

    def _run_task_message(self) -> str:
        assert self._task_id is not None
        parameters: dict[str, object] = {
            "format": "pcm",
            "sample_rate": self._config.sample_rate,
        }
        language_hint = provider_language_code(
            self._config.language,
            allow_auto=True,
        )
        if language_hint is not None:
            parameters["language_hints"] = [language_hint]
        if self._config.heartbeat:
            parameters["heartbeat"] = True
        return json.dumps(
            {
                "header": {
                    "action": "run-task",
                    "task_id": self._task_id,
                    "streaming": "duplex",
                },
                "payload": {
                    "task_group": "audio",
                    "task": "asr",
                    "function": "recognition",
                    "model": self._config.model,
                    "parameters": parameters,
                    "input": {},
                },
            },
            ensure_ascii=False,
            separators=(",", ":"),
        )

    def _finish_task_message(self) -> str:
        assert self._task_id is not None
        return json.dumps(
            {
                "header": {
                    "action": "finish-task",
                    "task_id": self._task_id,
                    "streaming": "duplex",
                },
                "payload": {"input": {}},
            },
            ensure_ascii=False,
            separators=(",", ":"),
        )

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
            raise ASRProviderError(ASRProviderError.code)

    def _close_events(self) -> None:
        self._events.close()

    def _provider_event_id(self, header: dict[str, Any]) -> str:
        for key in ("event_id", "message_id"):
            value = header.get(key)
            if value is not None:
                return normalized_id(value, self._next_generated_event_id)
        return self._next_generated_event_id()

    def _next_generated_event_id(self) -> str:
        self._event_sequence += 1
        return f"{self._task_id or 'unstarted'}:{self._event_sequence}"

    def _segment_id(
        self,
        sentence: dict[str, Any],
        *,
        is_final: bool,
    ) -> str:
        provider_segment_id = sentence.get("sentence_id")
        if provider_segment_id is not None:
            if is_final:
                self._active_generated_segment_id = None
            return normalized_id(provider_segment_id, self._next_generated_event_id)

        if self._active_generated_segment_id is None:
            self._generated_segment_sequence += 1
            self._active_generated_segment_id = (
                f"{self._task_id or 'unstarted'}:segment:"
                f"{self._generated_segment_sequence}"
            )
        segment_id = self._active_generated_segment_id
        if is_final:
            self._active_generated_segment_id = None
        return segment_id

    @staticmethod
    def _resolve_signal(
        signal: asyncio.Future[type[ASRError] | None] | None,
        result: type[ASRError] | None,
    ) -> None:
        if signal is not None and not signal.done():
            signal.set_result(result)

    @staticmethod
    def _optional_int(value: Any) -> int | None:
        if value is None:
            return None
        try:
            return int(value)
        except (TypeError, ValueError) as error:
            raise ASRProtocolError("Bailian timestamp must be an integer") from error

    @staticmethod
    def _optional_float(value: Any) -> float | None:
        if value is None:
            return None
        try:
            return float(value)
        except (TypeError, ValueError) as error:
            raise ASRProtocolError("Bailian confidence must be numeric") from error

    @staticmethod
    def _normalize_connection_error(error: BaseException) -> ASRError:
        status_code = getattr(error, "status_code", None)
        response = getattr(error, "response", None)
        if status_code is None and response is not None:
            status_code = getattr(response, "status_code", None)
        if isinstance(error, CredentialUnavailable) or status_code in (401, 403):
            return ASRAuthenticationError("Bailian authentication failed")
        if isinstance(error, TimeoutError):
            return ASRTimeoutError("Bailian WebSocket connection timed out")
        return ASRProviderError("Bailian WebSocket connection failed")

    @staticmethod
    def _normalize_runtime_error(error: BaseException) -> ASRError:
        if isinstance(error, ASRError):
            return type(error)(error.code)
        if isinstance(error, EventOverflow):
            return ASRProtocolError(str(error))
        if isinstance(error, TimeoutError):
            return ASRTimeoutError("Bailian WebSocket operation timed out")
        if isinstance(error, (ConnectionClosed, OSError)):
            return ASRTransportError("Bailian WebSocket transport interrupted")
        return ASRProviderError("Bailian WebSocket operation failed")
