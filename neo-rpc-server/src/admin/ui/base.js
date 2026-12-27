// Shared native controls. Only appearance preferences are kept between visits.
export const $ = (selector, root = document) => root.querySelector(selector);
export const S = { session: null, overview: null, samples: [], page: '', live: true };
export const devnet = document.documentElement.hasAttribute('data-devnet');
export const neofs = document.documentElement.hasAttribute('data-neofs');
export const councilNode = () => !devnet && !neofs && S.overview?.role === 'council';
// Only join a role observation to the health sample that owns its height.
export function sampledRole(health) {
  const role = health?.role_status, height = health?.current_height;
  return health?.sample_status === 'fresh' && health.role_sample_current === true &&
    Number.isSafeInteger(height) && height >= 0 && height <= 0xffffffff && role?.observed_height === height &&
    role.role === health.role && role.role === S.overview?.role ? role : null;
}

// The node determines age. Only measure elapsed time locally, since the
// administrator device and the supervisor can have different wall clocks.
export function stale(report) {
  return !report || report.stale || !Number.isFinite(report.freshUntil) ||
    performance.now() >= report.freshUntil;
}

export function preference(key, value) {
  try {
    if (value !== undefined) localStorage.setItem('neo.ui.' + key, value);
    return localStorage.getItem('neo.ui.' + key);
  } catch { return null; }
}
const english = preference('language') === 'en';
document.documentElement.lang = english ? 'en' : 'zh-CN';
export const t = (zh, en) => english ? en : zh;
export const esc = value => String(value ?? '').replace(/[&<>"']/g,
  c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]);
export const fmt = n => n == null ? '—' : Number(n).toLocaleString('en-US');
export const when = (seconds, timeOnly = false) => !seconds ? '—' :
  new Date(seconds * 1000)[timeOnly ? 'toLocaleTimeString' : 'toLocaleString'](
    document.documentElement.lang, { hourCycle: 'h23' });
export function duration(seconds) {
  if (seconds == null) return '—';
  const parts = [86400, 3600, 60, 1].map((unit, index) => {
    const value = Math.floor(seconds / unit);
    seconds %= unit;
    return value ? value + t(['天','时','分','秒'], ['d','h','m','s'])[index] : '';
  });
  return parts.filter(Boolean).slice(0, 3).join(' ') || t('0 秒','0 s');
}
export function gas(raw) {
  if (raw == null || !/^-?\d+$/.test(String(raw))) return '—';
  const digits = String(raw).replace(/^-/, '').padStart(9, '0');
  return (String(raw).startsWith('-') ? '−' : '') + digits.slice(0, -8) + '.' + digits.slice(-8);
}
export const short = (value, n = 13) => value?.length > n + 6
  ? esc(value.slice(0, n)) + '…' + esc(value.slice(-5)) : esc(value || '—');

const paths = {
  storage:'M3 6a9 4 0 1 0 18 0 9 4 0 1 0-18 0 M3 6v12a9 4 0 0 0 18 0V6 M3 12a9 4 0 0 0 18 0',
  info:'M2 12a10 10 0 1 0 20 0 10 10 0 1 0-20 0 M12 7v.2 M11 11h1v6h1',
  clock: 'M2 12a10 10 0 1 0 20 0 10 10 0 1 0-20 0 M12 6v6l4 2',
  stop:'M5 5h14v14H5z',
  play:'M6 4l13 8-13 8z',
  overview: 'M3 4h18v13H3z M12 17v4 M8 21h8',
  pool: 'M2 7l10-5 10 5-10 5z M2 12l10 5 10-5 M2 17l10 5 10-5',
  peers: 'M9 5a3 3 0 1 0 6 0 3 3 0 1 0-6 0 M1 19a3 3 0 1 0 6 0 3 3 0 1 0-6 0 M17 19a3 3 0 1 0 6 0 3 3 0 1 0-6 0 M5 16l5-8 M14 8l5 8 M7 19h10',
  metrics: 'M4 21v-7m5 7V9m6 12V6m5 15V2',
  config: 'M10 2h4l.6 2.6 2.3 1.3 2.5-.8 2 3.5-1.9 1.9v3l1.9 1.9-2 3.5-2.5-.8-2.3 1.3L14 22h-4l-.6-2.6-2.3-1.3-2.5.8-2-3.5 1.9-1.9v-3L2.6 8.6l2-3.5 2.5.8 2.3-1.3z M8.5 12a3.5 3.5 0 1 0 7 0 3.5 3.5 0 1 0-7 0',
  roles: 'M12 2l10 5v10l-10 5-10-5V7z M2 7l10 5 10-5 M12 12v10',
  integrations:'M8 2v5m8-5v5 M5 7h14v4a7 7 0 0 1-14 0z M12 18v4',
  council:'M2 8l10-5 10 5H2z M5 11v7m5-7v7m4-7v7m5-7v7 M2 21h20',
  keys: 'M13 14a6.5 6.5 0 1 0-3-3l-8 8v3h4v-3h3v-2z M16.5 7h.1',
  access: 'M12 2l9 3v6q0 7-9 11-9-4-9-11V5z M9 11l2 2 4-4',
  assistant: 'M14 2q1 8 8 9-7 1-8 9-1-8-8-9 7-1 8-9 M5 2v5 M2.5 4.5h5 M5 16v6 M2 19h6',
  server: 'M3 3h18v7H3z M3 14h18v7H3z M7 6.5h.1 M7 17.5h.1 M16 6.5h1 M16 17.5h1',
  refresh: 'M21 4v6h-6 M3 20v-6h6 M4 9a8.5 8.5 0 0 1 17 1 M20 15a8.5 8.5 0 0 1-17-1',
  sun: 'M17 12a5 5 0 1 1-10 0 5 5 0 1 1 10 0 M12 2v2 M12 20v2 M2 12h2 M20 12h2 M5 5l1.5 1.5 M17.5 17.5L19 19 M19 5l-1.5 1.5 M6.5 17.5L5 19',
  moon: 'M20.8 13A9 9 0 0 1 11 3.2 9 9 0 1 0 20.8 13Z',
  menu: 'M3 5h18 M3 12h18 M3 19h18',
  copy: 'M9 8h12v14H9z M15 5V2H3v14h3',
  search: 'M17 10a7 7 0 1 1-14 0 7 7 0 0 1 14 0 M15 15l6 6',
  close: 'M5 5l14 14 M19 5L5 19',
  check: 'M3 13l6 6L21 5',
  down: 'M6 9l6 6 6-6',
  arrow: 'M3 12h18 M14 5l7 7-7 7',
  warn: 'M12 3l10 17H2z M12 9v5 M12 17v.1',
  link: 'M10 14l4-4 M11 6l2-2a5 5 0 0 1 7 7l-2 2 M13 18l-2 2a5 5 0 0 1-7-7l2-2',
};
export const icon = name => `<svg class="icon" viewBox="0 0 24 24" aria-hidden="true"><path d="${paths[name==='network'?'peers':name]}"/></svg>`;
export const brand = `<span class="brand"><svg viewBox="0 0 48 40" aria-hidden="true">
  <path fill="#00b753" d="M6 8 17 3 42 32 30 37Z"/><path fill="#17e777" d="M2 39 6 8 17 3 14 34Z"/>
  <path fill="#0ada6a" d="M30 37 33 6 46 1 42 32Z"/></svg>neo-rs</span>`;
export const iconBtn = (name, label, attr) =>
  `<button type="button" class="icon-btn" title="${esc(label)}" aria-label="${esc(label)}" ${attr}>${icon(name)}</button>`;
export const copy = (value, text) => value == null || value === '' ? '—' :
  `<span class="copy"><code>${esc(text ?? value)}</code>${iconBtn('copy', t('复制','Copy'), `data-copy="${esc(value)}"`)}</span>`;
export const networkMagic = raw => typeof raw === 'string' && /^0x[0-9a-f]{8}$/i.test(raw) ? Number(raw) : raw;

// A link always targets the optional loopback listener for this run.
// Pass only a public lookup key and the network, never an API URL, wallet
// context or session credential. A remote browser must forward its own port.
export function explorerLink(hash, devnetReport) {
  const port = devnetReport ? devnetReport.explorer_port : S.overview?.explorer_port;
  const raw = devnetReport ? devnetReport.magic : S.overview?.snapshot?.network_magic;
  const magic = networkMagic(raw);
  if (!Number.isInteger(port) || port < 1 || port > 65535 ||
      !Number.isInteger(magic) || magic < 0 || magic > 0xffffffff ||
      typeof hash !== 'string' || !/^(?:0x)?[0-9a-f]{64}$/i.test(hash)) return '';
  const kind = devnetReport ? 'block' : 'tx';
  const url = 'http://127.0.0.1:'+port+'/#'+kind+'/'+magic+'/0x'+hash.slice(-64).toLowerCase();
  const label = devnetReport ? t('查看共同区块','View common block') : t('查询链上结果','Check on-chain result');
  const local = ['127.0.0.1','localhost','[::1]'].includes(location.hostname);
  const entry = local
    ? `<a href="${safeUrl(url)}" target="_blank" rel="noopener noreferrer" referrerpolicy="no-referrer">${label}</a>`
    : copy(url,t('复制节点本机浏览器链接','Copy node-local explorer URL'));
  return `<div class="ledger-link">${entry}</div>`;
}

export function safeUrl(value) {
  try {
    const p = new URL(value);
    if ((p.protocol === 'http:' || p.protocol === 'https:') && !p.username && !p.password) return esc(p.href);
  } catch { /* Show invalid or relative links as text. */ }
  return '';
}
export const badge = (label, color = '', glyph = '') =>
  `<span class="badge ${color}">${glyph ? icon(glyph) : ''}${esc(label)}</span>`;
export const toggleLabel = value => value == null ? '—' : value ? badge(t('已启用','Enabled'), 'ok') : badge(t('已关闭','Off'));
export const note = (text, color = '') => `<p class="notice ${color}">${esc(text)}</p>`;
export const empty = text => `<div class="empty">${esc(text)}</div>`;
export const section = (title, body, aside = '') =>
  `<section class="panel"><header><h2>${esc(title)}</h2>${aside}</header>${body}</section>`;
export const pairs = entries => `<dl>${entries.map(([name, value]) =>
  `<div><dt>${esc(name)}</dt><dd>${value ?? '—'}</dd></div>`).join('')}</dl>`;
export function table(columns, rows, none = t('暂无记录','No entries')) {
  return `<div class="scroll"><table><thead><tr>${columns.map(c => `<th>${esc(c)}</th>`).join('')}</tr></thead>
    <tbody>${rows.join('')}</tbody></table></div>${rows.length ? '' : empty(none)}`;
}
export const row = (...cells) => `<tr>${cells.map(v => `<td>${v ?? '—'}</td>`).join('')}</tr>`;
export const tabs = (items, active) => `<div class="tabs">${items.map(([id,label]) =>
  `<button type="button" data-tab="${id}" aria-pressed="${id === active}">${esc(label)}</button>`).join('')}</div>`;
export const field = (label, input, hint = '') =>
  `<label class="field"><span>${esc(label)}</span>${input}${hint ? `<small>${esc(hint)}</small>` : ''}</label>`;
export const input = (name, value = '', extra = '') =>
  `<input name="${name}" value="${esc(value)}" ${extra}>`;
export const select = (name, options, current, required = false) => `<select name="${name}"${required ? ' required' : ''}>${options.map(([k,label]) =>
  `<option value="${esc(k)}" ${String(k) === String(current) ? 'selected' : ''}>${esc(label)}</option>`).join('')}</select>`;
export const check = (name, label, checked, hint = '', disabled = false) =>
  `<label class="switch"><span>${esc(label)}${hint ? `<small>${esc(hint)}</small>` : ''}</span>
    <input type="checkbox" role="switch" name="${name}" ${checked ? 'checked' : ''} ${disabled ? 'disabled' : ''}></label>`;
export const password = (name, extra = 'required') =>
  input(name, '', `type="password" autocomplete="off" spellcheck="false" ${extra}`);
export const otp = (required = true) =>
  input('otp', '', `autocomplete="one-time-code" inputmode="numeric" maxlength="6" pattern="[0-9]{6}" ${required ? 'required' : ''}`);

let toastTimer;
export function toast(message, failed = false) {
  const box = $('#toast');
  box.hidden = false;
  box.classList.toggle('failure', failed);
  box.textContent = message;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { box.hidden = true; }, failed ? 9000 : 3500);
}

export function reportError(error) {
  if (error?.name !== 'AbortError') toast(error?.message || String(error), true);
}

// Delegation keeps untrusted values out of script and styles. Async actions
// disable their own submitter until the request and its confirmation finish.
export function on(root, type, selector, handler) {
  root.addEventListener(type, async event => {
    const target = event.target.closest(selector);
    if (!target || !root.contains(target)) return;
    if (type === 'submit') event.preventDefault();
    const button = event.submitter || (type === 'click' && target.closest('button'));
    if (button && button.disabled) return;
    if (button) button.disabled = true;
    try { await handler(target, event); }
    catch (error) { reportError(error); }
    finally { if (button) button.disabled = false; }
  });
}

export function dialog(title, html, submit = '', kind = 'primary') {
  const modal = $('#modal');
  if (modal.open) throw new DOMException('Busy', 'AbortError');
  modal.innerHTML = `<form autocomplete="off"><header><h2 id="modal-title">${esc(title)}</h2>
    ${iconBtn('close', t('关闭','Close'), 'data-cancel')}</header><div class="dialog-body">${html}</div>
    <footer><button type="button" data-cancel>${submit ? t('取消','Cancel') : t('关闭','Close')}</button>
    ${submit ? `<button class="${kind}" type="submit">${esc(submit)}</button>` : ''}</footer></form>`;
  return new Promise((resolve, reject) => {
    const form = $('form', modal);
    const end = result => {
      modal.oncancel = null;
      modal.close();
      modal.replaceChildren();
      if (submit && !result) reject(new DOMException('Cancelled','AbortError'));
      else resolve(result);
    };
    for (const b of modal.querySelectorAll('[data-cancel]')) b.onclick = () => end();
    modal.oncancel = event => { event.preventDefault(); end(); };
    form.onsubmit = event => { event.preventDefault(); end(submit ? new FormData(form) : null); };
    modal.showModal();
    ($('[data-review-start]',form) || $('input:not([disabled]),textarea',form))?.focus();
  });
}

let lastGesture = 0;
let connection = new AbortController();
let gate = Promise.resolve(), lastRequest = -Infinity, interval = 0;
const reads = new Map();
export function disconnect() {
  connection.abort();
  connection = new AbortController();
  reads.clear();
  gate = Promise.resolve();
  lastGesture = 0;
  $('#modal [data-cancel]')?.click();
  $('#toast').hidden = true;
}

for (const event of ['pointerdown','keydown','wheel','input']) {
  document.addEventListener(event, e => {
    if (e.isTrusted && S.session) lastGesture = Date.now();
  }, { passive: true });
}

function wait(ms, signal) {
  signal.throwIfAborted();
  if (ms <= 0) return;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => { signal.removeEventListener('abort', cancel); resolve(); }, ms);
    function cancel() { clearTimeout(timer); reject(signal.reason); }
    signal.addEventListener('abort', cancel, {once:true});
  });
}

// Space requests even when several panels load in parallel. The server is
// authoritative. An IP shared with another client can still hit its limit.
function request(path, method, body, headers, signal) {
  const ready = gate.then(async () => {
    const rate = S.session?.requests_per_second;
    if (rate > 0) interval = Math.ceil(1000 / rate) + 8;
    await wait(lastRequest + interval - performance.now(), signal);
    signal.throwIfAborted();
    lastRequest = performance.now();
    return S.session?.burst === 1 || (path === '/security/access' && method === 'PUT');
  });
  const response = ready.then(() => send(path, method, body, headers, signal));
  // With one token, network jitter can bunch two well-spaced sends at the
  // server. Start the next refill interval only after this response.
  gate = ready.then(async serial => {
    if (!serial) return;
    try { await response; }
    finally { if (!signal.aborted) lastRequest = performance.now(); }
  }).catch(() => {});
  return response;
}

export async function api(path, method = 'GET', body, headers = {}) {
  const signal = connection.signal;
  if (method !== 'GET') {
    reads.clear();
    return request(path, method, body, headers, signal);
  }
  if (reads.has(path)) return reads.get(path);
  const reading = request(path, method, body, headers, signal).catch(async error => {
    // A short, explicit rate-limit response permits one read retry. Never
    // resubmit an operator command, password, signature or OTP.
    if (error.status !== 429 || error.retry !== 1) throw error;
    await wait(1020, signal);
    return request(path, method, body, headers, signal);
  });
  reads.set(path, reading);
  try { return await reading; }
  finally { if (reads.get(path) === reading) reads.delete(path); }
}

async function send(path, method, body, headers, signal) {
  const login = path === '/session/login';
  if (method !== 'GET' && !login) {
    if (!S.session) throw new DOMException('Signed out','AbortError');
    headers['x-neo-csrf'] = S.session.csrf;
  }
  if (lastGesture) {
    headers['x-neo-interactive'] = '1';
    lastGesture = 0;
  }
  if (body != null) headers['content-type'] = 'application/json';
  const networkRequest = path === '/network' || path === '/network/control';
  const requestStartedAt = networkRequest ? performance.now() : null;
  let response;
  try {
    response = await fetch('/api' + path, {
      method, headers, signal: AbortSignal.any([signal, AbortSignal.timeout(method === 'GET' ? 15000 : 90000)]),
      redirect: 'error', cache: 'no-store', credentials: 'same-origin',
      body: body == null ? undefined : JSON.stringify(body),
    });
  } catch (error) {
    if (signal.aborted) throw error;
    throw new Error(method === 'GET'
      ? t('无法连接管理服务','Cannot reach the console')
      : t('连接中断。请先核对操作结果，再决定是否重试。','Connection interrupted. Check the result before retrying.'));
  }
  const json = response.headers.get('content-type')?.includes('application/json');
  const data = json ? await response.json() : await response.text();
  signal.throwIfAborted();
  if (method !== 'GET') reads.clear();
  if (method !== 'GET' || path === '/session') lastRequest = performance.now();
  if (!response.ok) {
    if (response.status === 401 && !login && !headers['x-neo-confirm'] && !headers['x-neo-otp']) {
      window.dispatchEvent(new Event('sessionend'));
      throw new DOMException('Session ended','AbortError');
    }
    const retry = response.headers.get('retry-after');
    const message = response.status === 401 ? t('验证失败，请核对凭据和动态验证码。','Authentication failed. Check the token and code.')
      : data?.error || `HTTP ${response.status}`;
    throw Object.assign(new Error(message + (retry ? t(`，${retry} 秒后重试`, `. Retry in ${retry}s`) : '')),
      { status:response.status, retry:Number(retry) || 0,
        reason:typeof data?.reason === 'string' ? data.reason : undefined });
  }
  // Apply the new limits before releasing the queue, even when a different
  // panel has already requested a refresh.
  if (path === '/security/access' && method === 'PUT' && body?.action === 'set' && S.session) {
    S.session.requests_per_second = body.policy.requests_per_second;
    S.session.burst = body.policy.burst;
  }
  // Both reads and control responses carry per-validator samples. Count
  // transport time even when several consumers share the same read.
  if (networkRequest) {
    const report = data?.ok ? data.data : data;
    if (report && typeof report === 'object') report.requestStartedAt = requestStartedAt;
  }
  return data;
}

export const otpHint = () => t('每个验证码只能使用一次。已用过时请等下一组。','Use a fresh authenticator code for each operation.');
export async function change(path, body, options = {}) {
  const access = path === '/security/access';
  const session = S.session;
  if (!session) throw new DOMException('Signed out','AbortError');
  const step = session.otp_enabled && (access || options.sensitive !== false || session.otp_for_all_changes);
  const headers = {};
  if (access || step || options.confirm) {
    const data = await dialog(options.title || t('确认操作','Review action'),
      (options.confirm || '') +
      (access ? field(t('再次输入管理令牌','Re-enter the admin token'), password('confirm')) : '') +
      (step ? field(t('动态验证码','Authenticator code'), otp(), otpHint()) : ''),
      options.label || t('确认','Confirm'), options.danger ? 'danger' : 'primary');
    if (access) headers['x-neo-confirm'] = data.get('confirm').trim();
    if (step) headers['x-neo-otp'] = data.get('otp');
  }
  if (session !== S.session) throw new DOMException('Session changed','AbortError');
  if (options.stillCurrent && !options.stillCurrent()) {
    throw new Error(t('状态已变化，请刷新后重新确认。','The state changed. Refresh and review again.'));
  }
  const result = await api(path, options.method || (access ? 'PUT' : 'POST'), body, headers);
  return result?.ok && result.data !== undefined ? result.data : result;
}

export function go(page, arg) {
  window.dispatchEvent(new CustomEvent('navigate', { detail: { page, arg } }));
}

on(document, 'click', '[data-go]', node => go(node.dataset.go, node.dataset.arg));
on(document, 'click', '[data-copy]', async node => {
  await navigator.clipboard.writeText(node.dataset.copy);
  toast(t('已复制','Copied'));
});
