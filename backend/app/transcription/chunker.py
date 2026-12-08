from __future__ import annotations

from collections.abc import Callable
from functools import lru_cache


@lru_cache(maxsize=8)
def zeroes(size: int) -> memoryview:
    return memoryview(bytes(size))


class AudioChunker:
    """Aggregate aligned PCM16 frames into provider-sized chunks."""

    def __init__(
        self,
        *,
        sample_rate: int = 16_000,
        channels: int = 1,
        sample_width_bytes: int = 2,
        chunk_duration_ms: int = 100,
    ) -> None:
        if sample_rate <= 0:
            raise ValueError("sample_rate must be positive")
        if channels <= 0:
            raise ValueError("channels must be positive")
        if sample_width_bytes != 2:
            raise ValueError("only PCM16 (2-byte samples) is supported")
        if chunk_duration_ms <= 0:
            raise ValueError("chunk_duration_ms must be positive")

        byte_milliseconds = (
            sample_rate * channels * sample_width_bytes * chunk_duration_ms
        )
        if byte_milliseconds % 1_000:
            raise ValueError("chunk duration must produce a whole number of bytes")

        self.sample_rate = sample_rate
        self.channels = channels
        self.sample_width_bytes = sample_width_bytes
        self.chunk_duration_ms = chunk_duration_ms
        self.bytes_per_chunk = byte_milliseconds // 1_000
        self._buffer = bytearray(self.bytes_per_chunk)
        self._used = 0
        self._stamp: float | None = None

    @property
    def buffered_bytes(self) -> int:
        return self._used

    @property
    def oldest_ms(self) -> float | None:
        return self._stamp

    def push(
        self,
        pcm: bytes | bytearray | memoryview,
        emit: Callable[[memoryview, float | None], None],
        captured_ms: float | None = None,
    ) -> None:
        with memoryview(pcm).cast("B") as source:
            if source.nbytes % self.sample_width_bytes:
                raise ValueError("PCM16 input must contain complete 2-byte samples")
            offset = 0
            while offset < source.nbytes:
                if captured_ms is not None:
                    self._stamp = (
                        captured_ms if self._stamp is None else min(self._stamp, captured_ms)
                    )
                size = min(source.nbytes - offset, self.bytes_per_chunk - self._used)
                with source[offset : offset + size] as piece, memoryview(self._buffer) as target:
                    target[self._used : self._used + size] = piece
                self._used += size
                offset += size
                if self._used == self.bytes_per_chunk:
                    self.finish_into(emit)

    def finish_into(self, emit: Callable[[memoryview, float | None], None]) -> None:
        if self._used:
            try:
                with memoryview(self._buffer)[: self._used] as view:
                    emit(view, self._stamp)
            finally:
                self.discard()

    def discard(self) -> None:
        if self._used:
            with memoryview(self._buffer) as target:
                target[: self._used] = zeroes(self.bytes_per_chunk)[: self._used]
        self._used = 0
        self._stamp = None

    def feed(self, pcm: bytes | bytearray | memoryview) -> list[bytes]:
        chunks: list[bytes] = []
        self.push(pcm, lambda view, _: chunks.append(bytes(view)))
        return chunks

    def flush(self) -> bytes | None:
        result: bytes | None = None

        def keep(view: memoryview, _: float | None) -> None:
            nonlocal result
            result = bytes(view)

        self.finish_into(keep)
        return result
