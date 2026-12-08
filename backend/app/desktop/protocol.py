from __future__ import annotations

import json
import struct
import time
from dataclasses import dataclass
from typing import BinaryIO

HEADER = struct.Struct("<4sBBH16sQQI")
PCM = struct.Struct("<QQHH")
MAX_CONTROL = 4096
MAX_AUDIO = 704
MAX_LINE = 16384
QPC_SECOND = 10_000_000
AGE = 750 * 10_000
STAGE_DEADLINE = .100
SOURCE_FAILURES = frozenset({
    "source_failed", "source_idle_timeout", "source_timeout", "source_transport",
    "source_service_failed", "source_protocol", "source_audio", "source_caption",
})
TRANSLATION_FAILURES = frozenset({
    "translation_provider", "translation_timeout", "translation_transport",
    "translation_protocol", "translation_audio", "translation_caption", "translation_auth",
})


class ProtocolError(RuntimeError):
    def __init__(self):
        super().__init__("desktop_protocol_error")


class PipeError(RuntimeError):
    def __init__(self):
        super().__init__("desktop_pipe_error")


def zero(buffer: bytearray) -> None:
    for index in range(len(buffer)):
        buffer[index] = 0


class ReadBudget:
    def __init__(self):
        self.deadline = None


def read_exact(stream: BinaryIO, target: memoryview, *, eof: bool = False, deadline=None, packet=None) -> bool:
    offset = 0
    while offset < target.nbytes:
        try:
            with target[offset:] as remaining:
                count = stream.readinto(remaining)
        except OSError:
            raise PipeError() from None
        now = time.monotonic()
        limit = packet.deadline if packet is not None else deadline
        if limit is not None and now >= limit:
            raise PipeError()
        if not count:
            if eof and offset == 0:
                return False
            raise PipeError()
        if count < 0 or count > target.nbytes - offset:
            raise PipeError()
        if limit is None:
            if packet is not None:
                packet.deadline = now + STAGE_DEADLINE
            else:
                deadline = now + STAGE_DEADLINE
        offset += count
    return True


def write_exact(stream: BinaryIO, source: memoryview, *, deadline=None) -> None:
    if deadline is None:
        deadline = time.monotonic() + STAGE_DEADLINE
    offset = 0
    while offset < source.nbytes:
        if time.monotonic() >= deadline:
            raise PipeError()
        try:
            with source[offset:] as remaining:
                count = stream.write(remaining)
        except OSError:
            raise PipeError() from None
        if not count or count < 0 or count > source.nbytes - offset:
            raise PipeError()
        offset += count
    if time.monotonic() >= deadline:
        raise PipeError()


def _strict_json(buffer: memoryview) -> dict:
    def fields(pairs):
        result = {}
        for key, value in pairs:
            if key in result:
                raise ProtocolError()
            result[key] = value
        return result

    try:
        # This buffer is exclusively the control slot, never the PCM slot.
        parsed = json.loads(str(buffer, "utf-8", "strict"), object_pairs_hook=fields)
    except (UnicodeError, ValueError, RecursionError):
        raise ProtocolError() from None
    if type(parsed) is not dict:
        raise ProtocolError()
    return parsed


@dataclass(frozen=True, slots=True)
class Audio:
    sequence: int
    oldest_100ns: int
    signal_100ns: int
    output_index: int
    samples: int
    short_tail: bool


class Reader:
    """Single-owner reader. After read(), PCM remains owned here until release()."""

    def __init__(self, wire: BinaryIO):
        self.wire = wire
        self.audio = bytearray(MAX_AUDIO)
        self.control = bytearray(MAX_CONTROL)
        self.epoch = None
        self._control_sequence = 0
        self._audio_sequence = 0
        self._output_index = 0
        self._tail = False
        self._loan = False

    def read(self) -> Audio | dict | None:
        if self._loan:
            raise ProtocolError()
        try:
            budget = ReadBudget()
            with memoryview(self.audio) as slot:
                with slot[:HEADER.size] as prefix:
                    if not read_exact(self.wire, prefix, eof=True, packet=budget):
                        return None
                magic, version, kind, reserved, epoch, sequence, oldest, length = HEADER.unpack_from(slot)
                if (
                    magic != b"MAT2" or version != 2 or reserved != 0 or epoch == bytes(16)
                    or (self.epoch is not None and epoch != self.epoch)
                ):
                    raise ProtocolError()
                if kind == 1:
                    if oldest or length not in range(1, MAX_CONTROL + 1) or sequence != self._control_sequence:
                        raise ProtocolError()
                    with memoryview(self.control)[:length] as body:
                        read_exact(self.wire, body, packet=budget)
                        value = _strict_json(body)
                    if self.epoch is None:
                        self.epoch = epoch
                    self._control_sequence += 1
                    return value
                if (
                    kind != 2 or not oldest or self._tail or sequence != self._audio_sequence
                    or length not in range(PCM.size + 2, PCM.size + 641) or length % 2
                ):
                    raise ProtocolError()
                if self.epoch is None:
                    raise ProtocolError()
                with slot[HEADER.size:HEADER.size + PCM.size] as metadata:
                    read_exact(self.wire, metadata, packet=budget)
                signal, index, samples, flags = PCM.unpack_from(slot, HEADER.size)
                if (
                    index != self._output_index or signal < oldest
                    or not 1 <= samples <= 320 or length != PCM.size + samples * 2
                    or flags != int(samples < 320)
                ):
                    raise ProtocolError()
                with slot[HEADER.size + PCM.size:HEADER.size + length] as pcm:
                    read_exact(self.wire, pcm, packet=budget)
                self._audio_sequence += 1
                self._output_index += samples
                self._tail = bool(flags)
                self._loan = True
                return Audio(sequence, oldest, signal, index, samples, self._tail)
        finally:
            zero(self.control)
            if not self._loan:
                zero(self.audio)

    def borrow(self, packet: Audio) -> memoryview:
        if not self._loan:
            raise ProtocolError()
        return memoryview(self.audio)[HEADER.size + PCM.size:HEADER.size + PCM.size + packet.samples * 2].toreadonly()

    def release(self) -> None:
        zero(self.audio)
        self._loan = False
