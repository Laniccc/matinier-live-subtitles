function textSize(value) {
  return Math.max(new TextEncoder().encode(value).byteLength, value.length * 2);
}

export class CaptionBridge {
  constructor(epoch, update, schedule = setTimeout, cancel = clearTimeout) {
    this.epoch = epoch;
    this.update = update;
    this.schedule = schedule;
    this.cancel = cancel;
    this.rows = new Map();
    this.sizes = new Map();
    this.finalIds = new Map();
    this.seenBytes = 0;
    this.bytes = 0;
    this.timer = null;
    this.disposed = false;
  }

  receive(envelope) {
    if (this.disposed || envelope?.schema_version !== 1 || envelope.session_id !== this.epoch) return;
    if (!['caption.upsert', 'translation.upsert'].includes(envelope.type)) return;
    if (envelope.topic !== (envelope.type === 'caption.upsert' ? 'caption' : 'translation')) return;
    const item = envelope.payload;
    if (!item || typeof item.segment_id !== 'string' || typeof item.text !== 'string' ||
        !Number.isSafeInteger(item.revision) || !['draft', 'final'].includes(item.status)) return;
    const lane = envelope.type === 'caption.upsert' ? 'source' : 'translation';
    const key = `${lane}:${item.segment_id}`;
    const previous = this.rows.get(key);
    if (this.finalIds.has(key) || (previous && item.revision <= previous.revision)) return;
    const row = { ...item, lane };
    const size = textSize(JSON.stringify(row)) + 256;
    if (size > 2 * 1024 * 1024) return;
    if (item.status === 'draft') {
      for (const [otherKey, other] of this.rows) {
        if (other.lane === lane && other.status === 'draft' && otherKey !== key) this.remove(otherKey);
      }
    }
    if (previous) this.remove(key);
    if (item.status === 'final') {
      const keySize = textSize(key) + 128;
      while (this.finalIds.size && (this.finalIds.size >= 1024 || this.seenBytes + keySize + size > 2 * 1024 * 1024)) {
        const oldest = this.finalIds.keys().next().value;
        this.seenBytes -= this.finalIds.get(oldest);
        this.finalIds.delete(oldest);
      }
      this.finalIds.set(key, keySize);
      this.seenBytes += keySize;
    }
    while (this.rows.size && (this.rows.size >= 256 || this.bytes + this.seenBytes + size > 2 * 1024 * 1024)) {
      this.remove(this.rows.keys().next().value);
    }
    if (this.bytes + this.seenBytes + size > 2 * 1024 * 1024) return;
    this.rows.set(key, row);
    this.sizes.set(key, size);
    this.bytes += size;
    if (item.status === 'final') this.flush();
    else if (this.timer === null) this.timer = this.schedule(() => this.flush(), 125);
  }

  remove(key) {
    this.bytes -= this.sizes.get(key) || 0;
    this.sizes.delete(key);
    this.rows.delete(key);
  }

  flush() {
    if (this.timer !== null) this.cancel(this.timer);
    this.timer = null;
    if (!this.disposed) this.update([...this.rows.values()]);
  }

  dispose() {
    this.disposed = true;
    if (this.timer !== null) this.cancel(this.timer);
    this.timer = null;
    this.rows.clear();
    this.sizes.clear();
    this.finalIds.clear();
    this.seenBytes = 0;
    this.bytes = 0;
  }
}

export async function recoverHistory(invoke, epoch, wait = ms => new Promise(resolve => setTimeout(resolve, ms))) {
  async function request(options) {
    await invoke('history_request', { epoch, generation: options.generation, cursor: options.cursor || '', reference: options.reference ?? null, offset: options.offset ?? null });
    for (let i = 0; i < 50; i++) {
      const result = await invoke('history_poll');
      if (result.state === 'available') return result.data.data;
      if (result.state === 'failed' || result.state === 'blocked') throw new Error('history_unavailable');
      await wait(100);
    }
    throw new Error('history_unavailable');
  }
  for (let attempt = 0; attempt < 3; attempt++) {
    try {
      let generation = 0, cursor = '', done = false;
      const rows = [], sizes = [];
      let retainedBytes = 0;
      while (!done) {
        const page = await request({generation, cursor});
        generation = page.generation;
        for (const item of page.items) {
          let text = item.text;
          if (item.reference) {
            let offset = 0, chunkDone = false, textBytes = 0;
            text = '';
            while (!chunkDone) {
              const chunk = await request({generation, reference:item.reference, offset});
              if (chunk.next_offset <= offset && !chunk.done) throw new Error('history_unavailable');
              textBytes += textSize(chunk.text);
              if (textBytes > 2 * 1024 * 1024) throw new Error('history_too_large');
              text += chunk.text;
              offset = chunk.next_offset;
              chunkDone = chunk.done;
            }
          }
          const row = {segment_id:item.segment_id, revision:item.revision, status:'final', text, lane:item.lane === 0 ? 'source' : 'translation', source_segment_ids:[]};
          const size = textSize(JSON.stringify(row)) + 256;
          if (size > 2 * 1024 * 1024) throw new Error('history_too_large');
          while (rows.length >= 256 || retainedBytes + size > 2 * 1024 * 1024) {
            rows.shift();
            retainedBytes -= sizes.shift();
          }
          rows.push(row);
          sizes.push(size);
          retainedBytes += size;
        }
        cursor = page.cursor;
        done = page.done;
        if (!done && !cursor) throw new Error('history_unavailable');
      }
      return rows;
    } catch (error) { if (error?.message === 'history_too_large' || attempt === 2) throw error; }
  }
  return [];
}
