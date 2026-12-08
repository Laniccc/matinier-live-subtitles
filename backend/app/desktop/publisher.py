from __future__ import annotations

import asyncio
from collections import deque

from app.captions.events import LiveEventEnvelope
from app.captions.publisher import LiveKitCaptionEventPublisher
from .snapshot import encoded


class DesktopPublisher(LiveKitCaptionEventPublisher):
    """Reuse the existing strict payload constructors and v1 business envelope."""

    def __init__(self, session_id, clock_ms):
        super().__init__(None, session_id=session_id, clock_ms=clock_ms)
        self.queues = {lane: deque() for lane in ('caption', 'translation', 'session')}
        self.bytes = dict.fromkeys(self.queues, 0)
        self.recovery = set()
        self.wake = asyncio.Event()

    async def _publish(self, topic, event_type, payload):
        final = getattr(payload, 'status', None) == 'final'
        if len(getattr(payload, 'text', '')) > 1024:
            if final:
                self.recovery.add(topic)
                self.wake.set()
            return
        envelope = LiveEventEnvelope(topic=topic, type=event_type, session_id=self._session_id,
            sent_at_ms=int(self._clock_ms()), payload=payload.model_dump(mode='json')).model_dump(mode='json')
        size = len(encoded(envelope)) + 160
        if size > 12288:
            if final:
                self.recovery.add(topic)
                self.wake.set()
            return
        queue = self.queues[topic]
        segment = envelope['payload'].get('segment_id')
        # Only Drafts for the same segment may be replaced. Final loss always
        # produces the explicit persisted-text recovery signal.
        for entry in tuple(queue):
            old, charged = entry
            if segment and old['payload'].get('segment_id') == segment and old['payload'].get('status') == 'draft':
                queue.remove(entry)
                self.bytes[topic] -= charged
        if len(queue) >= 64 or self.bytes[topic] + size > 512 * 1024:
            if final:
                self.recovery.add(topic)
                self.wake.set()
            return
        queue.append((envelope, size))
        self.bytes[topic] += size
        self.wake.set()

    async def next(self):
        while True:
            if self.recovery:
                self.recovery.clear()
                return 'error', dict(code='final_snapshot_required')
            for lane, queue in self.queues.items():
                if queue:
                    envelope, size = queue.popleft()
                    self.bytes[lane] -= size
                    return 'caption_event', dict(data=envelope)
            self.wake.clear()
            await self.wake.wait()

    @property
    def has_pending(self):
        return bool(self.recovery or any(self.queues.values()))
