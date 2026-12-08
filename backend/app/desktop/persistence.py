"""Desktop-only Final text storage. No generic event/payload persistence API."""
from __future__ import annotations

import sqlite3
from pathlib import Path
from itertools import chain

from .protocol import SOURCE_FAILURES, TRANSLATION_FAILURES
from .text_translation import MODEL


class StorageError(Exception):
    def __init__(self):
        super().__init__('desktop_storage_failed')


class DesktopRepository:
    APPLICATION_ID = 0x4D415443

    @classmethod
    def _check_identity(cls, connection):
        if (connection.execute('PRAGMA application_id').fetchone()[0] != cls.APPLICATION_ID
                or connection.execute('PRAGMA user_version').fetchone()[0] != 1):
            raise StorageError()
        for table in ('source_finals', 'translation_finals'):
            columns = {row[1]: row for row in connection.execute(f'PRAGMA table_info({table})')}
            for name in ('start_ms', 'end_ms'):
                column = columns.get(name)
                if column is None or column[2].upper() != 'INTEGER' or column[3] != 0:
                    raise StorageError()

    def __init__(self, connection: sqlite3.Connection, schema: str, *, new: bool):
        self.db = connection
        self.db.row_factory = sqlite3.Row
        self.db.execute('PRAGMA foreign_keys=ON')
        self.db.execute('PRAGMA temp_store=MEMORY')
        self.db.execute('PRAGMA busy_timeout=5000')
        try:
            if new:
                if self.db.execute('SELECT count(*) FROM sqlite_master').fetchone()[0]:
                    raise StorageError()
                # executescript includes its own transaction. It must not silently
                # commit a caller's transaction or partially initialize the schema.
                if self.db.in_transaction:
                    raise StorageError()
                self.db.executescript('BEGIN IMMEDIATE;\n' + schema + '\nCOMMIT;')
            self._check_identity(self.db)
        except BaseException:
            self.db.rollback()
            raise StorageError() from None

    @classmethod
    def open_history(cls, path: Path):
        if not path.is_absolute() or path.name != 'captions.sqlite3' or path.parent.name != 'Matinier':
            raise StorageError()
        connection = None
        try:
            connection = sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)
            return cls(connection, '', new=False)
        except BaseException:
            if connection is not None:
                connection.close()
            raise StorageError() from None

    @classmethod
    def open_local(cls, path: Path, schema: str):
        # The only caller supplies the Rust Known Folder bootstrap path.
        # Never retry initialization of a pre-existing empty/unknown file.
        if not path.is_absolute() or path.name != 'captions.sqlite3' or path.parent.name != 'Matinier':
            raise StorageError()
        created = False
        connection = None
        try:
            path.parent.mkdir(exist_ok=True, parents=False)
            if not path.exists():
                with path.open('xb'):
                    pass
                created = True
            else:
                probe = sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)
                try:
                    cls._check_identity(probe)
                finally:
                    probe.close()
            connection = sqlite3.connect(path)
            repo = cls(connection, schema, new=created)
            if connection.execute('PRAGMA journal_mode=WAL').fetchone()[0] != 'wal':
                raise StorageError()
            connection.execute('PRAGMA synchronous=FULL')
            return repo
        except BaseException:
            if connection is not None:
                connection.close()
            raise StorageError() from None

    def create(self, epoch: str, config, now_ms: int):
        from app.transcription.bailian import BailianConfig
        with self.db:
            self.db.execute('''INSERT INTO sessions
                (id,epoch,source_language,target_language,asr_model,translation_model,status,created_at_ms)
                VALUES(?,?,?,?,?,?,?,?)''',
                (epoch, epoch, config.source, config.target, BailianConfig(None, config.workspace).model,
                 MODEL if config.target else None, 'starting', now_ms))

    def state(self, session: str, status: str, cleanup: str = 'pending', reason=None, error=None):
        if status not in ('starting', 'running', 'finalizing', 'completed', 'cancelled', 'failed'):
            raise StorageError()
        if cleanup not in ('pending', 'complete', 'failed'):
            raise StorageError()
        if reason not in (None, 'user_stop', 'user_cancel', 'device_changed', 'system_interrupted', 'process_exited', 'pipeline_failed'):
            raise StorageError()
        if error not in SOURCE_FAILURES and error not in (None, 'credential_unavailable', 'protocol_failed', 'pipe_closed', 'cleanup_failed'):
            raise StorageError()
        with self.db:
            self.db.execute('''UPDATE sessions SET status=?,cleanup_status=?,stop_reason=?,error_code=?
                WHERE id=?''', (status, cleanup, reason, error, session))

    def generation(self, session: str) -> int:
        row = self.db.execute('SELECT final_generation FROM sessions WHERE id=?', (session,)).fetchone()
        if row is None:
            raise StorageError()
        return row[0]

    def translation_failure(self, session: str, code: str):
        if code not in TRANSLATION_FAILURES:
            raise StorageError()
        with self.db:
            self.db.execute('''CREATE TABLE IF NOT EXISTS translation_failures (
                session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                error_code TEXT NOT NULL
            ) STRICT''')
            self.db.execute('INSERT OR IGNORE INTO translation_failures VALUES (?, ?)', (session, code))
            self.db.execute("UPDATE sessions SET translation_status='failed' WHERE id=?", (session,))

    def has_final(self, session, segment, target=None):
        table = 'translation_finals' if target is not None else 'source_finals'
        query = f'SELECT 1 FROM {table} WHERE session_id=? AND segment_id=?'
        args = [session, segment]
        if target is not None:
            query += ' AND target_language=?'
            args.append(target)
        return self.db.execute(query, args).fetchone() is not None

    def final(self, caption, target=None):
        from app.captions.models import CaptionEvent
        from app.translation.models import TranslationCaption
        if not isinstance(caption, (CaptionEvent, TranslationCaption)) or not caption.is_final:
            raise StorageError()
        if type(caption.text) is not str or not caption.segment_id or len(caption.segment_id) > 128:
            raise StorageError()
        start = caption.audio_start_ms
        end = caption.audio_end_ms
        table = 'translation_finals' if target is not None else 'source_finals'
        columns = 'session_id,segment_id,revision,text,start_ms,end_ms'
        values = [caption.session_id, caption.segment_id, caption.revision, caption.text, start, end]
        if target is not None:
            columns += ',target_language'
            values.append(target)
        try:
            with self.db:
                status = self.db.execute('SELECT status FROM sessions WHERE id=?', (caption.session_id,)).fetchone()
                if status is None or status[0] not in ('starting', 'running', 'finalizing'):
                    return False
                if self.has_final(caption.session_id, caption.segment_id, target):
                    return False
                self.db.execute(f'INSERT INTO {table} ({columns}) VALUES ({",".join("?" for _ in values)})', values)
                if target is not None:
                    self._align_translation(caption.session_id, caption.segment_id, target, start, end)
                else:
                    # Only translations overlapping this new segment, lacking
                    # a true overlap, or lacking time can change their links.
                    affected = self.db.execute('''SELECT t.segment_id,t.target_language,t.start_ms,t.end_ms
                        FROM translation_finals t WHERE t.session_id=? AND (
                            t.start_ms IS NULL OR t.end_ms IS NULL
                            OR (? IS NOT NULL AND ? IS NOT NULL AND ?<=t.end_ms AND t.start_ms<=?)
                            OR NOT EXISTS(SELECT 1 FROM translation_final_sources a CROSS JOIN source_finals s
                                ON s.session_id=a.session_id AND s.segment_id=a.source_segment_id
                                WHERE a.session_id=t.session_id AND a.translation_segment_id=t.segment_id
                                AND a.target_language=t.target_language AND s.start_ms<=t.end_ms AND t.start_ms<=s.end_ms))''',
                        (caption.session_id, start, end, start, end))
                    for segment, language, translated_start, translated_end in affected:
                        self._align_translation(caption.session_id, segment, language, translated_start, translated_end)
                self.db.execute('UPDATE sessions SET final_generation=final_generation+1 WHERE id=?', (caption.session_id,))
            return True
        except Exception:
            self.db.rollback()
            raise StorageError() from None

    def _align_translation(self, session, segment, target, start, end):
        self.db.execute('''DELETE FROM translation_final_sources
            WHERE session_id=? AND translation_segment_id=? AND target_language=?''', (session, segment, target))
        exact = self.db.execute('''SELECT f.segment_id FROM source_finals f
            JOIN sessions s ON s.id=f.session_id
            WHERE f.session_id=? AND f.segment_id=? AND s.translation_model=?''',
            (session, segment, MODEL)).fetchone()
        if exact is not None:
            rows = (exact,)
        elif start is None or end is None:
            rows = self.db.execute('''SELECT segment_id FROM source_finals WHERE session_id=?
                ORDER BY (start_ms IS NULL) DESC,start_ms DESC,rowid DESC LIMIT 1''', (session,))
        else:
            overlaps = self.db.execute('''SELECT segment_id FROM source_finals
                WHERE session_id=? AND start_ms<=? AND end_ms>=?
                ORDER BY start_ms,rowid''', (session, end, start))
            first = overlaps.fetchone()
            if first is not None:
                rows = chain((first,), overlaps)
            else:
                prior = self.db.execute('''SELECT segment_id FROM source_finals WHERE session_id=? AND start_ms<=?
                    ORDER BY start_ms DESC,rowid DESC LIMIT 1''', (session, end)).fetchone()
                if prior is not None:
                    rows = (prior,)
                else:
                    rows = self.db.execute('''SELECT segment_id FROM source_finals WHERE session_id=?
                        ORDER BY (start_ms IS NULL),start_ms,rowid LIMIT 1''', (session,))
        self.db.executemany('''INSERT INTO translation_final_sources
            (session_id,translation_segment_id,target_language,source_segment_id) VALUES(?,?,?,?)''',
            ((session, segment, target, row[0]) for row in rows))

    def aligned(self, session, segment, target):
        return tuple(row[0] for row in self.db.execute('''SELECT a.source_segment_id
            FROM translation_final_sources a JOIN source_finals s
            ON s.session_id=a.session_id AND s.segment_id=a.source_segment_id
            WHERE a.session_id=? AND a.translation_segment_id=? AND a.target_language=?
            ORDER BY (s.start_ms IS NULL),s.start_ms,s.rowid''', (session, segment, target)))

    def close(self):
        self.db.close()
