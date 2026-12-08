from __future__ import annotations

import asyncio
import hashlib
from collections import deque
from collections.abc import AsyncIterator
from dataclasses import dataclass, field
from typing import Generic, TypeVar


Event = TypeVar("Event")


@dataclass(slots=True)
class _Entry(Generic[Event]):
    event: Event = field(repr=False)
    bytes: int


def normalized_id(value: object, fallback) -> str:
    if type(value) not in (str, int):
        return fallback()
    # Provider-controlled identifiers become opaque stable IDs.
    return hashlib.sha256(str(value).encode("utf-8", errors="surrogatepass")).hexdigest()


class EventOverflow(Exception):
    pass


class ProviderEvents(Generic[Event]):
    """Bounded normalized messages; a fixed terminal error can always be read."""

    def __init__(self) -> None:
        self._entries: deque[_Entry[Event]] = deque()
        self._bytes = 0
        self._wake = asyncio.Event()
        self._closed = False
        self._failure: Event | None = None

    def put(self, event: Event) -> None:
        if self._closed:
            return
        # Reserve fixed envelope space and charge for the UTF-8 JSON text,
        # including the longest JSON escape per code point along this path.
        size = 512
        for char in event.text or "":
            if 0xD800 <= ord(char) <= 0xDFFF:
                raise EventOverflow("provider_event_invalid_text")
            if char in ('"', '\\'):
                size += 2
            elif ord(char) < 32:
                size += 6
            else:
                size += len(char.encode("utf-8"))
            # Upstream websocket messages are capped at 64 KiB. This bound is
            # independent of the desktop's smaller serialized output pages.
            if size > 65536:
                if event.event_type == "partial_result":
                    return
                raise EventOverflow("provider_event_too_large")
        for entry in self._entries:
            if (
                entry.event.event_type == "partial_result"
                and entry.event.segment_id == event.segment_id
                and event.event_type in ("partial_result", "final_result")
            ):
                self._entries.remove(entry)
                self._bytes -= entry.bytes
                break
        # Reserve one of 64 entries for a guaranteed terminal error.
        while len(self._entries) >= 63 or self._bytes + size > 512 * 1024 - 512:
            if event.event_type == "partial_result":
                return
            draft = next(
                (entry for entry in self._entries if entry.event.event_type == "partial_result"),
                None,
            )
            if draft is None:
                raise EventOverflow("provider_event_queue_full")
            self._entries.remove(draft)
            self._bytes -= draft.bytes
        self._entries.append(_Entry(event, size))
        self._bytes += size
        self._wake.set()

    def close(self, failure: Event | None = None) -> None:
        self._closed = True
        self._failure = failure
        self._wake.set()

    def discard(self) -> None:
        self._entries.clear()
        self._bytes = 0
        self.close()

    async def events(self) -> AsyncIterator[Event]:
        while True:
            if self._entries:
                entry = self._entries.popleft()
                self._bytes -= entry.bytes
                yield entry.event
                del entry
            elif self._closed:
                if self._failure is not None:
                    terminal, self._failure = self._failure, None
                    yield terminal
                return
            else:
                self._wake.clear()
                await self._wake.wait()
