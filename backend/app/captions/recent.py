"""Bounded duplicate window for the desktop's persisted-Final runtime."""
from collections import deque


class RecentEvents:
    MAX_ENTRIES = 1024
    MAX_BYTES = 512 * 1024

    def __init__(self):
        self.ids = set()
        self.fingerprints = {}
        self.entries = deque()
        self.bytes = 0

    def accept(self, identifier, fingerprint):
        if identifier in self.ids:
            return False
        duplicate = fingerprint in self.fingerprints
        # Count both identifiers and text retained by the fingerprint, including
        # conservative container overhead. Provider bounds limit single events.
        size = 512 + 4 * len(identifier)
        size += sum(4 * len(value) for value in fingerprint if isinstance(value, str))
        if size > self.MAX_BYTES:
            raise ValueError('caption_event_budget')
        while len(self.entries) >= self.MAX_ENTRIES or self.bytes + size > self.MAX_BYTES:
            old_id, old_fingerprint, old_size = self.entries.popleft()
            self.ids.remove(old_id)
            count = self.fingerprints[old_fingerprint] - 1
            if count:
                self.fingerprints[old_fingerprint] = count
            else:
                del self.fingerprints[old_fingerprint]
            self.bytes -= old_size
        self.entries.append((identifier, fingerprint, size))
        self.ids.add(identifier)
        self.fingerprints[fingerprint] = self.fingerprints.get(fingerprint, 0) + 1
        self.bytes += size
        return not duplicate
