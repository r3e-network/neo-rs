import {
  $, S, api, badge, change, copy, dialog, duration, empty, esc, field, fmt, icon,
  input, note, on, pairs, row, section, stale, t, table, toast, toggleLabel, when,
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

const count = n => Number.isSafeInteger(n) && n >= 0;

// A disconnected node may still have work up to its locally known header.
function localHeaderTarget(s,p) {
  return s.peer_count === 0 && p.kind === 'p2p' && p.phase === 'catching_up' && p.unit === 'blocks' &&
    s.header_lag > 0 && s.header_lag === s.header_height - s.block_height &&
    p.total === s.header_height && p.target_height === s.header_height;
}

// Keep the same five-second window as agent_monitor. Also guard against
// mixed observations from nodes that sampled P2P progress independently.
function peerSampleIssue({snapshot:s,bootstrap,server_time_unix:now,fresh_for_secs:ttl,freshUntil}) {
  const p = s.sync_progress;
  if (bootstrap || p?.kind !== 'p2p' || p.state !== 'running') return '';
  const age = (now ?? s.updated_at_unix) - p.updated_at_unix;
  const received = freshUntil - ttl * 1000;
  const held = Number.isFinite(received) ? Math.floor(Math.max(0,performance.now() - received) / 1000) : 0;
  if (!p.updated_at_unix || !count(age) || age + held > 5) return t('进度样本已过期','Stale progress sample');
  if (p.done !== s.block_height) return t('进度与概览采样高度不同','Sample heights differ');
  if (s.peer_count === 0 && p.phase !== 'connecting' && !localHeaderTarget(s,p)) {
    return t('暂无对等节点','No peers');
  }
  if (p.phase !== 'catching_up' && (s.header_lag || s.peer_lag || s.is_syncing || s.fast_sync)) {
    return t('等待追赶进度更新','Awaiting catch-up data');
  }
  if (s.peer_count && p.phase === 'connecting') return t('等待连接状态更新','Awaiting peer update');
  return '';
}

export function syncBadge(report) {
  const {snapshot:s,stale:expired,bootstrap} = report;
  if (!s.updated_at_unix) return badge(t('等待采样','Waiting for data'));
  if (expired) return badge(t('数据过期','Stale snapshot'),'err','warn');
  const progress = s.sync_progress;
  if (progress?.state === 'failed') return badge(t('同步失败','Sync failed'),'err','warn');
  if (bootstrap) return badge(t('启动中','Starting'),'info');
  if (progress?.kind === 'p2p' && s.peer_count === 0) return badge(t('暂无对等节点','No peers'),'warn','warn');
  if (s.fast_sync) return badge(t('快速同步中','Fast sync'),'info');
  const lagging = s.is_syncing || s.header_lag || s.peer_lag;
  if (!lagging && peerSampleIssue(report)) {
    return badge(t('等待同步采样','Awaiting sync sample'),'info');
  }
  if (lagging || (progress?.state === 'running' && !['following','connecting'].includes(progress.phase))) {
    return badge(t('同步中','Syncing'),'info');
  }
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

const syncKinds = {
  fast_sync:t('快速同步','Fast sync'), ncsp_v2:'NCSP v2', ncsp_v3:'NCSP v3', ncsp_v4:'NCSP v4',
  acc:'ACC', neofs:'NeoFS', p2p:'P2P',
  state_bundle:t('状态包','State bundle'), neofs_snapshot:t('NeoFS 状态快照','NeoFS state snapshot'),
  state_sidecar:t('状态同步服务','State sidecar'),
};
const syncPhases = {
  resolving:t('解析同步源','Resolving source'), checking_cache:t('检查缓存','Checking cache'),
  cached:t('使用本机缓存','Using local cache'), downloading:t('下载数据包','Downloading package'),
  verifying_download:t('校验下载文件','Verifying download'), extracting:t('解压数据包','Extracting package'),
  verifying_signature:t('校验签名','Verifying signature'), verifying_policy:t('核对接收策略','Checking policy'),
  verifying_proof:t('验证证明','Verifying proof'), checking_references:t('核对参考节点','Checking reference nodes'),
  restoring_state:t('恢复合约状态','Restoring contract state'), verifying_state:t('校验状态根','Verifying state root'),
  restoring_ledger:t('恢复账本','Restoring ledger'), restoring_logs:t('恢复应用日志','Restoring application logs'),
  restoring_tokens:t('恢复代币索引','Restoring token indexes'), restoring_reads:t('恢复状态读取记录','Restoring state reads'),
  checking_ledger:t('校验账本','Checking ledger'),
  checking_indexes:t('校验未启用的索引','Checking unselected indexes'), building_trie:t('构建状态树','Building state trie'),
  scanning_prefix:t('扫描已保存的区块','Scanning previously committed blocks'),
  replaying:t('重放区块','Replaying blocks'), flushing:t('写入磁盘','Flushing to disk'),
  connecting:t('连接对等节点','Connecting to peers'), catching_up:t('追赶链尖','Catching up'),
  following:t('跟随新区块','Following new blocks'), completed:t('已完成','Completed'),
};
// Explain long phases whose duration cannot be inferred from a file size.
const phaseDetails = {
  resolving:t('正在选择同步来源并检查本地起点。','Selecting a source and checking the local starting point.'),
  checking_cache:t('正在检查已有文件能否复用。','Checking whether the local files can be reused.'),
  verifying_download:t('正在检查下载文件，尚未完成导入。','Checking the downloaded file before import.'),
  verifying_signature:t('正在核对快照文件与发布者签名。','Checking the snapshot against the publisher’s signature.'),
  verifying_policy:t('正在核对本机配置的导入要求。','Checking the import requirements configured on this node.'),
  verifying_proof:t('正在验证合约状态证明。交易历史和索引需另行核对。','Verifying the contract state proof. Transaction history and indexes require separate checks.'),
  checking_references:t('正在比对参考节点在相同高度返回的区块哈希和状态根。','Comparing block hashes and state roots from reference nodes at the same height.'),
  checking_indexes:t('这些索引在此节点上未启用，当前仅核对包内记录。','Checking package data for indexes that are disabled on this node. These rows are not installed.'),
  building_trie:t('正在从合约数据重建状态树，以便与快照的状态根核对。','Rebuilding the state trie from contract data to compare it with the snapshot root.'),
  verifying_state:t('正在核对本地状态与快照承诺的状态根。','Comparing local state with the root committed by the snapshot.'),
  scanning_prefix:t('正在定位本地尚未导入的区块。扫描不会推进已提交高度。','Locating the first unimported block. Scanning does not advance the committed height.'),
  flushing:t('正在保存同步结果。请等待写入结束再关闭节点。','Saving sync results. Wait for the writes to finish before stopping the node.'),
};

function syncProgress(report) {
  const s = report.snapshot, p = s.sync_progress;
  if (!p || !s.updated_at_unix || stale(report)) return '';
  const kind = Object.hasOwn(syncKinds,p.kind) ? syncKinds[p.kind] : '';
  const phase = p.phase === 'downloading' && p.unit === 'blocks' ? t('下载区块','Downloading blocks') :
    Object.hasOwn(syncPhases,p.phase) ? syncPhases[p.phase] : '';
  const failed = p.state === 'failed', completed = p.state === 'completed' || p.phase === 'completed';
  const work = !completed && !!p.unit && count(p.done);
  if (!kind && !phase && !failed && !completed && !work) return '';
  const title = completed && !failed ? syncPhases.completed : phase || t('同步进度','Sync progress');
  const issue = peerSampleIssue(report);
  const lead = (kind ? badge(kind) : '') + `<h2>${issue || title}</h2>`;
  if (issue || (!failed && p.kind === 'p2p' && ['following','connecting'].includes(p.phase))) {
    return `<div class="sync-line">${lead}<span>${t('区块头差距','Header lag')} ${fmt(s.header_lag)}</span>
      <span>${t('对等节点差距','Peer lag')} ${fmt(s.peer_count ? s.peer_lag : null)}</span></div>`;
  }

  // Quantities, rate and ETA belong to one phase. The retained download
  // and the block target can outlive that phase, so never use them as totals.
  const running = p.state === 'running' && !completed;
  const measured = work && count(p.total) && p.total > 0 && p.done <= p.total;
  const details = [];
  const field = (label,value) => details.push(`<span>${label} <b>${esc(value)}</b></span>`);
  const unit = p.unit === 'rows' ? t(' 条',' rows') : p.unit === 'blocks' ? t(' 块',' blocks') : '';
  const format = p.unit === 'bytes' ? bytes : fmt;
  const target = localHeaderTarget(s,p) ? t('本地区块头高度','Local header height') :
    p.kind === 'p2p' ? t('P2P 估计高度','P2P height estimate') : t('目标高度','Target height');
  const byHeight = p.unit === 'blocks' && !['checking_ledger','scanning_prefix'].includes(p.phase);
  if (work && byHeight) {
    field(t('已提交高度','Committed height'),fmt(p.done));
  } else if (work) {
    const progress = format(p.done) + (measured ? ' / ' + format(p.total) : '');
    field(p.phase === 'downloading' ? t('已下载','Downloaded') : t('已处理','Processed'),progress + unit);
  }
  const height = byHeight && measured ? p.total : p.target_height;
  if (count(height)) field(target,fmt(height));
  const quiet = running && work && count(p.unchanged_seconds) && p.unchanged_seconds > 0;
  if (quiet) field(t('计数未变化','Counter unchanged for'),duration(p.unchanged_seconds));
  if (running && work && !quiet && Number.isFinite(p.rate_per_second) && p.rate_per_second > 0) {
    field(t('速率','Rate'),format(p.rate_per_second) + unit + '/s');
  }
  if (!completed && count(p.elapsed_seconds)) field(t('本阶段用时','Phase elapsed'),duration(p.elapsed_seconds));
  if (running && measured && !quiet && p.done < p.total && count(p.eta_seconds)) {
    field(t('本阶段预计还需','Phase remaining (est.)'),duration(p.eta_seconds));
  }
  if (p.phase !== 'downloading' && count(p.download?.done)) {
    const {done,total} = p.download;
    field(t('已下载','Downloaded'),bytes(done) + (count(total) && total > done ? ' / ' + bytes(total) : ''));
  }
  if (count(p.updated_at_unix) && p.updated_at_unix > 0 && p.updated_at_unix < s.updated_at_unix) {
    field(t('进度更新','Last progress update'),when(p.updated_at_unix,true));
  }
  let status = failed ? badge(t('失败','Failed'),'err','warn') : '', bar = '';
  if (running && measured && Number.isFinite(p.percent) && p.percent >= 0 && p.percent <= 100 &&
    (p.percent === 100) === (p.done === p.total)) {
    const label = t('本阶段进度','Phase progress');
    status = `<span class="sync-percent">${label} <strong>${p.percent}%</strong></span>`;
    bar = `<progress aria-label="${title} · ${label}" max="100" value="${p.percent}"></progress>`;
  }
  const detail = report.bootstrap && running && Object.hasOwn(phaseDetails,p.phase) ? phaseDetails[p.phase] : '';
  return `<div class="sync-line">${lead}${status}</div>${bar}` +
    (detail ? `<p class="sync-description">${esc(detail)}</p>` : '') +
    (details.length ? `<div class="sync-data">${details.join('')}</div>` : '');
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

function startupOverview(report) {
  const s = report.snapshot;
  const info = pairs([
    [t('网络','Network'),esc(displayName(s.network_name)) + (s.network_magic != null ? ' · ' + esc(s.network_magic) : '')],
    [t('启动角色','Configured role'),esc(report.role ? displayName(report.role) : t('自定义','Custom'))],
    [block,fmt(s.block_height)],
    [t('运行时长','Uptime'),duration(report.uptime_secs)],
  ]);
  const hint = t('启动期间仅可查看同步状态。开启实时更新后，本页会自动刷新，启动完成后显示完整概览。',
    'Startup is read-only. With Live on, this page refreshes automatically and opens the dashboard when startup finishes.');
  const progress = syncProgress(report) || empty(stale(report)
    ? t('采样已过期，请刷新。','Stale sample. Refresh to check again.')
    : t('等待同步进度','Waiting for sync progress'));
  return `<section class="panel" id="sync-progress">${progress}</section>` +
    section(t('节点启动','Node startup'),info + note(hint));
}

// Only mount the full dashboard after the authenticated overview switches
// to the normal API. Bootstrapping needs no history, job or mempool requests.
export function overview(root) {
  let dashboard;
  function update(force) {
    if (S.overview.bootstrap === true) {
      dashboard?.dispose();
      dashboard = null;
      root.innerHTML = startupOverview(S.overview);
      return;
    }
    if (!dashboard) dashboard = nodeOverview(root);
    return force ? dashboard.refresh() : dashboard.tick();
  }
  return {
    refresh:() => update(true), tick:() => update(false), dispose:() => dashboard?.dispose(),
    expire:() => { if (dashboard) dashboard.expire(); else if (S.overview?.bootstrap) update(false); },
  };
}

function nodeOverview(root) {
  let hours = 6, history = { samples:[], bucket_seconds:5 }, nextHistory = 0, nextJobs = 0;
  let generation = 0, backup, storage, lastCouncil;
  root.innerHTML = `<section class="panel stats"></section>
    <section class="panel" id="sync-progress" hidden></section>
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
    const progress = $('#sync-progress',root);
    progress.innerHTML = syncProgress(S.overview);
    progress.hidden = !progress.innerHTML;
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
