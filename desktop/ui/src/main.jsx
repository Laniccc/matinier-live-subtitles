import React, { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
import { CaptionBridge, recoverHistory } from './caption-bridge.js';
import { subtitleLines } from './subtitle-lines.js';
import './styles.css';

const invoke = (name, args = {}) => window.__TAURI__.core.invoke(name, args);
const surface = new URLSearchParams(location.search).get('window') || 'main';
const defaultWorkspace = typeof __MATINIER_DEFAULT_WORKSPACE__ === 'string' ? __MATINIER_DEFAULT_WORKSPACE__ : '';

const listeningErrors = {
  audio_no_endpoint: '没有可用的默认播放设备。',
  audio_format: '默认播放设备的混音格式暂不支持。',
  audio_loopback_unavailable: '默认播放设备无法提供系统音频回环。请关闭该设备的音频增强，或切换播放设备后重试。',
  audio_service: 'Windows 音频服务已中断。',
  audio_timing: '系统音频时间戳不连续，监听已停止。',
  audio_backpressure: '音频处理未能及时跟上播放，监听已停止。',
  audio_capture: '系统音频采集失败。',
  source_failed: '百炼源识别会话失败。',
  source_idle_timeout: '百炼等待音频超时，已结束源识别。',
  source_timeout: '源识别发送或等待响应超时。',
  source_transport: '百炼源识别连接中断。',
  source_service_failed: '百炼返回源识别任务失败。',
  source_protocol: '无法解析百炼源识别的响应。',
  source_audio: '本机源识别送音中断。',
  source_caption: '本机处理源字幕时出错。',
  credential_unavailable: '无法读取百炼密钥。',
  sidecar_unavailable: '本地字幕服务未能正常启动或已退出。',
  sidecar_protocol: '本地字幕服务的进程通信中断。',
  timeout: '字幕服务等待响应超时。',
  cleanup_failed: '监听未能完成清理，请重新打开程序。',
  failed: '监听失败，请重试。',
};

const translationErrors = {
  translation_provider: '百炼返回翻译任务失败',
  translation_timeout: '翻译发送或响应超时',
  translation_transport: '百炼翻译连接中断',
  translation_protocol: '无法解析百炼翻译响应',
  translation_audio: '本机翻译送音中断',
  translation_caption: '本机处理译文时出错',
  translation_auth: '百炼翻译鉴权失败',
};

function ConnectionFields({ config, setConfig }) {
  return <div className="connection-fields">
    <label className="workspace-field">百炼 Workspace ID <input value={config.workspace} onChange={e => setConfig({...config, workspace:e.target.value})} /></label>
    <p className="field-hint">请填写百炼控制台的业务空间 ID，并选择与该空间和 API Key 一致的地域。</p>
    <label>地域 <select value={config.region} onChange={e => setConfig({...config, region:e.target.value})}><option value="beijing">北京</option><option value="singapore">新加坡</option></select></label>
    <label>源语言 <select value={config.source} onChange={e => setConfig({...config, source:e.target.value})}><option value="en">英语</option><option value="zh">中文</option><option value="ja">日语</option></select></label>
    <label>翻译语言 <select value={config.target || ''} onChange={e => setConfig({...config, target:e.target.value || null})}><option value="zh">中文</option><option value="en">英语</option><option value="ja">日语</option><option value="">仅源文</option></select></label>
  </div>;
}

function RollingLane({ lines, name, fontSize }) {
  const viewport = useRef(null);
  const content = useRef(null);
  const target = useRef(-1);
  const lastLine = useRef(null);
  useLayoutEffect(() => {
    const view = viewport.current;
    const scroll = () => {
      const top = Math.max(0, view.scrollHeight - view.clientHeight);
      const nextLine = lines.at(-1)?.key;
      const advanced = lastLine.current !== nextLine;
      lastLine.current = nextLine;
      if (top === target.current && !advanced) return;
      const initial = target.current < 0;
      const sameEnd = target.current === top;
      target.current = top;
      if (initial || window.matchMedia?.('(prefers-reduced-motion: reduce)').matches || !view.scrollTo) {
        view.scrollTop = top;
      } else {
        if (advanced && sameEnd && top > 0) {
          view.scrollTop = Math.max(0, top - content.current.lastElementChild.offsetHeight);
        }
        view.scrollTo({top, behavior:'smooth'});
      }
    };
    scroll();
    if (typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(scroll);
    observer.observe(content.current);
    observer.observe(view);
    return () => observer.disconnect();
  }, [lines, fontSize]);
  return <div className={`overlay-lane overlay-${name}`} ref={viewport}>
    <div ref={content}>{lines.map(line => <p key={line.key}>{line.text}</p>)}</div>
  </div>;
}

function CaptionOverlay({ rows, status, message, pollFailed, translationNotice, fontSize, background, stop, hide }) {
  const source = useMemo(() => subtitleLines(rows, 'source'), [rows]);
  const translation = useMemo(() => subtitleLines(rows, 'translation'), [rows]);
  const hasCaptions = source.length !== 0 || translation.length !== 0 || translationNotice;
  const error = listeningErrors[status.listening_error];
  const terminal = error || ({device_changed:'播放设备已变化，请重新开始', error:'监听未完成'})[status.state];
  const notice = terminal || (!hasCaptions && (message || (pollFailed ? '状态暂不可用' : '') ||
    ({preparing:'正在连接字幕服务', stopping:'正在停止'})[status.state] || '等待字幕'));
  return <main className={`captions-window font-${fontSize} background-${background}`}>
    <span className="caption-grip" data-tauri-drag-region title="拖动字幕窗口" aria-hidden="true">⠿</span>
    <div className="overlay-copy" aria-live="polite">
      {notice ? <p className="overlay-notice" role="status">{notice}</p> : <>
        {source.length !== 0 && <RollingLane lines={source} name="source" fontSize={fontSize} />}
        {translationNotice ? <p className="overlay-notice" role="status">{translationNotice}</p>
          : translation.length !== 0 && <RollingLane lines={translation} name="translation" fontSize={fontSize} />}
      </>}
    </div>
    <div className="overlay-actions">
      <button type="button" onClick={hide} aria-label="隐藏字幕" title="隐藏字幕">×</button>
      <button type="button" onClick={stop} disabled={status.can_start !== false} aria-label="停止监听" title="停止监听">■</button>
    </div>
  </main>;
}

function App() {
  const [status, setStatus] = useState({ state: 'stopped', endpoint: '正在查询默认播放设备' });
  const [config, setConfig] = useState({ workspace: defaultWorkspace, region: 'beijing', source: 'en', target: 'zh' });
  const [rows, setRows] = useState([]);
  const [message, setMessage] = useState('');
  const [pollFailed, setPollFailed] = useState(false);
  const [translationError, setTranslationError] = useState(null);
  const [credentialStatus, setCredentialStatus] = useState('unknown');
  const [historyEpoch, setHistoryEpoch] = useState('');
  const [fontSize, setFontSize] = useState('medium');
  const [background, setBackground] = useState('translucent');
  const bridge = useRef(null);
  const historyMode = useRef(false);
  const appliedVerification = useRef(null);

  useEffect(() => {
    let active = true;
    let timer = null;
    let busy = false;
    let consecutiveFailures = 0;
    async function poll() {
      if (busy || document.hidden) return;
      busy = true;
      try {
        const result = await invoke('desktop_poll');
        if (!active || document.hidden) return;
        setStatus(result);
        if (surface === 'main' && result.verified_config && appliedVerification.current !== result.epoch) {
          appliedVerification.current = result.epoch;
          setConfig(result.verified_config);
        }
        setFontSize(result.font_size || 'medium');
        setBackground(result.background === 'transparent' ? 'transparent' : 'translucent');
        if (!historyMode.current && result.epoch && !result.is_verify && bridge.current?.epoch !== result.epoch) {
          setHistoryEpoch(result.epoch);
          bridge.current?.dispose();
          bridge.current = new CaptionBridge(result.epoch, setRows);
          setRows([]);
        }
        if (!historyMode.current) for (const event of result.events || []) bridge.current?.receive(event);
        for (const event of result.events || []) {
          if (event.session_id === result.epoch && event.type === 'translation.status' && event.payload?.status === 'failed') {
            setTranslationError({epoch:result.epoch, code:event.payload.error_code});
          }
        }
        consecutiveFailures = 0;
        setPollFailed(false);
      } catch { if (active && !document.hidden && ++consecutiveFailures >= 3) setPollFailed(true); }
      finally { busy = false; }
    }
    function visibility() {
      if (document.hidden) {
        if (timer !== null) clearInterval(timer);
        timer = null;
      } else if (timer === null) {
        poll();
        timer = setInterval(poll, 250);
      }
    }
    document.addEventListener('visibilitychange', visibility);
    visibility();
    return () => { active = false; if (timer !== null) clearInterval(timer); document.removeEventListener('visibilitychange', visibility); bridge.current?.dispose(); bridge.current = null; };
  }, []);

  async function action(name, args) {
    try {
      const request = args?.config
        ? { ...args, config: { ...args.config, workspace: args.config.workspace.trim() } }
        : args;
      const result = await invoke(name, request);
      // Verification progress is reported by the run snapshot, including on failure.
      setMessage(['credential_verify', 'desktop_start', 'desktop_stop'].includes(name) ? '' : result);
      if (surface === 'settings' && name.startsWith('credential_')) setCredentialStatus(await invoke('credential_status'));
    }
    catch (error) {
      setMessage(error === 'invalid_configuration'
        ? '请检查 Workspace ID、地域和语言配置；源语言与翻译语言需不同。'
        : '操作未完成，请检查状态后重试');
    }
  }
  const stop = () => action('desktop_stop');
  async function hideCaptions() {
    try { await window.__TAURI__.window.getCurrentWindow().hide(); }
    catch { setMessage('无法隐藏字幕窗口'); }
  }
  const start = () => { historyMode.current = false; setRows([]); return action('desktop_start', { config }); };
  const history = async () => {
    historyMode.current = true;
    bridge.current?.dispose();
    bridge.current = null;
    setRows([]);
    try { setRows(await recoverHistory(invoke, historyEpoch)); if (historyEpoch === status.epoch) await invoke('history_complete', {epoch:historyEpoch}); setMessage('历史字幕已载入'); }
    catch { historyMode.current = false; setMessage('历史字幕暂不可用'); }
  };
  const translationReason = translationError?.epoch === status.epoch ? translationErrors[translationError?.code] : null;
  const translationNotice = (translationReason || status.translation_degraded)
    ? `${translationReason || '翻译已中断'}${status.state === 'listening' ? '，原文继续识别' : ''}` : '';
  if (surface === 'captions') {
    return <CaptionOverlay {...{rows, status, message, pollFailed, translationNotice, fontSize, background, stop}} hide={hideCaptions} />;
  }
  const texts = rows.filter(row => row.lane === 'source');
  const translations = rows.filter(row => row.lane === 'translation');
  return <main className={`app-window font-${fontSize}`}>
    <header><strong>Matinier</strong><button className="stop" onClick={stop}>停止监听</button></header>
    {surface === 'settings' ? <section>
      <h1>百炼密钥</h1>
      <p>密钥由本机 Windows 凭据管理器保护。输入窗口不会预填已有密钥。</p>
      <p>当前状态：{({unknown:'尚未检查',configured:'已配置',missing:'未配置',error:'不可用'})[credentialStatus]}</p>
      <div className="buttons"><button className="secondary" onClick={() => action('credential_setup')}>配置密钥</button><button className="secondary" onClick={() => action('credential_replace')}>替换密钥</button><button className="stop" onClick={() => action('credential_delete')}>删除密钥</button></div>
      <p>连接验证不采集音频，可能建立云会话并产生费用。</p>
      <ConnectionFields config={config} setConfig={setConfig} />
      <button className="verify" onClick={() => action('credential_verify', { config })} disabled={status.can_start === false}>验证连接</button>
      {status.verification && <p role="status">{({pending:'正在验证连接', source_and_translation_ready:'源识别和翻译连接成功', source_ready:'源识别连接成功', source_ready_translation_failed:'源识别连接成功，翻译连接失败；请检查翻译模型权限。', credential_unavailable:'无法读取密钥，请重新配置密钥后再试。', sidecar_unavailable:'本地服务初始化失败，请重试并检查试用目录是否完整。', source_failed:'源识别连接失败。请核对 Workspace ID、地域、API Key 和模型权限，并检查网络。', timeout:'连接验证超时，请检查网络和地域后重试。', cleanup_failed:'连接清理未完成，请关闭并重新打开程序。', failed:'连接验证失败。请核对 Workspace ID、地域、API Key 和模型权限，并检查网络。', cancelled:'连接验证已取消'})[status.verification] || listeningErrors[status.verification]} {status.verification_at ? new Date(status.verification_at).toLocaleString() : ''}</p>}
    </section> : <>
      {surface === 'main' && <section>
        <h1>实时双语字幕</h1>
        <p>当前默认播放设备：{status.endpoint || '无可用设备'}</p>
        <p>音频将发送至你配置的百炼账户，本机保存最终字幕文字。</p>
        <ConnectionFields config={config} setConfig={setConfig} />
        <div className="buttons"><button onClick={start} disabled={status.can_start === false}>开始监听</button><button className="secondary" onClick={() => action('open_captions')}>打开字幕窗</button><button className="secondary" onClick={() => action('open_settings')}>密钥设置</button></div>
        <div className="utility-controls">
          <div className="history-controls">
            <label>历史会话 ID <input value={historyEpoch} onChange={e => setHistoryEpoch(e.target.value)} /></label>
            <button className="secondary" onClick={history}>载入历史字幕</button>
          </div>
          <div className="preferences">
            <label>字幕字号 <select value={fontSize} onChange={e => { setFontSize(e.target.value); action('set_display', {fontSize:e.target.value, background}); }}><option value="small">小</option><option value="medium">中</option><option value="large">大</option></select></label>
            <label>字幕浮窗底色 <select value={background} onChange={e => { setBackground(e.target.value); action('set_display', {fontSize, background:e.target.value}); }}><option value="translucent">半透明</option><option value="transparent">全透明</option></select></label>
          </div>
        </div>
        {status.needs_snapshot && <p>部分字幕需要从本机历史恢复。</p>}
      </section>}
      <section className="subtitle" aria-live="polite">
        {texts.length ? texts.map(row => <div className="caption" key={row.segment_id}><p>{row.text}</p>{translations.filter(t => t.source_segment_ids?.includes(row.segment_id)).map(t => <p className="translation" key={t.segment_id}>{t.text}</p>)}</div>) : <p className="empty">等待字幕</p>}
        {translations.filter(t => !t.source_segment_ids?.length).map(t => <div className="caption" key={t.segment_id}><p className="translation">{t.text}</p></div>)}
      </section>
    </>}
    <footer><span>{listeningErrors[status.listening_error] || ({stopped:'已停止', preparing:'准备中', listening:'正在监听', stopping:'正在停止', device_changed:'播放设备已变化，请重新开始', error:'操作未完成'})[status.state] || status.state}</span>{translationNotice && <span>{translationNotice}</span>}{message && <span>{message}</span>}{pollFailed && <span>状态暂不可用</span>}</footer>
  </main>;
}

createRoot(document.getElementById('root')).render(<App />);
