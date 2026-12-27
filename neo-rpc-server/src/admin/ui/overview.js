import {
  $, S, api, badge, change, copy, dialog, duration, empty, esc, field, fmt, icon,
  input, note, on, pairs, row, section, t, table, toast, toggleLabel, when,
} from './base.js';
import { queueTable } from './pool.js';
import { councilStatus } from './council-status.js';

export function displayName(value) {
  if (!value) return '—';
  const style = { mainnet:'MainNet',testnet:'TestNet',privatenet:'PrivateNet',
    mdbx:'MDBX',rocksdb:'RocksDB',rpc:'RPC',neofs:'NeoFS',dbft:'dBFT','state-validator':'State Validator' };
  const id = value.toLowerCase();
  return Object.hasOwn(style,id) ? style[id] : value[0].toUpperCase() + value.slice(1);
}

export function syncBadge({ snapshot:s, stale }) {
  if (!s.updated_at_unix) return badge(t('等待采样','Waiting for data'));
  if (stale) return badge(t('数据过期','Stale snapshot'),'err','warn');
  if (s.fast_sync) return badge(t('快速同步中','Fast sync'),'info');
  if (s.is_syncing || s.header_lag || s.peer_lag) return badge(t('同步中','Syncing'),'info');
  return s.peer_count ? badge(t('已同步','Synced'),'ok','check') :
    badge(t('暂无对等节点','No peers'),'warn','warn');
}

const block = t('区块高度','Block height'), header = t('区块头高度','Header height');
const series = [
  ['blocks', block, 'roles', t('已确认的区块高度','Persisted blocks')],
  ['headers', header, 'pool', t('最新的区块头高度','Known headers')],
  ['peers', t('对等节点','Peers'), 'peers', t('当前已连接的节点数','Current connections')],
  ['pool', t('交易池','Mempool'), 'pool', t('待处理的交易数量','Verified + unverified')],
];
const ranges = [[1,t('1小时','1h')],[6,t('6小时','6h')],[24,t('24小时','24h')],[168,t('7天','7d')]];
const dayTime = stamp => new Date(stamp * 1000).toLocaleString(document.documentElement.lang,
  { month:'numeric', day:'numeric', hour:'2-digit', minute:'2-digit', hourCycle:'h23' });

// Use the actual sample times. End a path at a sampling gap rather than
// implying the node stayed healthy throughout the missing interval.
function graph(data, bucket, keys, width, height, mini) {
  if (data.length < 2) return mini ? '' : empty(data.length
    ? t('正在采集趋势数据','Collecting trend samples')
    : t('等待首个有效快照','Waiting for the first sample'));
  const low = Math.min(...data.flatMap(d => keys.map(k => d[k])));
  const high = Math.max(...data.flatMap(d => keys.map(k => d[k])));
  // Round the height scale to a legible multiple without clipping either curve.
  const target = Math.max(1,(high - low) / 6);
  const scale = 10 ** Math.floor(Math.log10(target));
  const step = mini ? Math.max(1,high-low) :
    Math.ceil(scale * [1,1.5,2,2.5,3,4,5,6,8,10].find(k => k * scale >= target));
  const bottom = mini ? low : Math.max(0, Math.floor(low / step) * step - (high - low < 2 ? 2 : 0));
  const n = mini ? 1 : Math.max(4,Math.ceil((high - bottom) / step));
  const left = mini ? 1 : Math.max(36, fmt(bottom + step * n).length * 8 + 12);
  const right = width - (mini ? 1 : 12);
  const top = mini ? 3 : 11, base = height - (mini ? 3 : 33);
  const span = data.at(-1).at - data[0].at;
  const x = d => left + (right - left) * (d.at - data[0].at) / (span || 1);
  const y = value => base - (base - top) * (value - bottom) / (step * n);
  let markup = '';
  if (!mini) {
    for (let i = 0; i <= n; i++) {
      const value = bottom + step * i, line = y(value);
      markup += `<path class="grid" d="M${left} ${line}H${right}"/>
        <text x="${left - 9}" y="${line + 4}" text-anchor="end">${fmt(value)}</text>`;
    }
    const long = span >= 86400;
    const ticks = span ? Math.max(1,Math.min(span, Math.floor((right-left) / (long ? 128 : 76)))) : 0;
    for (let i = 0; i <= ticks; i++) {
      const pos = left + i * (right-left) / (ticks || 1);
      const at = data[0].at + Math.round(i * span / (ticks || 1));
      const stamp = long ? dayTime(at) : when(at,true).slice(0, span >= 3600 ? 5 : 8);
      markup += `<path class="grid" d="M${pos} ${top}V${base}"/>
        <text x="${pos}" y="${base+23}" text-anchor="${!i ? 'start' : i === ticks ? 'end' : 'middle'}">${esc(stamp)}</text>`;
    }
  }
  const groups = [[]];
  for (const d of data) {
    if (d.at - groups.at(-1).at(-1)?.at > bucket * 2 + 10) groups.push([]);
    groups.at(-1).push(d);
  }
  for (const key of keys) {
    const id = (mini ? 'mini-' : 'chart-') + key;
    markup += `<g class="curve ${key}"><defs><linearGradient id="${id}" x2="0" y2="1">
      <stop offset="0" stop-color="currentColor" stop-opacity=".21"/>
      <stop offset="1" stop-color="currentColor" stop-opacity=".025"/></linearGradient></defs>`;
    for (const group of groups) {
      let path = '';
      for (const d of group) {
        const a = x(d).toFixed(1), b = y(d[key]).toFixed(1);
        path += !path ? `M${a} ${b}` : mini && !['blocks','headers'].includes(key) ? `L${a} ${b}` : `H${a}V${b}`;
      }
      if (key === keys[0]) markup += `<path fill="url(#${id})" d="${path}V${base}H${x(group[0])}Z"/>`;
      markup += `<path class="line" d="${path}"/>`;
      if (group.length === 1) markup += `<circle cx="${x(group[0])}" cy="${y(group[0][key])}" r="3" fill="currentColor"/>`;
    }
    markup += '</g>';
  }
  return `<svg class="${mini ? 'spark' : 'plot'}" viewBox="0 0 ${width} ${height}" role="img"
    aria-label="${esc(keys.map(k => series.find(([id]) => id === k)[1] + ' ' + fmt(data.at(-1)[k])).join(' · '))}">${markup}</svg>`;
}

function nodeInfo(ov) {
  const s = ov.snapshot;
  const used = s.disk_total_gb - s.disk_free_gb;
  const percent = used * 100 / s.disk_total_gb;
  const disk = s.disk_free_gb != null && s.disk_total_gb > 0 && used >= 0
    ? `<progress aria-label="${t('磁盘使用','Disk usage')}" max="100" value="${percent}"></progress>
        <small>${used.toFixed(1)} / ${s.disk_total_gb.toFixed(1)} GB (${percent.toFixed(1)}%)</small>`
    : t('未采样','Not sampled');
  return pairs([
    [t('网络','Network'), esc(displayName(s.network_name))],
    [t('运行角色','Role'), esc(ov.role ? displayName(ov.role) : t('自定义','Custom'))],
    [t('运行时长','Uptime'), duration(ov.uptime_secs)],
    [t('存储引擎','Storage'), esc(displayName(s.storage_backend))],
    [t('执行模式','Execution'), esc(displayName(s.execution_mode))],
    [t('磁盘使用','Disk usage'), disk],
  ]);
}

function diagnostics(s) {
  return `<div class="two">` + section(t('节点服务','Node services'), pairs([
    ['RPC',toggleLabel(s.rpc_enabled)], [t('dBFT 配置','dBFT configuration'),toggleLabel(s.consensus_enabled)],
    ['Oracle',toggleLabel(s.oracle_enabled)], ['State Service',toggleLabel(s.state_service_enabled)],
    [t('隐私服务','Privacy'),toggleLabel(s.privacy_enabled)], ['TEE',toggleLabel(s.tee_enabled)],
  ]),`<button class="text" data-go="roles">${t('角色详情','Role details')}</button>`) + section(t('同步详情','Sync details'), pairs([
    [t('区块头差距','Header lag'),fmt(s.header_lag)],
    [t('对等节点差距','Peer lag'),fmt(!S.overview.stale && s.peer_count ? s.peer_lag : null)],
    [t('本地状态根高度','Local root height'),fmt(s.state_local_root_index)],
    [t('已验证状态根高度','Validated root height'),fmt(s.state_validated_root_index)],
    [t('状态根差距','State lag'),fmt(s.state_lag)],
    [t('延迟转发','Deferred relays'),fmt(s.deferred_relay_count)],
  ])) + '</div>';
}

function bytes(n) {
  if (n == null) return '—';
  const i = Math.max(0, Math.min(4, Math.floor(Math.log(n || 1) / Math.log(1024))));
  return (n / 1024 ** i).toFixed(i ? 2 : 0) + ' ' + ['B','KiB','MiB','GiB','TiB'][i];
}
function jobs(s, backup, stats) {
  const status = job => !job ? '—' : badge(job.state, job.state === 'failed' ? 'err' : 'info') +
    (job.elapsed_ms != null ? ' ' + fmt(job.elapsed_ms) + ' ms' : '') + (job.error ? note(job.error,'err') : '');
  const folders = (stats?.stores || []).map(store =>
    `<details><summary>${esc(store.name)} · ${bytes(store.bytes)} · ${fmt(store.entries)} ${t('条记录','entries')}</summary>
      <p>${copy(store.path)} · ${t('磁盘占用','On disk')} ${bytes(store.disk_bytes)}</p>` +
    table([t('数据表','Table'),t('键前缀','Prefix'),t('记录','Entries'),t('大小','Size'),t('占比','Share')],
      store.tables.map(item => row(esc(item.name), esc(item.prefix), fmt(item.entries), bytes(item.bytes),
        (store.bytes ? (100 * item.bytes / store.bytes).toFixed(1) : '0') + '%'))) + '</details>').join('');
  return section(t('存储与备份','Storage & backup'), pairs([
    [t('数据目录','Data path'), s.storage_path ? copy(s.storage_path) : t('内存','In memory')],
    [t('只读模式','Read-only'),toggleLabel(s.storage_read_only)],
    [t('最近备份','Last backup'),status(backup) + (backup?.target ? ' ' + copy(backup.target) : '')],
    [t('备份起始高度','Backup start height'), fmt(backup?.block_height_at_start)],
    [t('存储统计','Storage scan'),status(stats)],
  ]) + folders, `<div class="actions"><button id="measure" ${!stats || stats.state === 'running' ? 'disabled' : ''}>${t('统计空间','Measure')}</button>
    <button id="backup" ${!s.storage_path || !backup || backup.state === 'running' ? 'disabled' : ''}>${t('新建备份','Back up')}</button></div>`);
}

export function overview(root) {
  let hours = 6, history = { samples:[], bucket_seconds:5 }, nextHistory = 0, nextJobs = 0;
  let generation = 0, backup, storage, lastCouncil;
  root.innerHTML = `<section class="panel stats"></section>
    <div id="council-status" hidden></div>
    <div class="trend-row"><section class="panel trend"><header><h2>${t('同步趋势','Sync trend')}</h2>
      <div class="legend"><span>${block}</span><span>${header}</span></div>
      <div class="segments">${ranges.map(([value,label]) =>
        `<button data-range="${value}" aria-pressed="${hours === value}">${label}</button>`).join('')}</div>
    </header><div id="graph"></div></section>${section(t('节点信息','Node information'), '<div id="info"></div>',
      `<button class="text" data-go="integrations">${t('系统集成','Integrations')}</button>`)}</div>
    <div id="activity"></div><div id="diagnostics"></div><div id="jobs"></div>`;
  const chart = $('#graph',root);
  const points = () => {
    const list = history.samples;
    const s = S.overview?.snapshot;
    if (!s || S.overview.stale || s.updated_at_unix <= (list.at(-1)?.at || 0)) return list;
    return list.concat({ at:s.updated_at_unix, blocks:s.block_height, headers:s.header_height, peers:s.peer_count, pool:s.mempool_total });
  };
  function draw() {
    const data = points();
    chart.innerHTML = graph(data,history.bucket_seconds,['blocks','headers'], Math.max(240,chart.clientWidth),
      Math.max(140,chart.clientHeight),false);
  }
  const observer = new ResizeObserver(draw);
  observer.observe(chart);

  function render() {
    const s = S.overview.snapshot, samples = points().slice(-150);
    const council = councilStatus();
    // Keep the same controls and keyboard focus when only heights change.
    if (lastCouncil !== council) {
      const panel = $('#council-status',root);
      panel.hidden = !council;
      panel.innerHTML = council;
      lastCouncil = council;
    }
    const values = [s.block_height,s.header_height,s.peer_count,s.mempool_total];
    $('.stats',root).innerHTML = series.map(([key,label,glyph,description],i) =>
      `<div class="stat"><div>${icon(glyph)}${label}</div><strong>${fmt(s.updated_at_unix ? values[i] : null)}</strong>
      <small>${description}</small>${graph(i < 2 ? samples : samples.slice(-35),history.bucket_seconds,[key],94,50,true)}</div>`).join('');
    $('#info',root).innerHTML = nodeInfo(S.overview);
    $('#diagnostics',root).innerHTML = diagnostics(s);
    draw();
  }
  async function loadHistory() {
    const request = ++generation;
    const data = await api('/history?hours=' + hours);
    if (request !== generation || !root.isConnected) return;
    history = data;
    nextHistory = Date.now() + Math.min(data.bucket_seconds,60) * 1000;
    render();
  }
  on(root,'click','[data-range]', async btn => {
    hours = Number(btn.dataset.range);
    for (const choice of root.querySelectorAll('[data-range]')) choice.setAttribute('aria-pressed',String(choice === btn));
    nextHistory = 0;
    history.samples = [];
    draw();
    await loadHistory();
  });

  async function activity() {
    const area = $('#activity',root);
    const link = `<button class="text" data-go="pool">${t('查看全部','View all')}${icon('arrow')}</button>`;
    try {
      const report = await api('/mempool?limit=5');
      const alert = report.attention ? badge(t(`${fmt(report.attention)} 笔需关注`, `${fmt(report.attention)} to review`),'warn','warn') : '';
      area.innerHTML = section(t('交易池动态','Mempool activity'),queueTable(report.items), alert + link);
    } catch (error) {
      if (error.name !== 'AbortError') area.innerHTML = section(t('交易池动态','Mempool activity'),note(error.message,'warn'),link);
    }
  }
  async function refreshJobs() {
    const s = S.overview.snapshot;
    if (!s.storage_path) {
      $('#jobs',root).innerHTML = jobs(s);
      return;
    }
    [backup,storage] = await Promise.all(['/backup','/storage'].map(path => api(path).catch(() => null)));
    if (!root.isConnected) return;
    const area = $('#jobs',root);
    const open = Array.from(area.querySelectorAll('details'), d => d.open);
    area.innerHTML = jobs(s,backup,storage);
    area.querySelectorAll('details').forEach((d,i) => { d.open = !!open[i]; });
    nextJobs = Date.now() + ([backup,storage].some(job => job?.state === 'running') ? 5000 : 60000);
  }
  on(root,'click','#backup',async () => {
    const path = S.overview.snapshot.storage_path?.replace(/[\\/]+$/, '');
    const suggestion = path + '-backup-' + new Date().toISOString().slice(0,16).replace(/[:T]/g,'-');
    const form = await dialog(t('新建备份','Create backup'),
      field(t('目标目录','Destination'),input('target',suggestion,'required'),
        t('填写数据目录以外的新路径。','Choose a new path outside the data directory.')),t('备份','Back up'));
    await change('/backup/start',{target:form.get('target').trim()},{sensitive:false});
    toast(t('备份已启动','Backup started'));
    await refreshJobs();
  });
  on(root,'click','#measure',async () => {
    await change('/storage/measure',{}, { sensitive:false, title:t('统计空间','Measure storage'),
      confirm:note(t('该操作会读取每条存储记录。大型节点可能需要几分钟。','This reads every entry and can take several minutes.'),'warn') });
    toast(t('统计已启动','Scan started'));
    await refreshJobs();
  });
  async function update(force) {
    render();
    if (force || Date.now() >= nextHistory) await loadHistory();
    if (!root.isConnected) return;
    await activity();
    if (root.isConnected && (force || Date.now() >= nextJobs)) await refreshJobs();
  }
  return { refresh:() => update(true), tick:() => update(false), expire:render, dispose:() => observer.disconnect() };
}
