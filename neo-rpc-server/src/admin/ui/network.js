// The devnet supervisor owns the processes. The browser only names one of
// its validator IDs and the last observed generation, never a path or PID.
import { $, S, badge, change, copy, dialog, esc, explorerLink, fmt, icon, note, on, pairs, section, stale, t, table, toast, when } from './base.js';
import { initialSyncHint, roundProgress, splitVotes } from './consensus.js';

const ops = {
  start:t('启动','Start'), stop:t('停止','Stop'), restart:t('重启','Restart'),
  start_all:t('全部启动','Start all'), stop_all:t('全部停止','Stop all'),
};
const unknown = t('未知','Unknown');
function fresh(n,d) {
  return n.running && !d.busy && !stale(d) && n.sample_status === 'fresh';
}
// A stalled member can have a fresh actor despite failing readiness. Keep
// the actor's inclusive 0..=5000 ms clock independent of network freshness.
function remaining(n,d,age,now) {
  if (!fresh(n,d) || !Number.isSafeInteger(n.height) || n.height < 0 || n.height >= 0xffffffff ||
      !Number.isSafeInteger(age) || age < 0 || !Number.isFinite(d.requestStartedAt) ||
      d.requestStartedAt < 0 || d.requestStartedAt > now) return 0;
  return Math.max(0,5001-age-(now-d.requestStartedAt));
}
function roundRemaining(n,d,now = performance.now()) {
  return n.consensus?.height === n.height+1 ? remaining(n,d,n.consensus.sample_age_ms,now) : 0;
}
function syncRemaining(n,d,now = performance.now()) {
  if (!n.initial_sync || n.consensus != null || n.dbft_running !== true || n.validating !== false ||
      n.healthy !== false || n.quorum_eligible !== false || n.header_lag !== 0 || n.headers !== n.height) return 0;
  return remaining(n,d,n.initial_sync.sample_age_ms,now);
}
function health(n,d) {
  if (!fresh(n,d) || n.healthy == null) return unknown;
  return n.healthy ? badge(t('正常','Healthy'),'ok') : badge(t('未就绪','Not ready'),'warn');
}
function state(n,d) {
  if (stale(d) || d.busy) return badge(unknown);
  if (!n.running) return n.failed ? badge(t('已退出','Exited'),'err') : badge(t('已停止','Stopped'));
  if (n.sample_status === 'stale') return badge(t('数据过期','Stale'),'warn');
  if (n.sample_status === 'fatal_error') return badge(t('运行错误','Fatal error'),'err');
  if (n.sample_status === 'draining' || n.sample_status === 'shutting_down') return badge(t('停止中','Stopping'));
  if (syncRemaining(n,d) && initialSyncHint(n.initial_sync)) return badge(t('等待连接','Waiting for peers'),'warn');
  if (n.validating) return badge(t('共识中','Validating'),'ok');
  return n.height == null ? badge(t('等待采样','No sample'),'info') : badge(t('等待共识','Waiting'),'warn');
}

function networkHint(d) {
  if (d.busy && stale(d)) return t('上次采样时网络正在调整。请刷新状态，确认结果后再重试。','A change was in progress at the last sample. Refresh and check the result before retrying.');
  if (stale(d)) return t('采样已过期，请刷新网络状态。','Refresh the network to get a current sample.');
  if (d.busy) return t('正在调整网络，请等待下次采样。','Network changes in progress. Wait for the next sample.');
  if (d.ready) return '';
  if (d.consistent === false) return t('同高度区块哈希不一致。请核对网络魔数和各节点日志。','Block hashes differ at the same height. Check the network magic and validator logs.');
  if (d.running < d.quorum) return t(
    `至少需要 ${d.quorum} 个验证人参与共识。请再启动至少 ${d.quorum-d.running} 个节点。`,
    `Consensus needs ${d.quorum} validators. Start at least ${d.quorum-d.running} more.`);
  const changing = d.nodes.find(n => roundRemaining(n,d) > 0 && splitVotes(n.consensus));
  if (changing) return t(
    `node-${changing.id} 正在请求换视图，本高度已有提交记录。请打开详情核对票数，检查原验证人的连接。`,
    `node-${changing.id} requested a view change while commits exist. Check votes in Details and reconnect the original validators.`);
  if (d.validating < d.quorum) return t('共识节点未达门槛，请在详情中核对连接数与同步进度。','Too few active validators. Check peer counts and sync progress in Details.');
  if (d.quorum_eligible < d.quorum) return t('暂时无法确认达到签名门槛，请核对各节点的连接数和最新区块时间。','Quorum is uncertain. Check each validator’s peer count and latest block time.');
  return t('尚未确认新块。若持续等待，请核对最新区块时间和共识日志。','Awaiting a new block. If this persists, check block times and consensus logs.');
}

function memberHint(n,d) {
  if (stale(d) || d.busy) return networkHint(d);
  if (!n.running) return n.failed ? t('进程已退出，请先检查节点日志。','The process exited. Check the node log first.') : '';
  if (n.sample_status === 'fatal_error') return t('节点报告严重错误，请查看日志。','The node reported a fatal error. Check its log.');
  if (n.sample_status === 'draining' || n.sample_status === 'shutting_down') return t('正在停止服务，请等待进程退出。','The service is stopping. Wait for the process to exit.');
  if (n.sample_status !== 'fresh') return t('尚无有效的健康数据。若持续缺失，请检查健康接口和节点日志。','No current health sample. If this persists, check the health endpoint and node log.');
  if (d.consistent === false) return networkHint(d);
  if (n.dbft_running === false) return t('dBFT 未运行，请检查共识启动日志。','dBFT is not running. Check the consensus startup log.');
  const wait = syncRemaining(n,d) && initialSyncHint(n.initial_sync);
  if (wait) return wait;
  if (d.running < d.quorum) return networkHint(d);
  if (d.nodes.length > 1 && n.peers === 0) return t('当前无对等连接，请核对其他节点是否运行及 P2P 端口。','No connected peers. Check the other processes and P2P ports.');
  if (n.validating && !n.quorum_eligible) return t('停机评估暂未计入此节点，请核对连接数和最新区块时间。','Excluded from the quorum estimate. Check the peer count and latest block time.');
  if (n.header_lag > 0 && !n.validating) return t('区块头领先账本，请观察差值是否缩小。','Headers are ahead of the ledger. Check whether the gap narrows.');
  if (!n.hash && n.height != null) return t('尚未取得共同高度的区块哈希，请检查本地 RPC。','The common-height hash is unavailable. Check the local RPC endpoint.');
  return networkHint(d);
}

function diagnostics(n,d) {
  const current = fresh(n,d);
  const known = v => Number.isSafeInteger(v) && v >= 0;
  const number = value => current && known(value) ? fmt(value) : unknown;
  const {verified,unverified,capacity} = n.mempool ?? {};
  const total = known(verified) && known(unverified) ? verified+unverified : null;
  const gap = n.height != null && d.height != null ? d.height-n.height : null;
  const full = current && known(capacity) && capacity > 0 && total >= capacity;
  const hint = memberHint(n,d) || (full ? t('交易池已满，请核对出块进度和待复验数量。','The mempool is full. Check block progress and the recheck count.') : '');
  const progress = roundRemaining(n,d) > 0 ? roundProgress(n.consensus,n.height+1) : '';
  return (hint && !(progress && splitVotes(n.consensus)) ? note(hint) : '') + progress + pairs([
    [t('状态','State'),state(n,d) + ' · ' + esc(when(d.updated_at_unix,true))],
    [t('停机评估计入门槛','Counts toward quorum'),current ? n.quorum_eligible ? t('是','Yes') : t('否','No') : unknown],
    [t('区块 / 区块头','Block / header'),number(n.height)+' / '+number(n.headers)],
    [t('落后最高节点','Behind highest node'),number(gap)],
    [t('区块头领先','Header gap'),number(n.header_lag)],
    [t('交易池 / 容量','Mempool / capacity'),number(total)+' / '+number(capacity)],
    [t('已验证 / 待复验','Verified / awaiting recheck'),number(verified)+' / '+number(unverified)],
    [t('连接数','Connected peers'),number(n.peers)],
    [t('最近出块','Latest block'),current && n.time_ms != null ? esc(when(n.time_ms/1000)) : unknown],
    [t('健康状态','Health status'),health(n,d)],
    [t('共同高度','Common height')+' '+number(d.common_height),current && n.hash ? copy(n.hash) : unknown],
  ]);
}

export function networkBadge(data) {
  if (stale(data)) return badge(t('数据过期','Stale'),'err','warn');
  if (data.busy) return badge(t('操作中','Updating'),'info');
  if (!data.running) return badge(t('已停止','Stopped'));
  if (data.consistent === false) return badge(t('哈希不一致','Hash mismatch'),'err','warn');
  if (data.ready) return badge(t('正常出块','Producing blocks'),'ok','check');
  if (data.quorum_eligible < data.quorum) return badge(t('等待共识','Waiting for quorum'),'warn');
  return badge(t('等待出块','Awaiting block'),'warn');
}

export function network(root) {
  root.className = 'network';
  let data, timer, busy = false;
  function dispose() { clearTimeout(timer); }
  const command = (op,id = '',disabled=false) =>
    `<button data-control="${op}" data-id="${id}" class="${op.startsWith('stop')?'halt':''}"
       ${disabled || busy || data.busy || stale(data) ? 'disabled':''}>${id ? '' : icon(op==='stop_all'?'stop':'play')}${ops[op]}</button>`;
  function draw() {
    dispose();
    const d = data = S.overview;
    const now = performance.now();
    const lifetimes = d.nodes.map(n=>roundRemaining(n,d,now) || syncRemaining(n,d,now)).filter(ms=>ms>0);
    if (lifetimes.length) timer = setTimeout(()=>{
      if (root.isConnected) draw();
    },Math.ceil(Math.min(...lifetimes)));
    const count = d.nodes.length;
    const hint = networkHint(d);
    const sampled = !stale(d) && !d.busy;
    const stats = [
      ['roles',t('区块高度','Block height'),sampled ? fmt(d.height) : unknown],
      ['pool',t('运行节点','Running'),(sampled ? d.running : unknown)+' / '+count],
      ['keys',t('共识签名门槛','Quorum'),d.quorum+' / '+count],
      ['clock',t('出块间隔','Block interval'),(d.block_time_ms/1000).toLocaleString(undefined,{minimumFractionDigits:1,maximumFractionDigits:3})+' s'],
    ];
    const controls = `<div class="actions">${command('start_all','',d.running === count)}${command('stop_all','',!d.running)}</div>`;
    const comparison = d.consistent == null || !sampled ? '' : d.consistent ?
      badge(t('同高度哈希一致','Common block matches'),'ok','check') :
      badge(t('同高度哈希不一致','Block hashes differ'),'err','warn');
    const list = table([t('节点','Node'),t('状态','Status'),t('高度','Height'),t('连接','Peers'),'P2P','RPC',
      t('健康检查','Health'),t('操作','Actions')], d.nodes.map(n =>
      `<tr><td>node-${n.id}</td><td>${state(n,d)}</td><td>${sampled ? fmt(n.height) : '—'}</td><td>${sampled ? fmt(n.peers) : '—'}</td>
      <td>${n.p2p}</td><td>${n.rpc}</td><td>${health(n,d)}</td>
      <td><div class="member-actions"><button data-member="${n.id}">${t('详情','Details')}</button>
      ${n.running ? command('restart',n.id) + command('stop',n.id) : command('start',n.id)}</div></td></tr>`));
    const info = pairs([
      [t('网络魔数','Network magic'),'0x'+d.magic.toString(16).toUpperCase().padStart(8,'0')+' ('+fmt(d.magic)+')'],
      [t('网络类型','Network type'),t('私有网络','Private network') + ' · dBFT' + (sampled ? ' · ' + t(`${d.validating} 个节点正在验证，${d.quorum_eligible} 个计入停机评估`,`${d.validating} validating, ${d.quorum_eligible} count toward quorum`) : '')],
      ...(hint ? [[t('出块提示','Block production'),esc(hint)]] : []),
      [t('共同高度','Common height')+' '+(sampled ? fmt(d.common_height) : '—'),sampled && d.common_hash ? copy(d.common_hash)+explorerLink(d.common_hash,d) : '—'],
      ...(d.explorer_port ? [[t('本机浏览器','Local explorer'),copy('http://127.0.0.1:'+d.explorer_port+'/')]] : []),
    ]);
    const scrolled = $('.scroll',root)?.scrollLeft || 0;
    const focus = document.activeElement?.dataset;
    root.innerHTML = `<section class="stats panel">${stats.map(([key,label,value]) =>
      `<div class="stat"><div>${icon(key)}${label}</div><strong>${value}</strong></div>`).join('')}</section>` +
      section(t('验证节点','Validators'),list,comparison+controls) +
      section(t('网络信息','Network information'),info);
    $('.scroll',root).scrollLeft = scrolled;
    const details = $('#modal [data-diagnostics]');
    if (details) {
      const member = d.nodes.find(n=>n.id===Number(details.dataset.diagnostics));
      if (member) details.innerHTML = diagnostics(member,d);
    }
    if (focus?.control || focus?.member) {
      Array.from(root.querySelectorAll('button')).find(el => el.dataset.control === focus.control &&
        el.dataset.id === focus.id && el.dataset.member === focus.member)?.focus({preventScroll:true});
    }
  }
  on(root,'click','[data-member]',button=>{
    const d = S.overview;
    const n = d.nodes.find(row=>row.id===Number(button.dataset.member));
    return dialog('node-'+n.id,`<div data-diagnostics="${n.id}">${diagnostics(n,d)}</div>` + pairs([
      [t('公钥','Public key'),copy(n.public_key)],
      ['P2P',copy('127.0.0.1:'+n.p2p)],['RPC',copy('http://127.0.0.1:'+n.rpc)],
      [t('健康检查','Health'),copy('http://127.0.0.1:'+n.health+'/healthz')],
      [t('日志文件','Log file'),`<code>chain/node-${n.id}/node.log</code>`],
    ]));
  });
  on(root,'click','[data-control]', async button=>{
    const action = button.dataset.control, id = Number(button.dataset.id) || null;
    const d = data;
    if (stale(d)) return toast(networkHint(d),true);
    const estimate = report => action === 'stop_all' ? 0 : report.nodes.filter(n=>n.id!==id && n.quorum_eligible).length;
    const remaining = estimate(d);
    const stopping = ['stop','stop_all','restart'].includes(action);
    const impact = stopping && remaining < d.quorum;
    // A new block alone is expected while the operator reviews a command.
    // Reconfirm a different process generation or a changed quorum estimate.
    const stillCurrent = () => {
      const live = S.overview;
      return root.isConnected && !stale(live) && !live.busy && live.magic === d.magic &&
        live.revision === d.revision && live.running === d.running && live.quorum === d.quorum &&
        (!stopping || (live.validating === d.validating && estimate(live) === remaining));
    };
    const title = ops[action] + (id ? ' node-'+id : '');
    if (busy) return;
    busy = true;
    try {
      const confirm = pairs([[t('网络魔数','Network magic'),String(d.magic)],
        [t('共识节点','Active validators'),d.validating+' / '+d.nodes.length],
        ...(stopping ? [[t('停机后预计可用 / 签名门槛','Estimated remaining / quorum'),remaining+' / '+d.quorum]] : [])]) +
        note(t('将保留账本、验证钱包和恢复日志。','Ledger, validator wallets and recovery data are retained.')) +
        (impact ? `<label class="consent"><input type="checkbox" required>
        ${t('确认可能低于共识门槛，导致测试网暂停出块。','I understand the network may fall below quorum and stop producing blocks.')}</label>` : '');
      const report = await change('/network/control',{action,id,revision:d.revision,confirm_halt:impact},
        {title,confirm,stillCurrent,label:ops[action],danger:impact || action.startsWith('stop')});
      toast(action.startsWith('stop') ? t('已停止','Stopped') :
        t('进程已启动，请等待节点就绪并核对出块进度。','Startup in progress. Wait for readiness and check block progress.'));
      if (root.isConnected && report.revision >= S.overview.revision) {
        window.dispatchEvent(new CustomEvent('networkchange',{detail:report}));
      }
    } catch (error) {
      if (error?.message === 'this operation may halt consensus. Confirm the quorum impact') {
        return toast(t('未执行操作。最新采样无法确认剩余节点达到签名门槛，请刷新后核对节点状态。',
          'No change was made. The latest sample could not confirm a remaining quorum. Refresh and check the validators.'),true);
      }
      if (error?.message !== 'outcome unknown. Refresh the network') throw error;
      toast(t('操作可能仍在进行。请刷新网络状态，确认结果后再重试。','The operation may still be running. Refresh the network and check the result before retrying.'),true);
    } finally {
      busy = false;
      if (root.isConnected) draw();
    }
  });
  return { refresh:draw, tick:draw, expire:draw, dispose };
}
