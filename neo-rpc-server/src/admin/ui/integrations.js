// This view reads only the authenticated node report. Never probe a service
// from the browser: its loopback address may belong to a different machine.
import { S, api, badge, copy, esc, fmt, note, pairs, sampledRole, section, stale, t, toggleLabel, when } from './base.js';
import { displayName } from './overview.js';
import { councilStatus } from './council-status.js';
import { initialPeerWait, roleLabel } from './config.js';

const unknown = t('未确认','Unknown');
const names = {
  p2p:'P2P', rpc:'JSON-RPC', agent:'Agent MCP', explorer:t('区块浏览器','Explorer'),
  web:t('管理台','Web console'), health:t('健康与指标','Health & metrics'),
  metrics:'Prometheus', sidecar:t('状态同步','State sync'), webhook:'Webhook',
};
const states = {
  started:badge(t('已启动','Started'),'ok'), configured:badge(t('已配置','Configured'),'info'),
  disabled:badge(t('未启用','Off')), failed:badge(t('失败','Failed'),'err'),
  unavailable:badge(t('不可用','Unavailable'),'warn'),
};
const scopes = {loopback:t('本机','Loopback'),all:t('所有接口','All interfaces'),external:t('指定接口','Specific interface')};
const label = (map,key) => Object.hasOwn(map,key) ? map[key] : unknown;

function service(s) {
  const active = s.state === 'started' || s.state === 'configured';
  const port = active && Number.isInteger(s.port) && s.port > 0 && s.port <= 65535 ? s.port : null;
  const host = s.loopback_host === '::1' ? '[::1]' : s.loopback_host === '127.0.0.1' ? '127.0.0.1' : null;
  const local = host && s.scope === 'loopback' && port;
  const address = local ? host+':'+port : port ? label(scopes,s.scope)+' · '+port :
    active && s.id === 'webhook' ? t('出站','Outbound') : '—';
  const links = [];
  if (local) {
    const url = (s.tls ? 'https://' : 'http://')+address;
    if (s.id === 'health' || s.id === 'metrics') {
      for (const path of ['/livez','/readyz','/metrics']) links.push(copy(url+path,path));
    } else if (s.id === 'agent') links.push(copy(url+'/mcp','/mcp'));
    else if (s.id === 'web' || s.id === 'explorer' || (s.id === 'rpc' && typeof s.tls === 'boolean')) {
      links.push(copy(url+'/',t('地址','URL')));
    }
  }
  return `<div class="integration-service"><strong>${names[s.id]}</strong><span>${label(states,s.state)}</span>
    <span>${address}</span><div class="actions">${links.join('')}</div></div>`;
}

function endpoints(services) {
  const rows = services.filter(s=>s && Object.hasOwn(names,s.id)).map(service).join('');
  return section(t('本次启动的服务','Services at startup'), (rows || note(unknown)) +
    note(t('仅显示启动信息，未探测端口或 Webhook 投递。回环地址指节点主机。Agent 令牌还受访问策略限制。',
      'Startup information only. Ports and webhook delivery are untested. Loopback refers to the node host. Access policy also applies to Agent tokens.')),
    `<div class="actions"><button data-go="metrics" data-arg="report">${t('监控配置','Telemetry')}</button>
      <button data-go="access" data-arg="otp">${t('Agent 权限','Agent access')}</button></div>`);
}

function hosting(r) {
  const s = S.overview.snapshot;
  const managers = {systemd:'systemd',launchd:'launchd',windows_service:'Windows SCM',docker:'Docker',kubernetes:'Kubernetes'};
  const scope = {system:t('系统级','System'),user:t('用户级','User')};
  const os = {linux:'Linux',macos:'macOS',windows:'Windows'};
  const name = r.service_name ? esc(r.service_name)+' · '+label(scope,r.scope) : unknown;
  return section(t('运行环境','Runtime'),pairs([
    [t('网络','Network'),esc(displayName(s.network_name))+' · '+esc(s.network_magic)],
    [t('部署角色','Role'),S.overview.role ? esc(displayName(S.overview.role)) : t('自定义','Custom')],
    [t('系统与托管环境','OS & manager'),label(os,r.os)+' · '+label(managers,r.manager)],
    [t('服务名称与范围','Service & scope'),name],
    [t('内置监督器','Node supervisor'),toggleLabel(r.supervised)],
    ...(r.manager === 'systemd' || r.systemd_notify ? [
      ['systemd notify',toggleLabel(r.systemd_notify)],['Watchdog',toggleLabel(r.watchdog)],
    ] : []),
  ]),`<button data-go="roles">${t('角色与服务','Roles & services')}</button>`);
}

// Render one relevant workflow. Actions navigate only, so a refresh never
// opens a wallet, sends model evidence or queries another service.
function roleChecks(health) {
  const r = sampledRole(health);
  if (!r) return '';
  const height = n => Number.isSafeInteger(n) && n >= 0 && n <= 0xffffffff ? 'H'+fmt(n) : '—';
  const count = n => Number.isSafeInteger(n) && n >= 0 ? fmt(n) : '—';
  const label = (name,value) => `<span>${name} <strong>${value}</strong></span>`;
  const logs = `<button class="text" data-go="metrics" data-arg="logs">${t('查看日志','Logs')}</button>`;
  const shortcut = (page,text) => `<button class="primary" data-go="${page}">${text}</button>`;
  let title, items, action, state = r.state, peerWait = '';
  if (r.role === 'exchange' || r.role === 'archive') {
    title = t('交易与索引','Transactions & indexes');
    items = [
      label(t('账本','Ledger'),height(r.observed_height)),
      label(t('应用日志','Application logs'),height(r.application_logs_height)),
      label(t('代币索引','Token index'),height(r.tokens_tracker_height)),
    ];
    action = shortcut('pool',t('核对交易','Check transaction'));
  } else if (r.role === 'candidate' || r.role === 'consensus') {
    title = t('选举与共识','Election & consensus');
    // A consensus wallet can select a validator without a pinned public key.
    // Only an explicit null and a timed sample support this actor-only reading.
    const unpinned = r.role === 'consensus' && r.validator_for_next_block === null &&
      Number.isSafeInteger(health.sample_age_ms);
    const signing = health.lag === 0 && r.ready === true && r.state === 'validating' &&
      r.dbft_running === true && (r.validator_for_next_block === true || unpinned) &&
      r.observed_height < 0xffffffff && r.signing_height === r.observed_height + 1;
    if (!signing && state === 'validating') state = 'waiting_for_round';
    if (health.lag === 0 && Number.isSafeInteger(health.sample_age_ms) &&
        !health.fatal_error && !health.draining && !health.shutting_down) peerWait = initialPeerWait(r);
    items = [
      label(t('选举快照','Election snapshot'),height(r.observed_height)),
      label(t('采样签名高度','Sampled signing height'),signing ? height(r.signing_height) : '—'),
      label(t('验证人数量','Validators'),count(r.validator_count)),
    ];
    action = shortcut('roles',t('核对共识轮次与恢复','Inspect round and recovery'));
  } else if (r.role === 'oracle' || r.role === 'state-validator') {
    const oracle = r.role === 'oracle';
    if (r.designation_height !== r.observed_height + (oracle ? 1 : 0) || r.designation_height > 0xffffffff) return '';
    title = oracle ? t('预言机响应','Oracle responses') : t('状态根投票','State root votes');
    const active = r.ready === true && r.worker_running === true && r.service_active === true &&
      r.designated === true && health.lag === 0;
    const ready = typeof r.worker_running === 'boolean' && typeof r.service_active === 'boolean' ?
      active ? t('服务已就绪','Service ready') : t('服务未就绪','Service not ready') :
      t('服务状态未确认','Service readiness unknown');
    items = [
      label(t('指定名单','Designation'),height(r.designation_height)),
      label(t('签名门槛','Quorum'),r.designated_count > 0 ?
        count(r.required_signatures)+' / '+count(r.designated_count) : '—'),
      r.worker_running == null ? '' : badge(r.worker_running === true ?
        t('后台任务运行中','Worker running') : t('后台任务已停止','Worker stopped')),
      badge(ready,active?'ok':'warn'),
      oracle ? label(t('待处理响应','Pending responses'),count(r.oracle?.pending)) :
        label(t('待验证状态根','Pending roots'),count(r.voting?.pending)),
    ];
    action = shortcut('roles',t('查看任务进度','Inspect progress'));
  } else return '';
  return section(title,`<div class="actions">${items.join('')}</div>`+peerWait,
    `<div class="actions">${badge(roleLabel(state))}${logs}${action}</div>`);
}

function blockers(h) {
  if (h?.healthy !== false || h.sample_status !== 'fresh') return '';
  const reasons = [];
  if (h.min_peers > 0 && h.peer_count != null && h.peer_count < h.min_peers) {
    reasons.push(t('连接数低于最小要求','Below the minimum peer count')+' ('+fmt(h.min_peers)+')');
  }
  if (h.max_lag != null && h.lag > h.max_lag) reasons.push(t('区块头差距超限','Header lag above limit'));
  if (h.max_block_age_secs > 0 && h.block_age_secs > h.max_block_age_secs) reasons.push(t('最新区块过旧','Block too old'));
  if (h.max_block_age_secs > 0 && h.clock_skew_future_secs > h.max_block_age_secs) reasons.push(t('区块时间超前','Block timestamp ahead'));
  if (h.role_status?.ready === false) reasons.push(t('角色未就绪','Role not ready'));
  if (Object.values(h.indexers || {}).some(i=>i?.healthy === false)) reasons.push(t('索引未就绪','Indexes not ready'));
  return reasons.length ? note(reasons.join(' · '),'warn') : '';
}

function readiness(h) {
  const fresh = h?.sample_status === 'fresh';
  const verdict = h?.fatal_error ? badge(t('严重错误','Fatal error'),'err')
    : h?.shutting_down || h?.draining ? badge(t('停止中','Stopping'),'warn')
    : h?.readiness_pause_ms > 0 ? badge(t('就绪检查已暂停','Readiness paused'),'warn')
    : !fresh || typeof h.healthy !== 'boolean' ? badge(unknown,'warn')
    : h.healthy ? badge(t('节点已就绪','Node ready'),'ok','check') : badge(t('节点未就绪','Not ready'),'warn');
  return section(t('节点就绪检查','Node readiness'),pairs([
    [t('高度采样','Height sample'),label({fresh:t('有效','Fresh'),stale:t('已过期','Stale'),unavailable:t('暂无样本','Unavailable')},h?.sample_status)],
    [t('已提交高度','Committed height'),fresh ? fmt(h.current_height) : '—'],
    [t('区块头差距','Header lag'),fresh ? fmt(h.lag) : '—'],
    [t('对等节点','Peers'),fresh ? fmt(h.peer_count) : '—'],
    [t('角色采样','Role sample'),!fresh || h.role_sample_current == null ? unknown :
      h.role_sample_current ? t('同高度','Same height') : t('未确认同高度','Height not confirmed')],
  ]) + blockers(h) + note(t('专用健康端口的 /livez 检查进程存活，/readyz 和 /healthz 评估节点就绪。管理台 /readyz 只检查管理快照是否新鲜。',
    'On a health port, /livez checks process liveness. /readyz and /healthz evaluate node readiness. Console /readyz checks only the age of its snapshot.')),verdict);
}

const outcomes = {
  current:t('检查时已是最新','Current at check'), manual_plan:t('手动计划优先','Manual plan takes priority'),
  manual_upgrade_required:t('需手动升级','Manual upgrade needed'), rolled_back:t('已跳过回滚版本','Rolled-back release skipped'),
  staged:t('已交接，待核实安装','Handed off, verify installation'), failed:t('检查失败','Check failed'),
  rate_limited:t('请求受限','Rate limited'),
};
const stamp = ms => Number.isSafeInteger(ms) && ms > 0 && ms <= 8640000000000000 ? when(ms/1000) : '—';
function updates(r,u) {
  const check = u?.autoupgrade;
  const active = r.autoupgrade && r.autoupgrade_active === false
    ? badge(t('已请求，未启用','Requested but inactive'),'warn') : toggleLabel(r.autoupgrade_active);
  const plan = u?.manual_plan == null ? unknown : !u.manual_plan ? t('无','None') : u.apply_at_height == null ?
    t('无高度限制','No height limit') : t('高度 ','Height ')+fmt(u.apply_at_height);
  const candidateKnown = typeof u?.rollback_available === 'boolean';
  const history = u ? [
    [t('手动计划','Manual plan'),plan],
    [t('上次自动检查','Last auto check'),check ? label(outcomes,check.result)+' · '+stamp(check.checked_at_ms) : '—'],
    ...(check ? [
      [t('当时版本 / 最新版本','Checked / latest'),esc(check.current_version || '—')+' / '+esc(check.latest_version || '—')],
      [t('记录的下次检查','Recorded next check'),stamp(check.next_check_at_ms)],
    ] : []),
    [t('上次升级','Last upgrade'),stamp(u.last_upgraded_at_ms)],
    [t('上次回滚','Last rollback'),stamp(u.last_rollback_at_ms)],
    [t('回滚候选程序','Rollback candidate'),!candidateKnown ? unknown :
      u.rollback_available ? t('已找到文件','File found') : t('未找到候选','None found')],
  ] : [];
  return section(t('版本与升级','Version & upgrades'), pairs([
    [t('运行版本','Running version'),esc(S.overview.snapshot.version)],
    [t('本次自动更新','Auto-update this run'),active],
    ...history,
  ]) + (!u ? note(t('无法读取升级记录。','Upgrade records unavailable.'),'warn') : '') +
    (candidateKnown ? note(t('仅检查记录中摘要不同的备份文件是否存在。回滚前请在主机核验文件和剩余空间。',
      'This check only looks for a backup file with a different recorded digest. Verify the file and free space on the host before rollback.')) : '') +
    (u?.manual_plan && r.supervised === false ? note(t('未启用内置监督器，手动计划不会自动执行。',
    'The node supervisor is off. The manual plan will not run automatically.'),'warn') : ''));
}

function guidance(r) {
  const system = r.scope === 'system' && ['linux','macos'].includes(r.os) ? ' --system' : '';
  const name = typeof r.service_name === 'string' && /^[a-z][a-z0-9_-]{0,47}$/.test(r.service_name) ? r.service_name : 'node';
  const plan = 'neo-node service plan --name ' + name + (system ? ' --system --user neo' : '') +
    ' --work-dir "<WORK_DIR>" -- --config "<CONFIG_FILE>" --web --admin-token-file "<TOKEN_FILE>"';
  return section(t('主机核对命令','Host checks'),note(t(
    '请在主机核对服务范围、名称和账号。名称未知时示例使用 node。请填写绝对路径，令牌只填文件路径。此页不查询服务注册状态，也不安装或重启服务。',
    'Verify the service scope, name and account on the host. An unknown name defaults to node in these examples. Use absolute paths, including the token file path. This page does not query registration, install or restart services.')) + pairs([
    [t('核对服务','Service status'),copy('neo-node service status --name '+name+system)],
    [t('预览部署','Preview service'),copy(plan)],
    [t('核对升级','Upgrade status'),copy('neo-node upgrade status --upgrade-dir "<UPGRADE_DIR>" --json')],
  ]));
}

export function integrations(root) {
  root.classList.add('integrations');
  let timer;
  const dispose = () => clearTimeout(timer);
  function expire() {
    dispose();
    root.innerHTML = note(t('系统集成数据已过期，请刷新。','Integration data is stale. Refresh to retry.'),'warn');
  }
  function draw({runtime,services,upgrade},health) {
    const focused = root.querySelector('button:focus');
    const {copy,go,arg} = focused?.dataset || {};
    root.innerHTML = `<div class="two">${hosting(runtime)}${readiness(health)}</div>` +
      councilStatus(health) + roleChecks(health) + endpoints(services) +
      `<div class="two">${updates(runtime,upgrade)}${guidance(runtime)}</div>`;
    // Two actions may lead to the same permissions page. Preserve the exact control.
    if (copy || go) {
      const same = [...root.querySelectorAll('button')].find(b=>copy ?
        b.dataset.copy === copy : b.dataset.go === go && b.dataset.arg === arg && b.textContent === focused.textContent);
      same?.focus({preventScroll:true});
    }
  }
  async function refresh() {
    if (stale(S.overview)) return expire();
    const started = performance.now();
    let report;
    try { report = await api('/integrations'); }
    catch (error) {
      if (!root.isConnected) return;
      expire();
      if (error.status !== 503) throw error;
    }
    if (!root.isConnected) return;
    dispose();
    if (!report?.runtime || !Array.isArray(report.services)) {
      root.innerHTML = note(t('暂时无法读取系统集成信息。','System integration report unavailable.'),'warn');
      return;
    }
    if (stale(S.overview)) return expire();
    const health = report.readiness;
    if (health?.sample_status === 'fresh') {
      // The health sample has its own 0..=5000 ms window. Charge request time
      // conservatively and let the sample expire even if live updates are paused.
      const age = health.sample_age_ms;
      const lifetime = age === undefined ? 5000 :
        Number.isSafeInteger(age) && age >= 0 ? 5001 - age : 0;
      const remaining = lifetime - (performance.now() - started);
      const expireSample = () => {
        if (!root.isConnected) return;
        if (stale(S.overview)) return expire();
        draw(report,{sample_status:'stale'});
      };
      if (remaining <= 0) return expireSample();
      timer = setTimeout(expireSample,Math.ceil(remaining));
    }
    draw(report,health);
  }
  return { refresh, tick:refresh, expire, dispose };
}
