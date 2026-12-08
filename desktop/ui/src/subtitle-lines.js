const sentences = typeof Intl.Segmenter === 'function'
  ? new Intl.Segmenter(undefined, { granularity: 'sentence' }) : null;
const visibleHistory = 6;

export function subtitleLines(rows, lane) {
  const ordered = rows.filter(row => row.lane === lane && row.text.trim()).sort((a, b) => {
    const start = row => Number.isFinite(row.audio_start_ms) ? row.audio_start_ms : Infinity;
    return start(a) - start(b);
  });
  const lines = [];
  for (const row of ordered.slice(-visibleHistory)) {
    const parts = sentences?.segment(row.text) ?? row.text.matchAll(/[^。！？!?\n]+?(?:[。！？!?]+|\.(?=\s|$)|(?=\n|$))|[。！？!?]+/gu);
    for (const part of parts) {
      const {index} = part;
      const segment = part.segment ?? part[0];
      const text = segment.trim();
      if (text) lines.push({key: `${row.segment_id}:${index}`, text});
    }
  }
  return lines.slice(-visibleHistory);
}
