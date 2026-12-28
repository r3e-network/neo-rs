import {
  $, S, api, brand, councilNode, devnet, disconnect, esc, field, fmt, icon, iconBtn, neofs, on,
  otp, password, preference, t, toast, when,
} from './base.js';
import { overview, syncBadge, displayName } from './overview.js';
import { pool } from './pool.js';
import { access } from './access.js';
import { config, roles } from './config.js';
import { integrations } from './integrations.js';
import { council } from './council.js';
import { keys } from './keys.js';
import { peers, metrics } from './ops.js';
import { assistant } from './assistant.js';
import { network, networkBadge } from './network.js';
import { storage, storageBadge } from './storage.js';

const accessPage = [t('访问安全','Access security'), access];
const monitorCount = devnet || neofs ? 1 : 4;
const pages = neofs ? {
  storage:[t('存储监控','Storage monitor'),storage],
  access:accessPage,
} : devnet ? {
  network:[t('测试网管理','Devnet'),network],
  access:accessPage,
} : {
  overview: [t('节点概览','Overview'), overview],
  pool: [t('交易池','Mempool'), pool],
  peers: [t('对等节点','Peers'), peers],
  metrics: [t('指标与日志','Metrics & logs'), metrics],
  config: [t('节点配置','Configuration'), config],
  roles: [t('角色与服务','Roles & services'), roles],
  integrations: [t('系统集成','System integration'), integrations],
  council: [t('委员会治理','Council governance'), council],
  keys: [t('密钥与签名','Keys & signing'), keys],
  access: accessPage,
  assistant: [t('AI 助手','AI assistant'), assistant],
};
const app = $('#app');
let timer, current, dirty = false;
const language = `<div class="segments language">
  <button type="button" data-lang="zh" aria-pressed="${t(true,false)}">中文</button>
  <button type="button" data-lang="en" aria-pressed="${t(false,true)}">English</button></div>`;
const refreshLabel = t('刷新','Refresh');

function theme(value) {
  document.documentElement.dataset.theme = value;
  const el = $('#theme');
  if (el) el.innerHTML = icon(value === 'dark' ? 'moon' : 'sun');
}
theme(preference('theme') || 'light');

function login(message = '') {
  clearTimeout(timer);
  clearTimeout(expiryTimer);
  disconnect();
  current?.dispose?.();
  current = null;
  dirty = false;
  Object.assign(S, { page:'', session:null, overview:null, samples:[], live:true });
  document.title = t('登录管理控制台','Sign in') + ' · neo-rs';
  app.className = 'entry';
  app.removeAttribute('aria-busy');
  app.innerHTML = `<main class="auth"><form id="login" class="panel" autocomplete="off">
    ${brand}<h1>${t('登录管理控制台','Sign in to the console')}</h1>
    <p class="host">${icon('server')}${esc(location.host)}</p>
    ${field(t('管理令牌','Admin token'), password('token'))}
    ${field(t('动态验证码（已启用时填写）','Authenticator code (if enabled)'), otp(false))}
    <p id="login-error" class="error" role="alert">${esc(message)}</p>
    <button class="primary" type="submit">${t('登录','Sign in')}${icon('arrow')}</button>
    <p class="tip">${icon('access')}${t('请使用本机连接、SSH 隧道或受信任的 HTTPS 入口。','Use loopback, an SSH tunnel or a trusted HTTPS endpoint.')}</p>
    </form>${language}</main>`;
  $('#login input').focus();
}

on(app, 'submit', '#login', async form => {
  const token = form.elements.token.value.trim();
  const code = form.elements.otp.value;
  form.reset();
  $('#login-error').textContent = '';
  try {
    const session = await api('/session/login','POST',null,{ Authorization:'Bearer ' + token, 'x-neo-otp':code });
    if (!session.authenticated) throw new Error(t('登录失败','Sign-in failed'));
    start(session);
  } catch (error) {
    if (form.isConnected) {
      $('#login-error').textContent = error.message;
      form.elements.token.focus();
    }
  }
});

function navGroup(title, ids) {
  return `<div class="nav-group"><h2>${title}</h2>${ids.map(id =>
    `<button data-go="${id}"${id === 'council' ? ' hidden' : ''}>${icon(id)}${pages[id][0]}${id === 'pool' ? '<span id="pool-count" hidden></span>' : ''}</button>`).join('')}</div>`;
}

function start(session) {
  S.session = session;
  app.className = 'console';
  // Wait for the first full N3 overview before offering management actions.
  if (!devnet && !neofs) app.dataset.bootstrap = 'true';
  app.removeAttribute('aria-busy');
  app.innerHTML = `<button type="button" class="scrim" aria-label="${t('关闭导航','Close menu')}" data-menu></button>
    <aside id="sidebar"><div class="logo">${brand}</div>
    <nav>${navGroup(t('监控','Monitor'), Object.keys(pages).slice(0,monitorCount))}
         ${navGroup(t('管理','Manage'), Object.keys(pages).slice(monitorCount))}</nav>
    <div id="node-id"></div></aside>
    <div class="frame"><div class="topbar">
      ${iconBtn('menu',t('导航','Navigation'),'data-menu aria-controls="sidebar" aria-expanded="false"')}
      <div class="mobile-brand">${brand}</div>
      <div class="crumb">${icon('server')}${t('节点管理','Node manager')}<span>/</span><b id="crumb-page"></b></div>
      <div class="spacer"></div><button type="button" id="live" class="plain"></button>
      <div class="tools">${iconBtn('refresh',refreshLabel,'data-refresh')}${iconBtn('sun',t('切换主题','Switch theme'),'id="theme"')}</div>
      <details id="account"><summary aria-label="${t('管理员','Administrator')}"><b class="avatar">A</b>
        <span>${t('管理员','Admin')}</span>${icon('down')}</summary><div class="popover panel">
        <strong>${esc(session.source)}</strong><small>${t('会话到期','Expires')} <span id="session-expires">${esc(when(session.expires_at))}</span></small>
        ${language}<button data-go="access">${icon('access')}${pages.access[0]}</button>
        <button id="logout" class="danger">${t('退出登录','Sign out')}</button></div></details>
    </div><main id="main"><div role="alert" id="alert" hidden></div><div id="page"></div></main></div>`;
  theme(document.documentElement.dataset.theme);
  liveStatus();
  navigate(Object.keys(pages)[0]);
}

function liveStatus(online = true) {
  const button = $('#live');
  if (!button) return;
  const state = !S.live ? 'paused' : !online || S.overview?.stale ? 'stale' : 'active';
  button.innerHTML = `<i class="dot ${state}"></i>` + (state === 'active' ? t('实时更新','Live') :
    state === 'paused' ? t('已暂停','Paused') : t('数据过期','Stale'));
  button.setAttribute('aria-pressed', String(S.live));
  button.title = S.live ? t('暂停自动刷新','Pause live updates') : t('恢复自动刷新','Resume live updates');
}

let expiryTimer;
function updateHeader(overview) {
  clearTimeout(expiryTimer);
  const lifetime = overview.fresh_for_secs * 1000;
  if (overview.stale || !Number.isSafeInteger(lifetime) || lifetime <= 0) {
    overview.stale = true;
  } else {
    overview.freshUntil = performance.now() + lifetime;
    expiryTimer = setTimeout(() => {
      if (S.session && S.overview === overview && $('#node-id')) {
        updateHeader({...overview,stale:true});
      }
    }, lifetime);
  }
  S.overview = overview;
  const s = devnet || neofs ? overview : overview.snapshot;
  $('#node-id').innerHTML = `<i class="dot ${overview.stale ? 'stale' : 'active'}"></i>
    <strong>${esc(displayName(s.network_name))}</strong>${s.version ? `<span>v${esc(s.version)}</span>` : ''}${icon('link')}`;
  if (neofs) {
    if (S.page === 'storage') $('#page-status').innerHTML = storageBadge(overview);
  } else if (!devnet) {
    if (overview.bootstrap === true) app.dataset.bootstrap = 'true';
    else delete app.dataset.bootstrap;
    $('nav [data-go="council"]').hidden = overview.bootstrap === true || !councilNode();
    if (S.page !== 'pool' || !current?.loaded) {
      $('#pool-count').hidden = !s.updated_at_unix;
      $('#pool-count').textContent = fmt(s.mempool_total);
    }
  } else if (S.page === 'network') $('#page-status').innerHTML = networkBadge(overview);
  const updated = $('#updated');
  if (updated) updated.textContent = t('更新于 ','As of ') + when(s.updated_at_unix, true);
  if (S.page === 'overview') $('#page-status').innerHTML = syncBadge(overview);
  liveStatus();
  if (overview.stale && current?.loaded) current.expire?.();
}

async function refresh(manual = false) {
  const page = current;
  if (!page || page.busy) return;
  clearTimeout(timer);
  page.busy = true;
  let delay = 5000;
  let snapshotReceived = false;
  try {
    const data = await api(neofs ? '/neofs' : devnet ? '/network' : '/overview');
    if (current !== page) return;
    if (devnet && data.revision < S.overview?.revision) return;
    updateHeader(data);
    // The startup view makes one small authenticated request. Refresh it
    // more often than the complete dashboard, still honoring backoff.
    if (data.bootstrap === true && !data.stale) delay = 2000;
    snapshotReceived = true;
    $('#alert').hidden = true;
    if (manual || !page.loaded) {
      await page.refresh();
      page.loaded = true;
      page.root.removeAttribute('aria-busy');
    } else await page.tick?.();
  } catch (error) {
    if (page !== current || error.name === 'AbortError') return;
    delay = Math.max(5000, error.retry * 1000 || 0);
    const alert = $('#alert');
    alert.hidden = false;
    if (!snapshotReceived && error.status === 404) {
      // The console type is selected by the initial HTML, not by polling.
      alert.innerHTML = `<span>${t('未找到状态接口，此地址上的管理服务可能已切换。',
        'Status endpoint not found. A different service may be using this address.')}</span>
        <button type="button" data-reload-console>${t('重新载入控制台','Reload console')}</button>`;
    } else alert.textContent = error.message;
    if (!snapshotReceived && S.overview) updateHeader({ ...S.overview, stale:true });
    if (!snapshotReceived) liveStatus(false);
    if (!page.loaded && page.root.isConnected) page.root.removeAttribute('aria-busy');
  } finally {
    page.busy = false;
    if (current === page && S.live && !document.hidden) timer = setTimeout(refresh, delay);
  }
}

function allowDiscard() {
  return !dirty || window.confirm(t('放弃未保存的更改？','Discard unsaved changes?'));
}
function menu(open) {
  app.classList.toggle('nav-open', open);
  const toggle = $('.topbar [data-menu]');
  toggle?.setAttribute('aria-expanded',String(open));
  $('.frame').inert = open;
  if (open) $('nav [aria-current]')?.focus();
  else if ($('#sidebar').contains(document.activeElement)) toggle?.focus();
}
matchMedia('(max-width:960px)').addEventListener('change', () => {
  if (app.classList.contains('nav-open')) menu(false);
});
function navigate(page, arg) {
  if (app.dataset.bootstrap && page !== 'overview') return;
  if (page === 'council' && !councilNode()) return;
  if (!S.session || !Object.hasOwn(pages,page) || !allowDiscard()) return;
  clearTimeout(timer);
  current?.dispose?.();
  dirty = false;
  menu(false);
  $('#account').open = false;
  $('#alert').hidden = true;
  for (const item of document.querySelectorAll('nav [data-go]')) {
    if (item.dataset.go === page) item.setAttribute('aria-current','page');
    else item.removeAttribute('aria-current');
  }
  const [name, mount] = pages[page];
  S.page = page;
  document.title = name + ' · neo-rs';
  $('#crumb-page').textContent = name;
  $('#page').innerHTML = `<header class="page-head"><h1 tabindex="-1">${name}</h1><span id="page-status"></span>
    <div class="spacer"></div><span id="updated"></span>
    <button data-refresh>${icon('refresh')}${refreshLabel}</button></header><div id="view" aria-busy="true"></div>`;
  const root = $('#view');
  current = { root, ...mount(root, arg) };
  $('#page h1').focus({ preventScroll:true });
  window.scrollTo(0,0);
  refresh(true);
}

window.addEventListener('networkchange', event => {
  if (devnet && S.session && S.page === 'network') updateHeader(event.detail);
});
window.addEventListener('navigate', event => navigate(event.detail.page, event.detail.arg));
window.addEventListener('sessionupdate', event => {
  if (!S.session) return;
  $('#session-expires').textContent = when(S.session.expires_at);
  if (event.detail.signing) current?.signingChanged?.();
});
window.addEventListener('sessionend', () => login(t('会话已结束，请重新登录。','Session ended. Sign in again.')));
window.addEventListener('beforeunload', event => {
  if (dirty) { event.preventDefault(); event.returnValue = true; }
});
document.addEventListener('visibilitychange', () => {
  clearTimeout(timer);
  if (S.live && !document.hidden) refresh();
});
document.addEventListener('keydown', event => {
  if (event.key === 'Escape' && S.session) { menu(false); $('#account').open = false; }
});
document.addEventListener('click', event => {
  if (S.session && !event.target.closest('#account')) $('#account').open = false;
});
// The page may clear dirty again when the last edited field is restored.
app.addEventListener('input', event => { if (event.target.closest('[data-guard]')) dirty = true; },true);
app.addEventListener('saved', () => { dirty = false; });
on(app,'click','[data-menu]', () => menu(!app.classList.contains('nav-open')));
on(app,'click','[data-lang]', node => {
  if (!allowDiscard()) return;
  dirty = false;
  if (preference('language',node.dataset.lang)) location.reload();
  else toast(t('浏览器不允许保存语言偏好','Language preference unavailable'),true);
});
on(app,'click','#theme', () => {
  const value = document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark';
  theme(value);
  preference('theme',value);
});
on(app,'click','#live', () => {
  S.live = !S.live;
  liveStatus();
  clearTimeout(timer);
  if (S.live) refresh();
});
on(app,'click','[data-refresh]', async () => {
  if (current?.busy || !allowDiscard()) return;
  dirty = false;
  await refresh(true);
});
on(app,'click','[data-reload-console]', () => {
  if (!allowDiscard()) return;
  dirty = false;
  location.reload();
});
on(app,'click','#logout', async () => {
  if (!allowDiscard()) return;
  await api('/session/logout','POST');
  login();
});
try {
  const session = await api('/session');
  if (session.authenticated) start(session);
  else login();
} catch (error) { login(error.message); }
