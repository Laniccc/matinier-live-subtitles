from __future__ import annotations

import re
from dataclasses import dataclass

from app.languages import provider_language_code, validate_translation_pair
from .protocol import ProtocolError


@dataclass(frozen=True, slots=True)
class Connect:
    intent: str
    workspace: str
    region: str
    source: str
    target: str | None


def control_message(raw: dict) -> tuple[str, object]:
    op = raw.get("op")
    phase = raw.get("phase")
    fields = set(raw)
    if op == "start" and phase == "clock" and fields == {"op", "phase", "attempt"}:
        attempt = raw["attempt"]
        if type(attempt) is int and 1 <= attempt <= 3:
            return "clock", attempt
    if op == "start" and phase == "connect" and fields == {
        "op", "phase", "intent", "workspace", "region", "source", "target",
    }:
        intent, workspace, region, source, target = (raw[key] for key in ("intent", "workspace", "region", "source", "target"))
        if (
            intent in ("start", "verify") and type(workspace) is str
            and re.fullmatch(r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?", workspace)
            and region in ("beijing", "singapore") and type(source) is str
            and (target is None or type(target) is str)
        ):
            valid = True
            try:
                provider_language_code(source, allow_auto=target is None)
                if target is not None:
                    validate_translation_pair(source, target)
            except (TypeError, ValueError):
                valid = False
            if valid:
                return "connect", Connect(intent, workspace, region, source, target)
    if op == "stop" and phase in ("drain", "finish") and fields == {"op", "phase"}:
        return phase, None
    if op == "cancel" and fields == {"op"}:
        return "cancel", None
    if op == "cancel" and fields == {"op", "reason"} and raw['reason'] == 'device_changed':
        return "cancel", "device_changed"
    # W4 text operations are recognized only by their closed request shapes.
    if op == "snapshot" and fields == {"op", "generation", "cursor"}:
        generation, cursor = raw["generation"], raw["cursor"]
        if type(generation) is int and 0 <= generation < 2**63 and type(cursor) is str and re.fullmatch(r"[A-Za-z0-9_-]{0,256}", cursor):
            return "snapshot", dict(generation=generation, cursor=cursor)
    if op == "text_chunk" and fields == {"op", "generation", "offset", "reference"}:
        generation, offset, reference = raw["generation"], raw["offset"], raw["reference"]
        if all(type(i) is int and 0 <= i < 2**63 for i in (generation, offset)) and type(reference) is str and re.fullmatch(r"[A-Za-z0-9_-]{1,256}", reference):
            return "text_chunk", dict(generation=generation, offset=offset, reference=reference)
    raise ProtocolError()


class WindowsClock:
    def __init__(self):
        import ctypes

        self._ctypes = ctypes
        api = ctypes.WinDLL("kernel32", use_last_error=True)
        self._counter = api.QueryPerformanceCounter
        frequency_api = api.QueryPerformanceFrequency
        for function in (self._counter, frequency_api):
            function.argtypes = (ctypes.POINTER(ctypes.c_int64),)
            function.restype = ctypes.c_int
        frequency = ctypes.c_int64()
        if not frequency_api(ctypes.byref(frequency)) or frequency.value <= 0:
            raise ProtocolError()
        self.frequency = frequency.value

    def raw(self) -> int:
        ticks = self._ctypes.c_int64()
        if not self._counter(self._ctypes.byref(ticks)) or ticks.value < 0:
            raise ProtocolError()
        return ticks.value

    def now_100ns(self) -> int:
        return self.raw() * 10_000_000 // self.frequency
