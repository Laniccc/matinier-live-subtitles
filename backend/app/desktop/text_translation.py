"""Translate persisted desktop ASR finals without sending audio twice."""
from __future__ import annotations

import asyncio
import json
import time

from app.languages import validate_translation_pair
from app.translation.errors import (
    TranslationAuthenticationError, TranslationBackpressureError,
    TranslationProtocolError, TranslationProviderError, TranslationTimeoutError,
    TranslationTransportError,
)
from app.translation.models import TranslationEvent, TranslationEventType
from .auth import CredentialPurpose, CredentialUnavailable, secure_tls_context, valid_workspace


MODEL = "qwen-mt-lite"
MAX_RESPONSE = 65536


class TextTranslationSession:
    def __init__(self, config, credentials, handler, *, client_factory=None):
        self._verify = config.intent == "verify"
        self._source, self._target = validate_translation_pair(config.source, config.target)
        region = {"beijing": "cn-beijing", "singapore": "ap-southeast-1"}[config.region]
        if not valid_workspace(config.workspace):
            raise TranslationProtocolError("invalid translation workspace")
        self._url = f"https://{config.workspace}.{region}.maas.aliyuncs.com/compatible-mode/v1/chat/completions"
        self._credentials = credentials
        self._handler = handler
        self._client_factory = client_factory
        self._client = None
        self._queue = asyncio.Queue(maxsize=8)
        self._worker = None
        self._failure = None
        self._failed = asyncio.Event()

    async def start(self):
        import httpx

        self._client = (self._client_factory() if self._client_factory is not None else
                        httpx.AsyncClient(verify=secure_tls_context(), trust_env=False,
                                          follow_redirects=False, timeout=7))
        purpose = CredentialPurpose.VERIFY_TRANSLATION if self._verify else CredentialPurpose.TRANSLATION
        await self._translate("Hello.", "en", "zh", purpose)
        if not self._verify:
            self._worker = asyncio.create_task(self._consume())

    def enqueue(self, caption):
        if self._worker is None or self._failure is not None or self._worker.done():
            return
        try:
            self._queue.put_nowait(caption)
        except asyncio.QueueFull:
            self._fail(TranslationBackpressureError("translation queue full"))

    def _fail(self, error):
        if self._failure is None:
            self._failure = error
            self._failed.set()

    async def wait_failure(self):
        await self._failed.wait()
        raise self._failure

    async def _consume(self):
        while self._failure is None:
            caption = await self._queue.get()
            try:
                result = await self._translate(caption.text, self._source, self._target,
                                               CredentialPurpose.TRANSLATION_REQUEST)
                if self._failure is None and self._handler is not None:
                    await self._handler(TranslationEvent(
                        TranslationEventType.FINAL_RESULT, caption.provider_event_id, self._target,
                        segment_id=caption.segment_id, text=result,
                        begin_time_ms=caption.audio_start_ms, end_time_ms=caption.audio_end_ms,
                        received_at_ms=time.time_ns() // 1_000_000,
                    ))
            except Exception as error:
                self._fail(error)
            finally:
                self._queue.task_done()

    async def _translate(self, text, source, target, purpose):
        import httpx

        request = self._client.build_request("POST", self._url, headers={"Accept-Encoding": "identity"}, json={
            "model": MODEL,
            "messages": [{"role": "user", "content": text}],
            "translation_options": {"source_lang": source, "target_lang": target},
            "stream": False,
        })
        response = None
        try:
            async with asyncio.timeout(8):
                lease = await self._credentials(purpose)
                try:
                    request.headers["Authorization"] = lease.authorization()
                finally:
                    lease.close()
                await self._credentials.settle()
                try:
                    response = await self._client.send(request, stream=True, follow_redirects=False)
                finally:
                    request.headers.pop("Authorization", None)
                if response.status_code in (401, 403):
                    raise TranslationAuthenticationError("translation authorization rejected")
                if response.status_code != 200:
                    raise TranslationProviderError("translation service rejected the request")
                body = bytearray()
                async for chunk in response.aiter_bytes(chunk_size=4096):
                    if len(body) + len(chunk) > MAX_RESPONSE:
                        raise TranslationProtocolError("translation response exceeds limit")
                    body.extend(chunk)
                result = json.loads(body)["choices"][0]["message"]["content"]
                if not isinstance(result, str) or not result.strip():
                    raise TranslationProtocolError("translation response missing text")
                result.encode("utf-8")
                return result.strip()
        except CredentialUnavailable:
            raise TranslationAuthenticationError("translation credential unavailable") from None
        except (TimeoutError, httpx.TimeoutException):
            raise TranslationTimeoutError("translation request timed out") from None
        except httpx.HTTPError:
            raise TranslationTransportError("translation transport interrupted") from None
        except (ValueError, TypeError, KeyError, IndexError):
            raise TranslationProtocolError("invalid translation response") from None
        finally:
            request.headers.pop("Authorization", None)
            if response is not None:
                await response.aclose()

    async def finish(self):
        tasks = [asyncio.create_task(self._queue.join()), asyncio.create_task(self.wait_failure())]
        try:
            async with asyncio.timeout(10):
                done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                if tasks[1] in done:
                    tasks[1].result()
                if self._failure is not None:
                    raise self._failure
        except TimeoutError:
            raise TranslationTimeoutError("translation drain timed out") from None
        finally:
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)

    async def aclose(self):
        if self._worker is not None:
            self._worker.cancel()
            await asyncio.gather(self._worker, return_exceptions=True)
            self._worker = None
        while not self._queue.empty():
            self._queue.get_nowait()
            self._queue.task_done()
        if self._client is not None:
            await self._client.aclose()
            self._client = None
