import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { build } from 'esbuild';
import { JSDOM } from '../../../frontend/node_modules/jsdom/lib/api.js';

test('settings uses native commands, config is entered separately, verify is explicit', async t => {
  const result = await build({entryPoints:['src/main.jsx'],bundle:true,write:false,format:'iife',jsx:'automatic',loader:{'.css':'empty'}});
  const dom = new JSDOM('<main id="root"></main>', {url:'http://tauri.localhost/index.html?window=settings',runScripts:'outside-only',pretendToBeVisual:true});
  t.after(() => dom.window.close());
  const calls=[];
  dom.window.__TAURI__={core:{invoke:async (name, args) => {
    calls.push({name,args});
    if(name==='desktop_poll') return {state:'stopped',endpoint:'fixture',events:[],can_start:true};
    if(name==='credential_status') return 'configured';
    return 'done';
  }}};
  dom.window.eval(result.outputFiles[0].text);
  await new Promise(resolve => setTimeout(resolve,100));
  const buttons=[...dom.window.document.querySelectorAll('button')];
  const setup=buttons.find(item => item.textContent==='配置密钥');
  setup.click();
  await new Promise(resolve => setTimeout(resolve,0));
  assert.equal(calls.filter(call => call.name==='credential_setup').length,1);
  assert.equal(calls.filter(call => call.name==='credential_verify').length,0);
  assert.ok(!dom.window.document.querySelector('input[type=password]'));
  assert.ok(calls.filter(call => call.name==='credential_setup').every(call => !call.args || Object.keys(call.args).length===0));
  const workspace=dom.window.document.querySelector('input');
  Object.getOwnPropertyDescriptor(dom.window.HTMLInputElement.prototype,'value').set.call(workspace,'example-workspace');
  workspace.dispatchEvent(new dom.window.Event('input',{bubbles:true}));
  await new Promise(resolve => setTimeout(resolve,0));
  buttons.find(item => item.textContent==='验证连接').click();
  await new Promise(resolve => setTimeout(resolve,0));
  assert.equal(calls.filter(call => call.name==='credential_verify').length,1);
  assert.equal(calls.find(call => call.name==='credential_verify').args.config.workspace,'example-workspace');
  assert.equal(dom.window.localStorage.length,0);
  assert.equal(dom.window.sessionStorage.length,0);
  assert.ok(calls.every(call => !('key' in (call.args || {})) && !('pcm' in (call.args || {}))));
  dom.window.close();
});

test('settings shows fixed failure without exposing native error text', async t => {
  const result = await build({entryPoints:['src/main.jsx'],bundle:true,write:false,format:'iife',jsx:'automatic',loader:{'.css':'empty'}});
  const dom = new JSDOM('<main id="root"></main>', {url:'http://tauri.localhost/index.html?window=settings',runScripts:'outside-only',pretendToBeVisual:true});
  t.after(() => dom.window.close());
  dom.window.__TAURI__={core:{invoke:async name => {
    if(name==='desktop_poll') return {state:'stopped',endpoint:'fixture',events:[],can_start:true};
    if(name==='credential_delete') throw new Error('private-diagnostic');
    return 'unknown';
  }}};
  dom.window.eval(result.outputFiles[0].text);
  await new Promise(resolve => setTimeout(resolve,100));
  [...dom.window.document.querySelectorAll('button')].find(item => item.textContent==='删除密钥').click();
  await new Promise(resolve => setTimeout(resolve,30));
  assert.match(dom.window.document.body.textContent,/操作未完成/);
  assert.doesNotMatch(dom.window.document.body.textContent,/private-diagnostic/);
  dom.window.close();
});

test('caption window suspends polling when hidden and resumes after reopening', async t => {
  const result = await build({entryPoints:['src/main.jsx'],bundle:true,write:false,format:'iife',jsx:'automatic',loader:{'.css':'empty'}});
  const dom = new JSDOM('<main id="root"></main>', {url:'http://tauri.localhost/index.html?window=captions',runScripts:'outside-only',pretendToBeVisual:true});
  t.after(() => dom.window.close());
  let hidden=false, polls=0;
  Object.defineProperty(dom.window.document,'hidden',{get:()=>hidden});
  dom.window.__TAURI__={core:{invoke:async name => {
    if(name==='desktop_poll') { polls++; return {state:'stopped',epoch:'fixture',events:[],can_start:true}; }
    return 'done';
  }}};
  dom.window.eval(result.outputFiles[0].text);
  await new Promise(resolve => setTimeout(resolve,100));
  assert.ok(polls>0);
  hidden=true;
  dom.window.document.dispatchEvent(new dom.window.Event('visibilitychange'));
  const before=polls;
  await new Promise(resolve => setTimeout(resolve,300));
  assert.equal(polls,before);
  hidden=false;
  dom.window.document.dispatchEvent(new dom.window.Event('visibilitychange'));
  await new Promise(resolve => setTimeout(resolve,80));
  assert.ok(polls>before);
});

test('compact overlay rolls new sentences and retains captions through polling failures', async t => {
  const native = JSON.parse(await readFile(new URL('../../src-tauri/tauri.conf.json', import.meta.url)));
  assert.equal(native.app.windows.find(window => window.label === 'captions').transparent, true);
  const result = await build({entryPoints:['src/main.jsx'],bundle:true,write:false,format:'iife',jsx:'automatic',loader:{'.css':'empty'}});
  const dom = new JSDOM('<main id="root"></main>', {url:'http://tauri.localhost/index.html?window=captions',runScripts:'outside-only',pretendToBeVisual:true});
  t.after(() => dom.window.close());
  const epoch = 'overlay-epoch';
  const event = (topic, id, text, ms) => ({schema_version:1, session_id:epoch, topic, type:`${topic}.upsert`,
    payload:{segment_id:id,text,audio_start_ms:ms,revision:1,status:'final'}});
  const events = [event('caption','s2','最新原文',1000), event('translation','t2','最新译文',1000),
    event('caption','s1','旧原文',0), event('translation','t1','旧译文',0)];
  const commands = [];
  const scrolls = [];
  let hidden = false;
  let failPoll = true;
  let background = 'translucent';
  dom.window.TextEncoder = TextEncoder;
  const element = dom.window.HTMLElement.prototype;
  Object.defineProperty(element, 'clientHeight', {get:() => 40});
  Object.defineProperty(element, 'scrollHeight', {get() { return this.querySelectorAll('p').length * 20; }});
  element.scrollTo = function (options) { scrolls.push(options); this.scrollTop = options.top; };
  dom.window.__TAURI__={core:{invoke:async name => {
    commands.push(name);
    if (name === 'desktop_poll') {
      if (failPoll) throw new Error('temporary IPC interruption');
      return {state:'listening',epoch,events,can_start:false,background};
    }
  }},window:{getCurrentWindow:() => ({hide:async () => { hidden = true; }})}};
  dom.window.eval(result.outputFiles[0].text);
  await new Promise(resolve => setTimeout(resolve,100));
  const overlay = dom.window.document.querySelector('.captions-window');
  assert.ok(overlay.classList.contains('background-translucent'));
  assert.doesNotMatch(overlay.textContent, /状态暂不可用/);
  await new Promise(resolve => setTimeout(resolve,480));
  assert.match(overlay.textContent, /状态暂不可用/);
  failPoll = false;
  background = 'transparent';
  await new Promise(resolve => setTimeout(resolve,300));
  assert.ok(overlay.classList.contains('background-transparent'));
  assert.doesNotMatch(overlay.textContent, /状态暂不可用/);
  assert.deepEqual([...overlay.querySelectorAll('.overlay-source p')].map(node => node.textContent), ['旧原文', '最新原文']);
  assert.deepEqual([...overlay.querySelectorAll('.overlay-translation p')].map(node => node.textContent), ['旧译文', '最新译文']);
  events.push(event('caption', 's3', '第一句。第二句！第三句？', 2000));
  await new Promise(resolve => setTimeout(resolve,300));
  assert.deepEqual([...overlay.querySelectorAll('.overlay-source p')].slice(-3).map(node => node.textContent), ['第一句。', '第二句！', '第三句？']);
  assert.ok(scrolls.some(item => item.top > 0 && item.behavior === 'smooth'));
  failPoll = true;
  await new Promise(resolve => setTimeout(resolve,800));
  assert.match(overlay.textContent, /第三句？/);
  assert.doesNotMatch(overlay.textContent, /状态暂不可用/);
    failPoll = false;
    events.push({schema_version:1,session_id:epoch,topic:'translation',type:'translation.status',
      payload:{status:'failed',error_code:'translation_transport'}});
    await new Promise(resolve => setTimeout(resolve,300));
    assert.match(overlay.textContent, /百炼翻译连接中断，原文继续识别/);
    assert.match(overlay.textContent, /第三句？/);
    assert.equal(overlay.querySelector('.overlay-translation'), null);
  assert.equal(overlay.querySelector('header, footer'), null);
  overlay.querySelector('button[aria-label="隐藏字幕"]').click();
  assert.equal(hidden, true);
  assert.ok(!commands.includes('desktop_stop'));
  overlay.querySelector('button[aria-label="停止监听"]').click();
  assert.ok(commands.includes('desktop_stop'));
});

test('settings offers Japanese and explains invalid connection configuration', async t => {
  const result = await build({entryPoints:['src/main.jsx'],bundle:true,write:false,format:'iife',jsx:'automatic',loader:{'.css':'empty'}});
  const dom = new JSDOM('<main id="root"></main>', {url:'http://tauri.localhost/index.html?window=settings',runScripts:'outside-only',pretendToBeVisual:true});
  t.after(() => dom.window.close());
  const calls=[];
  dom.window.__TAURI__={core:{invoke:async (name,args) => {
    calls.push({name,args});
    if(name==='desktop_poll') return {state:'stopped',endpoint:'fixture',events:[],can_start:true};
    if(name==='credential_verify') throw 'invalid_configuration';
    return 'unknown';
  }}};
  dom.window.eval(result.outputFiles[0].text);
  await new Promise(resolve => setTimeout(resolve,100));
  const selects=[...dom.window.document.querySelectorAll('select')];
  const source=selects[1], target=selects[2];
  assert.ok([...source.options].some(item=>item.value==='ja' && item.textContent==='日语'), 'japanese-source-option');
  assert.ok([...target.options].some(item=>item.value==='ja' && item.textContent==='日语'), 'japanese-target-option');
  const workspace=dom.window.document.querySelector('input');
  Object.getOwnPropertyDescriptor(dom.window.HTMLInputElement.prototype,'value').set.call(workspace,'  workspace-example  ');
  workspace.dispatchEvent(new dom.window.Event('input',{bubbles:true}));
  source.value='ja'; source.dispatchEvent(new dom.window.Event('change',{bubbles:true}));
  await new Promise(resolve => setTimeout(resolve,0));
  [...dom.window.document.querySelectorAll('button')].find(item=>item.textContent==='验证连接').click();
  await new Promise(resolve => setTimeout(resolve,30));
  assert.equal(calls.find(item=>item.name==='credential_verify').args.config.source,'ja', 'japanese-sent-to-backend');
  assert.equal(calls.find(item=>item.name==='credential_verify').args.config.workspace,'workspace-example', 'workspace-trimmed');
  assert.match(dom.window.document.body.textContent,/Workspace ID/, 'invalid-workspace-hint');
});

test('verification shows a fixed message for a known failure category', async t => {
  const result = await build({entryPoints:['src/main.jsx'],bundle:true,write:false,format:'iife',jsx:'automatic',loader:{'.css':'empty'}});
  const dom = new JSDOM('<main id="root"></main>', {url:'http://tauri.localhost/index.html?window=settings',runScripts:'outside-only',pretendToBeVisual:true});
  t.after(() => dom.window.close());
  dom.window.__TAURI__={core:{invoke:async name => name==='desktop_poll'
    ? {state:'error',events:[],can_start:true,verification:'credential_unavailable'} : 'unknown'}};
  dom.window.eval(result.outputFiles[0].text);
  await new Promise(resolve => setTimeout(resolve,100));
  assert.match(dom.window.document.body.textContent,/无法读取密钥/, 'verify-credential-message');
});

test('verification timeout clears the pending footer message', async t => {
  const result = await build({entryPoints:['src/main.jsx'],bundle:true,write:false,format:'iife',jsx:'automatic',loader:{'.css':'empty'}});
  const dom = new JSDOM('<main id="root"></main>', {url:'http://tauri.localhost/index.html?window=settings',runScripts:'outside-only',pretendToBeVisual:true});
  t.after(() => dom.window.close());
  let verification = null;
  dom.window.__TAURI__={core:{invoke:async name => {
    if (name === 'desktop_poll') return {state:verification === 'timeout' ? 'error' : 'preparing',events:[],can_start:true,verification};
    if (name === 'credential_verify') { verification = 'pending'; return '正在验证连接'; }
    return 'unknown';
  }}};
  dom.window.eval(result.outputFiles[0].text);
  await new Promise(resolve => setTimeout(resolve,100));
  [...dom.window.document.querySelectorAll('button')].find(item => item.textContent === '验证连接').click();
  await new Promise(resolve => setTimeout(resolve,300));
  assert.match(dom.window.document.body.textContent, /正在验证连接/, 'verify-pending');
  verification = 'timeout';
  await new Promise(resolve => setTimeout(resolve,300));
  assert.match(dom.window.document.body.textContent, /连接验证超时/, 'verify-timeout');
  assert.doesNotMatch(dom.window.document.body.textContent, /正在验证连接/, 'verify-footer-cleared');
});

test('listener uses the verified configuration and shows the runtime failure', async t => {
  const result = await build({entryPoints:['src/main.jsx'],bundle:true,write:false,format:'iife',jsx:'automatic',loader:{'.css':'empty'}});
  const dom = new JSDOM('<main id="root"></main>', {url:'http://tauri.localhost/index.html',runScripts:'outside-only',pretendToBeVisual:true});
  t.after(() => dom.window.close());
  let started;
  let display;
  let listeningError = 'audio_service';
  const verified = {workspace:'example-workspace',region:'beijing',source:'ja',target:null};
  dom.window.__TAURI__={core:{invoke:async (name, args) => {
    if (name === 'set_display') { display = args; return null; }
    if (name === 'desktop_poll') return started
      ? {state:'error',events:[],can_start:true,listening_error:listeningError}
      : {state:'stopped',epoch:'verify-epoch',events:[],can_start:true,is_verify:true,verified_config:verified};
    if (name === 'desktop_start') { started = args.config; return '正在准备监听'; }
  }}};
  dom.window.eval(result.outputFiles[0].text);
  await new Promise(resolve => setTimeout(resolve,100));
  const opacity = dom.window.document.querySelector('.preferences label:last-child select');
  assert.equal(opacity.value, 'translucent');
  opacity.value = 'transparent';
  opacity.dispatchEvent(new dom.window.Event('change', {bubbles:true}));
  assert.deepEqual({...display}, {fontSize:'medium',background:'transparent'});
  [...dom.window.document.querySelectorAll('button')].find(item => item.textContent === '开始监听').click();
  await new Promise(resolve => setTimeout(resolve,300));
  assert.deepEqual({...started}, verified);
  assert.match(dom.window.document.querySelector('footer').textContent, /Windows 音频服务已中断/);
  assert.doesNotMatch(dom.window.document.querySelector('footer').textContent, /正在准备监听/);
  listeningError = 'audio_loopback_unavailable';
  await new Promise(resolve => setTimeout(resolve,300));
  assert.match(dom.window.document.querySelector('footer').textContent, /关闭该设备的音频增强/);
});
