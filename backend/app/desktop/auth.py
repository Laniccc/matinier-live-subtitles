from __future__ import annotations

import asyncio
import logging
import math
import re
import ssl
import time
import unicodedata
from collections.abc import Awaitable, Callable
from enum import StrEnum
from typing import Any, Protocol

from websockets.asyncio.client import connect


class CredentialPurpose(StrEnum):
    ASR = "asr_connect"
    TRANSLATION = "translation_connect"
    VERIFY_ASR = "verify_asr"
    VERIFY_TRANSLATION = "verify_translation"
    TRANSLATION_REQUEST = "translation_request"


class CredentialUnavailable(Exception):
    pass


class CredentialLease:
    """Owns one mutable response buffer, without retaining an auth header."""

    __slots__ = ("_key", "_deadline", "_used", "_released")

    def __init__(self, key: bytearray, *, deadline: float) -> None:
        self._key: bytearray | None = key
        now = time.monotonic()
        self._deadline = min(deadline, now + 5) if math.isfinite(deadline) else now
        self._used = False
        self._released = asyncio.Event()

    def authorization(self) -> str:
        buffer = self._key
        if buffer is None or self._used or self._deadline <= time.monotonic():
            self.close()
            raise CredentialUnavailable("credential_unavailable")
        self._used = True
        try:
            if not 1 <= len(buffer) <= 1024:
                raise CredentialUnavailable("credential_unavailable")
            invalid = False
            try:
                key = buffer.decode("utf-8")
            except UnicodeError:
                invalid = True
            if invalid or not key.strip() or any(
                unicodedata.category(char) == "Cc" for char in key
            ):
                raise CredentialUnavailable("credential_unavailable")
            return "Bearer " + key
        finally:
            self.close()

    def close(self) -> None:
        self._wipe()
        self._used = True
        self._released.set()

    def _wipe(self) -> None:
        buffer = getattr(self, "_key", None)
        if buffer is not None:
            for index in range(len(buffer)):
                buffer[index] = 0
            self._key = None

    def __del__(self) -> None:
        # Best effort if abandoned. Event notification belongs to explicit
        # close on the owner loop, never to finalization.
        self._wipe()

    async def wait_released(self) -> None:
        """A future IPC adapter can send Done after the owned response is wiped."""
        await self._released.wait()


class AuthSupplier(Protocol):
    def __call__(self, purpose: CredentialPurpose) -> Awaitable[CredentialLease]:
        """Transfer ownership on return; close any unreturned lease on error/cancel."""
        ...


class _DirectConnect(connect):
    def process_redirect(self, exc: Exception) -> Exception:
        # Keep the original status for fixed 401/403 classification without
        # following Location or forwarding the Authorization header.
        return exc


# An independent disabled logger also blocks DEBUG at directly attached handlers.
WIRE_LOGGER = logging.Logger("matinier.provider.wire")
WIRE_LOGGER.disabled = True
WIRE_LOGGER.propagate = False


def secure_tls_context() -> ssl.SSLContext:
    # create_default_context() would read SSLKEYLOGFILE and can create the file.
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.load_default_certs(ssl.Purpose.SERVER_AUTH)
    return context


def valid_workspace(workspace: str) -> bool:
    return re.fullmatch(r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?", workspace) is not None


def clear_request_auth(connection: Any) -> None:
    request = getattr(connection, "request", None)
    headers = getattr(request, "headers", None)
    if headers is not None and "Authorization" in headers:
        del headers["Authorization"]


async def open_bailian_socket(
    *, connector: Callable[..., Awaitable[Any]] | None,
    endpoint: str, workspace: str | None, web_key: str | None,
    auth_supplier: AuthSupplier | None, web_proxy: str | None,
    purpose: CredentialPurpose, start_timeout: float,
) -> Any:
    lease = None
    opening = None
    connection = None
    headers: dict[str, str] = {}
    options: dict[str, Any] = {
        "additional_headers": headers,
        "open_timeout": start_timeout,
        "close_timeout": .5,
        "ping_interval": 20,
        "ping_timeout": 20,
        "proxy": web_proxy if auth_supplier is None else None,
        "compression": None,
        "write_limit": 8192,
        "max_size": 65536,
        "max_queue": 8,
        "logger": WIRE_LOGGER,
    }
    if endpoint.startswith("wss://"):
        options["ssl"] = secure_tls_context()
    if auth_supplier is None and web_proxy and web_proxy.lower().startswith("https://"):
        # websockets otherwise asks asyncio to build the HTTPS proxy TLS context.
        options["proxy_ssl"] = secure_tls_context()
    try:
        if auth_supplier is not None:
            lease = await auth_supplier(purpose)
            headers["Authorization"] = lease.authorization()
        elif web_key:
            headers["Authorization"] = "Bearer " + web_key
        else:
            raise CredentialUnavailable("credential_unavailable")
        if workspace is not None:
            headers["X-DashScope-WorkSpace"] = workspace
        opening = (connector or _DirectConnect)(endpoint, **options)
        connection = await opening
        return connection
    finally:
        headers.clear()
        try:
            clear_request_auth(connection)
            # websockets 16.1.1 keeps the last ClientConnection on the connector,
            # including after a failed handshake. Options refer to the same dict.
            clear_request_auth(getattr(opening, "connection", None))
            connector_headers = getattr(opening, "additional_headers", None)
            if connector_headers is not None and "Authorization" in connector_headers:
                del connector_headers["Authorization"]
        finally:
            if lease is not None:
                lease.close()


def abort_socket(socket: Any) -> None:
    transport = getattr(socket, "transport", None)
    if transport is not None:
        transport.abort()


async def close_socket(connection: Any, receiver: asyncio.Task | None) -> None:
    if receiver is not None and receiver is not asyncio.current_task():
        receiver.cancel()
    try:
        if connection is not None:
            try:
                async with asyncio.timeout(.55):
                    await connection.close()
            finally:
                abort_socket(connection)
    finally:
        if receiver is not None and receiver is not asyncio.current_task():
            _, pending = await asyncio.wait((receiver,), timeout=.1)
            if pending:
                raise TimeoutError("provider_receiver_cleanup_timeout")
