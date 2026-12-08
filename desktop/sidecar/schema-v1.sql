-- The desktop initializer owns the transaction and sets foreign_keys before BEGIN.
-- This script is for a newly created desktop database.
PRAGMA application_id = 1296127043;
PRAGMA user_version = 1;

CREATE TABLE sessions (
    id TEXT PRIMARY KEY NOT NULL,
    epoch TEXT NOT NULL UNIQUE,
    source_type TEXT NOT NULL DEFAULT 'windows_system_mix'
        CHECK (source_type = 'windows_system_mix'),
    status TEXT NOT NULL CHECK (status IN (
        'created', 'starting', 'running', 'finalizing', 'completed', 'failed', 'cancelled'
    )),
    source_language TEXT NOT NULL,
    target_language TEXT,
    asr_model TEXT NOT NULL,
    translation_model TEXT,
    translation_status TEXT NOT NULL DEFAULT 'disabled' CHECK (translation_status IN (
        'disabled', 'starting', 'running', 'finalizing', 'completed', 'failed', 'cancelled'
    )),
    stop_reason TEXT CHECK (stop_reason IN (
        'user_stop', 'user_cancel', 'window_closed', 'device_changed',
        'system_interrupted', 'process_exited', 'pipeline_failed'
    )),
    error_code TEXT CHECK (length(error_code) BETWEEN 1 AND 64),
    cleanup_status TEXT NOT NULL DEFAULT 'pending'
        CHECK (cleanup_status IN ('pending', 'complete', 'failed')),
    final_generation INTEGER NOT NULL DEFAULT 0 CHECK (final_generation >= 0),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    started_at_ms INTEGER CHECK (started_at_ms >= created_at_ms),
    ended_at_ms INTEGER CHECK (ended_at_ms >= created_at_ms)
) STRICT;

CREATE TABLE source_finals (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    segment_id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 0),
    text TEXT NOT NULL,
    start_ms INTEGER CHECK (start_ms >= 0),
    end_ms INTEGER CHECK (end_ms >= 0 AND (start_ms IS NULL OR end_ms >= start_ms)),
    PRIMARY KEY (session_id, segment_id)
) STRICT;

CREATE TABLE translation_finals (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    segment_id TEXT NOT NULL,
    target_language TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 0),
    text TEXT NOT NULL,
    start_ms INTEGER CHECK (start_ms >= 0),
    end_ms INTEGER CHECK (end_ms >= 0 AND (start_ms IS NULL OR end_ms >= start_ms)),
    PRIMARY KEY (session_id, segment_id, target_language)
) STRICT;

CREATE TABLE translation_final_sources (
    session_id TEXT NOT NULL,
    translation_segment_id TEXT NOT NULL,
    target_language TEXT NOT NULL,
    source_segment_id TEXT NOT NULL,
    PRIMARY KEY (session_id, translation_segment_id, target_language, source_segment_id),
    FOREIGN KEY (session_id, translation_segment_id, target_language)
        REFERENCES translation_finals(session_id, segment_id, target_language) ON DELETE CASCADE,
    FOREIGN KEY (session_id, source_segment_id)
        REFERENCES source_finals(session_id, segment_id) ON DELETE CASCADE
) STRICT;

CREATE INDEX source_finals_snapshot
    ON source_finals (session_id, start_ms, segment_id);
CREATE INDEX translation_finals_snapshot
    ON translation_finals (session_id, start_ms, segment_id, target_language);
