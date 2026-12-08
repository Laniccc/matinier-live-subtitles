from __future__ import annotations

import asyncio
import struct
import threading
import time
from collections.abc import Awaitable, Callable
from typing import BinaryIO

from .auth import CredentialLease, CredentialPurpose, CredentialUnavailable
from .protocol import PipeError, ProtocolError, read_exact, write_exact, zero

MKEY = struct.Struct("<4sBBBB16s16sHH")
PURPOSES = {
    CredentialPurpose.ASR: 1,
    CredentialPurpose.TRANSLATION: 2,
    CredentialPurpose.VERIFY_ASR: 3,
    CredentialPurpose.VERIFY_TRANSLATION: 4,
    CredentialPurpose.TRANSLATION_REQUEST: 5,
}

class _Handoff:
    """The wire thread owns a buffer until it offers it to the lease caller."""

    def __init__(self):
        self._lock = threading.Lock()
        self._buffer = None
        self._cancelled = False

    def offer(self, buffer: bytearray) -> None:
        with self._lock:
            if self._cancelled:
                zero(buffer)
            else:
                self._buffer = buffer

    def take(self) -> bytearray | None:
        with self._lock:
            buffer, self._buffer = self._buffer, None
            return buffer

    def cancel(self) -> None:
        with self._lock:
            self._cancelled = True
            if self._buffer is not None:
                zero(self._buffer)
                self._buffer = None


class CredentialChannel:
    """One dedicated request and response stream, bound for its whole child lifetime."""

    def __init__(self, request: BinaryIO, response: BinaryIO, epoch: bytes, worker: Callable[..., Awaitable] = asyncio.to_thread):
        self._request = request
        self._response = response
        self._epoch = epoch
        self._worker = worker
        self._sequence = 0
        self._busy = False
        self._closed = False
        self._lease = None
        self._done = None
        self._handoff = None

    def _message(self, kind, purpose, request_id):
        return MKEY.pack(b"MKEY", 1, kind, purpose, 0, self._epoch, request_id, 0, 0)

    def _exchange(self, purpose, request_id, deadline, handoff):
        with memoryview(self._message(1, purpose, request_id)) as header:
            write_exact(self._request, header, deadline=deadline)
        prefix = bytearray(MKEY.size)
        with memoryview(prefix) as header:
            read_exact(self._response, header, deadline=deadline)
        magic, version, kind, reply_purpose, status, epoch, reply_id, length, reserved = MKEY.unpack(prefix)
        if (
            (magic, version, kind, reply_purpose, epoch, reply_id, reserved)
            != (b"MKEY", 1, 2, purpose, self._epoch, request_id, 0)
            or status not in range(4)
            or (status == 0 and not 1 <= length <= 1024)
            or (status != 0 and length != 0)
        ):
            raise ProtocolError()
        if status != 0:
            return
        work = bytearray(length)
        complete = False
        try:
            with memoryview(work) as key:
                read_exact(self._response, key, deadline=deadline)
            handoff.offer(work)
            complete = True
        finally:
            if not complete:
                zero(work)

    async def settle(self) -> None:
        if self._done is not None:
            task, self._done = self._done, None
            try:
                await asyncio.shield(task)
            except asyncio.CancelledError:
                self.cancel()
                raise
            if not task.result():
                self.cancel()
                raise CredentialUnavailable("credential_unavailable")
        if self._closed:
            raise CredentialUnavailable("credential_unavailable")

    async def __call__(self, purpose: CredentialPurpose) -> CredentialLease:
        if self._closed or self._busy or (
            self._sequence >= 3 and purpose != CredentialPurpose.TRANSLATION_REQUEST
        ):
            raise CredentialUnavailable("credential_unavailable")
        self._busy = True
        try:
            await self.settle()
            self._sequence += 1
            request_id = self._sequence.to_bytes(16, "little")
            purpose_id = PURPOSES[purpose]
            deadline = time.monotonic() + 5
            handoff = _Handoff()
            self._handoff = handoff
            try:
                await self._worker(self._exchange, purpose_id, request_id, deadline, handoff)
            except asyncio.CancelledError:
                self.cancel()
                raise
            except (ProtocolError, PipeError):
                self.cancel()
                raise CredentialUnavailable("credential_unavailable") from None
            except BaseException:
                self.cancel()
                raise
            finally:
                self._handoff = None
            buffer = handoff.take()
            if buffer is None:
                raise CredentialUnavailable("credential_unavailable")
            if self._closed or deadline <= time.monotonic():
                zero(buffer)
                raise CredentialUnavailable("credential_unavailable")
            lease = CredentialLease(buffer, deadline=deadline)
            self._lease = lease
            self._done = asyncio.create_task(self._acknowledge(lease, purpose_id, request_id, deadline))
            return lease
        finally:
            self._busy = False

    async def _acknowledge(self, lease, purpose, request_id, deadline):
        try:
            async with asyncio.timeout(max(0, deadline - time.monotonic())):
                await lease.wait_released()
            if self._closed:
                return False
            def done():
                if self._closed:
                    return False
                with memoryview(self._message(3, purpose, request_id)) as header:
                    write_exact(self._request, header, deadline=deadline)
                return True
            return await self._worker(done)
        except (TimeoutError, PipeError):
            return False
        finally:
            lease.close()
            self._lease = None

    def cancel(self) -> None:
        self._closed = True
        if self._handoff is not None:
            self._handoff.cancel()
        if self._lease is not None:
            self._lease.close()
