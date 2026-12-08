from __future__ import annotations

from dataclasses import replace

from app.captions.reconciler import TranscriptReconciler
from app.translation.reconciler import TranslationReconciler
from .snapshot import Snapshot, SnapshotError


class DesktopRuntime:
    def __init__(self, config, epoch, clock, credentials, repository, publisher, provider_factory):
        self.config, self.epoch, self.clock = config, epoch, clock
        self.credentials, self.repository, self.publisher = credentials, repository, publisher
        self.provider_factory = provider_factory
        self.track_id = 'desktop-system-mix:' + epoch
        self.source_name = 'Windows system mix'
        self.source_type = 'windows_system_mix'
        self.source = TranscriptReconciler(session_id=epoch, bounded=True)
        self.translation = TranslationReconciler(session_id=epoch, source_language=config.source, target_language=config.target or '', bounded=True)
        self.snapshot = Snapshot(repository, epoch)
        self.terminal = False
        repository.create(epoch, config, clock.now_100ns() // 10000)
        self.translation_state('starting' if config.target else 'disabled')

    def sessions(self):
        return self.provider_factory(self.config, self.epoch, self.clock, self.credentials,
            source_handler=self.source_event, translation_handler=self.translation_event)

    async def source_event(self, event):
        if self.terminal or (event.segment_id and self.repository.has_final(self.epoch, event.segment_id)):
            return
        caption = self.source.consume(event)
        if caption is not None:
            if caption.is_final and not self.repository.final(caption):
                return
            if caption.is_final:
                self.source.release_persisted_final(caption.segment_id)
            await self.publisher.publish_caption(caption)
        return caption

    async def translation_event(self, event):
        if self.terminal or self.config.target is None or (event.segment_id and self.repository.has_final(self.epoch, event.segment_id, self.config.target)):
            return
        caption = self.translation.consume(event)
        if caption is not None:
            if caption.is_final:
                if not self.repository.final(caption, self.config.target):
                    return
                self.translation.release_persisted_final(caption.segment_id)
                caption = replace(caption, source_segment_ids=self.repository.aligned(self.epoch, caption.segment_id, self.config.target))
            await self.publisher.publish_translation(caption)

    def finish_state(self, graceful, failure, *, cleanup_failed=False):
        self.terminal = True
        business = 'completed' if graceful else ('cancelled' if failure in ('cancelled', 'device_changed') else 'failed')
        self.repository.state(self.epoch, business, 'failed' if cleanup_failed else 'complete',
            'user_stop' if graceful else ('device_changed' if failure == 'device_changed' else ('user_cancel' if failure == 'cancelled' else 'pipeline_failed')), None if failure in ('cancelled','device_changed') else failure)
        row = self.repository.db.execute('SELECT translation_status FROM sessions WHERE id=?', (self.epoch,)).fetchone()
        if row[0] not in ('failed', 'disabled'):
            self.translation_state(business)

    def translation_state(self, status):
        if status not in ('disabled','starting','running','finalizing','completed','failed','cancelled'):
            raise ValueError('desktop_translation_state')
        with self.repository.db:
            self.repository.db.execute('UPDATE sessions SET translation_status=? WHERE id=?', (status, self.epoch))

    async def translation_failed(self, code):
        self.repository.translation_failure(self.epoch, code)
        await self.publisher.publish_translation_status(
            status='failed', source_language=self.config.source,
            target_language=self.config.target, error_code=code,
        )

    def request(self, command, fields, wrap):
        try:
            if command == 'snapshot':
                return 'snapshot_page', self.snapshot.page(fields['generation'], fields['cursor'], wrap)
            return 'text_chunk', self.snapshot.chunk(fields['generation'], fields['reference'], fields['offset'])
        except SnapshotError:
            return 'error', dict(code='snapshot_stale')
