from __future__ import annotations

import base64
import json


class SnapshotError(Exception):
    def __init__(self):
        super().__init__('snapshot_stale')


def encoded(value):
    return json.dumps(value, ensure_ascii=False, separators=(',', ':')).encode('utf-8')


def token(value):
    return base64.urlsafe_b64encode(encoded(value)).decode('ascii').rstrip('=')


def untoken(value):
    try:
        if len(value) > 256:
            raise SnapshotError()
        return json.loads(base64.urlsafe_b64decode(value + '=' * (-len(value) % 4)))
    except Exception:
        raise SnapshotError() from None


class Snapshot:
    PAGE_BYTES = 12288
    # Only metadata and bounded substrings are selected. The SQL engine never
    # returns an unbounded text column to Python during page or chunk reads.
    QUERY = '''SELECT start_ms,0 AS lane,segment_id,'' AS target,revision,end_ms,
        length(CAST(text AS BLOB)) AS bytes FROM source_finals WHERE session_id=? UNION ALL
        SELECT start_ms,1,segment_id,target_language,revision,end_ms,length(CAST(text AS BLOB))
        FROM translation_finals WHERE session_id=?'''

    def __init__(self, repo, session):
        self.repo, self.session = repo, session

    def _check(self, generation):
        if generation != self.repo.generation(self.session):
            raise SnapshotError()

    def _text(self, lane, segment, target, offset, count):
        table = 'source_finals' if lane == 0 else 'translation_finals'
        query = f'SELECT substr(CAST(text AS BLOB),?,?) FROM {table} WHERE session_id=? AND segment_id=?'
        args = [offset + 1, count, self.session, segment]
        if lane == 1:
            query += ' AND target_language=?'
            args.append(target)
        row = self.repo.db.execute(query, args).fetchone()
        if row is None:
            raise SnapshotError()
        piece = row[0]
        if piece and piece[0] & 0xC0 == 0x80:
            raise SnapshotError()
        # Strict decoder retains at most three trailing bytes. Return the last
        # complete scalar and advance by its actual UTF-8 byte count.
        import codecs
        try:
            return codecs.getincrementaldecoder('utf-8')('strict').decode(piece, final=False)
        except UnicodeError:
            raise SnapshotError() from None

    def page(self, generation, cursor, wrap):
        previous = None
        if cursor:
            parts = untoken(cursor)
            if not isinstance(parts, list) or len(parts) != 3 or parts[:2] != [self.session, generation]:
                raise SnapshotError()
            if (not isinstance(parts[2], list) or len(parts[2]) != 4
                    or (parts[2][0] is not None and type(parts[2][0]) is not int) or parts[2][1] not in (0, 1)
                    or type(parts[2][1]) is not int
                    or type(parts[2][2]) is not str or not 1 <= len(parts[2][2]) <= 128
                    or type(parts[2][3]) is not str or len(parts[2][3]) > 32):
                raise SnapshotError()
            previous = tuple(parts[2])
        current = self.repo.generation(self.session)
        if generation == 0 and not cursor:
            generation = current
        self._check(generation)
        rows = self.repo.db.execute('SELECT * FROM (' + self.QUERY + ') ORDER BY start_ms,lane,segment_id,target', (self.session, self.session))
        items, next_cursor, found = [], '', previous is None
        for row in rows:
            key = tuple(row[:4])
            if not found:
                found = key == previous
                continue
            item = dict(lane=row['lane'], segment_id=row['segment_id'], target=row['target'], revision=row['revision'], start_ms=row['start_ms'], end_ms=row['end_ms'], utf8_bytes=row['bytes'])
            reference = token([self.session, generation, row['lane'], row['segment_id'], row['target'], row['revision']])
            if row['bytes'] <= 1024:
                item['text'] = self._text(row['lane'], row['segment_id'], row['target'], 0, 1024)
            else:
                item['reference'] = reference
            candidate_cursor = token([self.session, generation, key])
            candidate = dict(generation=generation, items=items + [item], cursor=candidate_cursor, done=False)
            if len(items) == 64 or len(encoded(wrap(candidate))) > self.PAGE_BYTES:
                if not items:
                    raise SnapshotError()
                break
            items.append(item)
            next_cursor = candidate_cursor
        else:
            next_cursor = ''
        if not found:
            raise SnapshotError()
        self._check(generation)
        return dict(generation=generation, items=items, cursor=next_cursor, done=not next_cursor)

    def chunk(self, generation, reference, offset):
        parts = untoken(reference)
        if (not isinstance(parts, list) or len(parts) != 6 or parts[:2] != [self.session, generation]
                or type(parts[2]) is not int or parts[2] not in (0, 1)
                or type(parts[3]) is not str or not 1 <= len(parts[3]) <= 128
                or type(parts[4]) is not str or len(parts[4]) > 32
                or (parts[2] == 0 and parts[4] != '')
                or (parts[2] == 1 and not parts[4])
                or type(parts[5]) is not int or parts[5] <= 0
                or type(offset) is not int or offset < 0):
            raise SnapshotError()
        self._check(generation)
        _, _, lane, segment, target, revision = parts
        row = self.repo.db.execute('SELECT * FROM (' + self.QUERY + ') WHERE lane=? AND segment_id=? AND target=?', (self.session, self.session, lane, segment, target)).fetchone()
        if row is None or row['revision'] != revision:
            raise SnapshotError()
        if offset > row['bytes']:
            raise SnapshotError()
        text = self._text(lane, segment, target, offset, 1024)
        next_offset = offset + len(text.encode('utf-8'))
        result = dict(generation=generation, reference=reference, offset=offset, text=text, next_offset=next_offset, done=next_offset == row['bytes'])
        self._check(generation)
        return result
