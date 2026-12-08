import asyncio
import json
from .protocol import MAX_LINE, ProtocolError, write_exact


class HistoryOutput:
    def __init__(self, wire):
        self.wire = wire
        self.sequence = 0

    async def emit(self, epoch, kind, **payload):
        line = (json.dumps(dict(protocol_version=2, epoch=epoch.hex(), sequence=self.sequence,
                                kind=kind, **payload), ensure_ascii=False, separators=(',', ':')) + '\n').encode('utf-8')
        if len(line) > MAX_LINE:
            raise ProtocolError()
        def write():
            with memoryview(line) as view:
                write_exact(self.wire, view)
        await asyncio.to_thread(write)
        self.sequence += 1
