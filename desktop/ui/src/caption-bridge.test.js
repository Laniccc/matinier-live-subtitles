import test from 'node:test';
import assert from 'node:assert/strict';
import { CaptionBridge, recoverHistory } from './caption-bridge.js';

test('late epochs, revisions, draft batching and final replacement', () => {
  let callback, renders = 0, rows = [];
  const bridge = new CaptionBridge('current', value => { renders++; rows = value; }, (f,delay) => { assert.equal(delay,125); callback = f; return 1; }, () => {});
  const message = (epoch, rev, status, text) => ({schema_version: 1, session_id: epoch, topic:'caption', type: 'caption.upsert', payload: {segment_id:'segment', revision:rev, status, text}});
  bridge.receive(message('old', 1, 'final', 'old'));
  bridge.receive(message('current', 1, 'draft', 'one'));
  bridge.receive(message('current', 2, 'draft', 'two'));
  assert.equal(renders, 0);
  callback();
  assert.equal(rows[0].text, 'two');
  bridge.receive(message('current', 3, 'final', 'final'));
  bridge.receive(message('current', 4, 'draft', 'late'));
  assert.equal(rows[0].text, 'final');
  bridge.dispose();
  bridge.receive(message('current', 5, 'final', 'late'));
  assert.equal(renders, 2);
});

test('history consumes bounded pages and chunks without starting providers', async () => {
  const calls=[];
  const answers=[
    {generation:4, cursor:'next', done:false, items:[{lane:0,segment_id:'a',revision:1,reference:'ref'}]},
    {text:'你好',next_offset:6,done:false},
    {text:'😀',next_offset:10,done:true},
    {generation:4,cursor:'',done:true,items:[{lane:1,segment_id:'b',revision:1,text:'translation'}]},
  ];
  const invoke = async (name, args) => {
    calls.push(name);
    if (name === 'history_request') return;
    return {state:'available',data:{data:answers.shift()}};
  };
  const rows = await recoverHistory(invoke,'aa'.repeat(16), async () => {});
  assert.equal(rows.length,2);
  assert.equal(rows[0].text,'你好😀');
  assert.ok(calls.every(name => name === 'history_request' || name === 'history_poll'));
});

test('history retries failures at most twice', async () => {
  let requests = 0;
  const invoke = async name => { if (name === 'history_request') requests++; else return {state:'failed'}; };
  await assert.rejects(recoverHistory(invoke,'aa'.repeat(16), async () => {}));
  assert.equal(requests,3);
});

test('high-frequency bilingual revisions ignore stale and cross-topic data', () => {
  let pending, rows = [], schedules = 0;
  const bridge = new CaptionBridge('epoch', value => { rows = value; }, fn => { schedules++; pending=fn; return 1; }, () => {});
  for (let revision=1; revision<=500; revision++) {
    for (const [topic,type] of [['caption','caption.upsert'],['translation','translation.upsert']]) {
      bridge.receive({schema_version:1,session_id:'epoch',topic,type,payload:{segment_id:'same',revision,status:'draft',text:String(revision)}});
    }
  }
  assert.equal(schedules,1);
  pending();
  assert.equal(rows.length,2);
  assert.ok(rows.every(row => row.revision===500));
  bridge.receive({schema_version:1,session_id:'epoch',topic:'translation',type:'caption.upsert',payload:{segment_id:'same',revision:501,status:'final',text:'bad'}});
  assert.ok(rows.every(row => row.revision===500));
  bridge.receive({schema_version:1,session_id:'epoch',topic:'caption',type:'caption.upsert',payload:{segment_id:'same',revision:501,status:'final',text:'done'}});
  assert.equal(rows.find(row => row.lane==='source').text,'done');
  bridge.dispose();
});

test('visible finals and duplicate window stay bounded and one draft per lane', () => {
  let rows=[];
  const bridge=new CaptionBridge('epoch', value => { rows=value; }, () => 1, () => {});
  for(let index=0;index<1400;index++) {
    bridge.receive({schema_version:1,session_id:'epoch',topic:'caption',type:'caption.upsert',payload:{segment_id:`s-${index}`,revision:1,status:'final',text:'word'}});
  }
  assert.equal(rows.length,256);
  assert.equal(bridge.finalIds.size,1024);
  assert.ok(bridge.bytes + bridge.seenBytes <= 2*1024*1024);
  bridge.receive({schema_version:1,session_id:'epoch',topic:'caption',type:'caption.upsert',payload:{segment_id:'s-1399',revision:2,status:'draft',text:'old'}});
  assert.equal(rows.at(-1).text,'word');
  for(const id of ['first','second']) bridge.receive({schema_version:1,session_id:'epoch',topic:'translation',type:'translation.upsert',payload:{segment_id:id,revision:1,status:'draft',text:id}});
  bridge.flush();
  assert.equal(rows.filter(row=>row.lane==='translation' && row.status==='draft').length,1);
  assert.ok(rows.length<=256);
  bridge.dispose();
  assert.equal(bridge.bytes,0);
  assert.equal(bridge.seenBytes,0);
});
