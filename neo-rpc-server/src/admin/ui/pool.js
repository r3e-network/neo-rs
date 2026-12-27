import {
  $, S, api, badge, change, copy, empty, esc, explorerLink, fmt, gas, icon, iconBtn, input,
  note, on, pairs, select, short, t, table, tabs, toast, when,
} from './base.js';
import { inspectPendingCouncil } from './council.js';
import { lookupHash, outcomeCheck } from './outcome.js';

const filters = {
  all:t('全部','All'), attention:t('需关注','Review'),
  witness_bans:t('见证超时','Witness timeouts'),
  verified:t('已验证','Verified'), unverified:t('待验证','Unverified'),
  held:t('手动暂扣','On hold'), quarantined:t('自动隔离','Quarantined'),
};
const actions = {
  hold:t('暂扣交易','Hold'), release:t('解除暂扣并复验','Release & verify'),
  hold_until_expiry:t('禁止至交易到期','Hold until expiry'),
  recheck:t('重新验证','Recheck'), clear_quarantine:t('解除自动隔离','Clear quarantine'),
  release_witness_ban:t('解除见证隔离','Release witness isolation'),
  extend_witness_ban:t('延长本机隔离至 15 分钟','Extend local isolation to 15 minutes'),
};
const stages = {
  admission:t('入池验证','Admission'), reverification:t('池内复验','Reverification'),
  proposal:t('提案验证','Block proposal'),
};
const digestLabel = t('见证摘要','Witness digest'), stageLabel = t('验证阶段','Stage');
const hitsLabel = t('本机命中次数','Local hits'), expiresLabel = t('隔离截止','Expires');
const releaseHint = t('只解除本机这一次见证隔离，不会重新入池。后续提交仍需正常验证。',
  'Clear only this local isolation. This will not resubmit the transaction. Future submissions still require normal verification.');
const extensionSeconds = 900;
const extensionHint = t('仅在本机隔离这个见证版本，自批准起 15 分钟，重启即清。超时不代表交易无效，解除后仍须正常验证，不能强制通过。',
  'Isolate only this signed version locally for 15 minutes from approval. Restart clears the isolation. A timeout does not mean the transaction is invalid. Release cannot bypass verification.');
const extended = item => item.expires_at_ms - item.created_at_ms > 60_000;
const witnessExpiry = item => when(item.expires_at_ms / 1000) +
  (extended(item) ? ' ' + badge(t('已人工延长','Manually extended'),'warn') : '');
const status = tx => badge(filters[tx.status],tx.status === 'verified' ? 'ok' :
  tx.status === 'held' ? 'err' : 'warn',tx.status === 'verified' ? '' : 'warn');
const fee = t('网络费 (GAS)','Network fee (GAS)'), hashLabel = t('交易哈希','Transaction hash');
const sender = t('发送方','Sender'), expiry = t('有效高度','Valid until');
const view = t('查看','View');

export function queueTable(items, selected = undefined) {
  const summary = selected === undefined;
  const columns = [hashLabel,sender,fee,expiry,t('状态','Status')];
  if (summary) columns.push(t('操作','Action'));
  return table(columns,items.map(tx => {
    const hash = esc(tx.hash);
    const button = summary ? `data-go="pool" data-arg="${hash}"` : `data-tx="${hash}"`;
    return `<tr class="${tx.hash === selected ? 'selected' : ''}" ${summary ? '' : `data-tx="${hash}"`}>
      <td><button type="button" class="plain hash" title="${hash}" ${button}>${short(tx.hash,summary ? 20 : 14)}</button></td>
      <td><code title="${esc(tx.address)}">${short(tx.sender,summary ? 18 : 11)}</code></td>
      <td>${gas(tx.network_fee)}</td><td>${fmt(tx.valid_until_block)}</td>
      <td>${status(tx)} ${tx.council_candidate === true && tx.status === 'verified' ? badge(t('委员会待核','Council review'),'info') : ''}</td>
      ${summary ? `<td><button class="text" ${button}>${view}</button></td>` : ''}</tr>`;
  }), t('没有符合条件的交易','No matching transactions'));
}

function witnessTable(items, selected) {
  return table([hashLabel,digestLabel,stageLabel,hitsLabel,expiresLabel],items.map(item => {
    const id = esc(item.id);
    return `<tr class="${item.id === selected ? 'selected' : ''}" data-ban="${id}">
      <td><button type="button" class="plain hash" title="${esc(item.tx_hash)}" data-ban="${id}">${short(item.tx_hash,14)}</button></td>
      <td><code title="${esc(item.witness_digest)}">${short(item.witness_digest,11)}</code></td>
      <td>${stages[item.stage]}</td><td>${fmt(item.hits)}</td><td>${witnessExpiry(item)}</td></tr>`;
  }), t('没有符合条件的见证隔离记录','No matching witness isolations'));
}

function flags(tx) {
  const descriptions = {
    expired:t('有效高度已过，请核对本地高度。','Expired at the current height. Check local sync.'),
    expiring:t('即将过期，剩余有效高度不超过 2 个区块。','Expiring within two blocks.'),
    unverified:t('仍需正常验证。请检查节点同步状态和交易见证。','Verification pending. Check sync and witnesses.'),
    large_script:t('脚本至少 32 KiB，请核对调用内容和系统费。','Script is at least 32 KiB. Review calls and system fees.'),
    sender_cluster:t('该发送方有至少 8 笔在池交易，请检查发送频率。','At least 8 transactions from this sender. Review activity.'),
    witness_count:t('签名人与见证数量不同，请核对签名。','Signer and witness counts differ. Check signatures.'),
  };
  const warnings = tx.flags.map(flag => descriptions[flag]).filter(Boolean);
  for (const [kind,issue] of [['quarantined',tx.quarantine],['held',tx.hold]]) {
    if (!issue) continue;
    const until = issue.expires_at_block == null ? when(issue.expires_at_ms/1000) :
      t('至高度 ','Until block ') + fmt(issue.expires_at_block);
    warnings.unshift(`${filters[kind]} · ${until} · ${issue.reason}`);
  }
  return warnings.length ? `<aside class="notice warn">${icon('warn')}<div>${warnings.map(w =>
    `<p>${esc(w)}</p>`).join('')}</div></aside>` : note(t('当前规则未标记异常。','No local flags.'),'ok');
}

const checks = {
  expiry:expiry,witnesses:t('见证','Witnesses'),fees:t('费用','Fees'),sender_activity:t('发送频率','Activity'),
  script:t('脚本','Script'),local_policy:t('本地策略','Local policy'),sync:t('同步','Sync'),
  peers:t('对等节点','Peers'),consensus:t('共识','Consensus'),
};
// Models select priorities only. Explanations come from the console, never
// from a provider's prose about transaction validity or confirmation.
const guidance = {
  expiry:t('对照当前高度和有效高度，核对还剩多少块。','Compare the current height with the validity limit.'),
  witnesses:t('展开验证信息，核对签名人、作用域和见证数量。','Check signer scopes and witness counts under Verification.'),
  fees:t('按当前节点策略复核网络费，再用试运行核对系统费预算。','Check the network fee against policy and simulate to review the system fee.'),
  sender_activity:t('按发送方筛选，确认是否有重复提交或集中发送。','Filter by sender to check for repeated submissions or bursts.'),
  script:t('核对脚本摘要和调用目标。可试运行时，检查返回状态和消耗。','Check the script digest and target. Inspect the simulation result when available.'),
  local_policy:t('核对本机暂扣和自动隔离的原因、期限，分别判断是否仍适用。','Review the reason and expiry of any local hold or automatic quarantine separately.'),
  sync:t('在概览中比较区块高度与区块头高度，查看同步进度。','Compare block and header heights in Overview and check sync progress.'),
  peers:t('在对等节点页核对连接数和各节点报告的高度。','Check the connection count and reported heights in Peers.'),
  consensus:t('查看最近出块时间和验证人状态，再判断是否存在出块延迟。','Check the latest block time and validator status before diagnosing a stall.'),
};

function priorities(result, item) {
  const items = result.advice.checks.filter(key => Object.hasOwn(guidance,key));
  const sampled = result.sampled_at_ms ? when(result.sampled_at_ms/1000,true) : '';
  const warning = result.observations_changed
    ? note(t('分析期间观测数据有变化，请重新核对交易。','Measurements changed during review. Recheck the transaction.'),'warn') : '';
  const local = (item.hold || item.quarantine) ? note(guidance.local_policy,'warn') : '';
  return local + `<div class="priorities"><strong>${t('AI 建议核对顺序','AI review priorities')}</strong>
    <small>${esc(sampled)}</small><ol>${items.map(key => `<li><b>${esc(checks[key])}</b> ${esc(guidance[key])}</li>`).join('')}</ol>
    <small>${t('模型只选择检查项。以上说明由本机提供。','The model ranks checks. Explanations come from this node.')}</small></div>` + warning;
}
function evidence(tx) {
  const tr = tx.transfer;
  return `<details><summary>${t('验证信息、签名人与脚本','Verification, signers & script')}</summary>` +
    pairs([
      [t('检查时区块高度','Height at review'),fmt(tx.height)],
      [t('同发送方在池数','From this sender'),fmt(tx.sender_count)],
      ['Nonce',fmt(tx.nonce)],
      [t('签名人','Signers'),tx.signers.map(s => `<div>${copy(s.address)} · ${esc(s.scope)}</div>`).join('')],
      [t('见证数量','Witness count'),fmt(tx.signals.witnesses)],
      [t('属性','Attributes'),esc(tx.attributes.join(', ') || '—')],
      [t('每字节费用','Fee / byte'),esc(tx.fee_per_byte) + ' datoshi'],
      [t('脚本大小','Script size'),fmt(tx.script_size) + ' B'],
      ['SHA-256',copy(tx.script_sha256)],
      [t('脚本前 96 字节','First 96 bytes'),copy(tx.script_preview)],
    ]) + (tr ? `<h3>${t('转账调用预览','Transfer call preview')}</h3>` +
      pairs([['Contract',copy(tr.contract)],['From',copy(tr.from)],['To',copy(tr.to)],
        [t('原始数量','Raw amount'),esc(tr.raw_amount)]]) +
      note(t('按脚本格式识别，实际执行结果以链上记录为准。','Parsed from the script. Verify execution against chain records.')) : '') + '</details>';
}

function reviewForm(tx, record) {
  // A timeout record has no transaction body to hold or resubmit.
  const main = !tx ? 'release_witness_ban' : tx.hold ? 'release' :
    tx.quarantine ? 'clear_quarantine' : tx.verified ? null : 'recheck';
  const allowHold = tx && !tx.hold;
  return `<form id="review" autocomplete="off">
    <h3>${t('本地处置','Local action')}</h3>
    <div id="review-update" role="status" hidden></div>
    <label class="field">${t('处置原因','Reason')}${input('reason','',`required maxlength="256" placeholder="${t('必填，最多 256 字节，请勿填写密钥','Required, up to 256 bytes. Omit secrets.')}"`)}</label>
    ${!allowHold ? '' : `<label class="number">${t('暂扣时长','Hold time')}
      ${select('seconds',[[30,t('30 秒','30 s')],[60,t('1 分钟','1 min')],[300,t('5 分钟','5 min')],[900,t('15 分钟','15 min')],['expiry',t('至交易到期','Until expiry')]],300)}</label>`}
    <fieldset class="actions">${main ? `<button class="primary" type="submit" value="${main}">${actions[main]}</button>` : ''}
      ${record && !extended(record) ? `<button class="danger" type="submit" value="extend_witness_ban">${actions.extend_witness_ban}</button>` : ''}
      ${!allowHold ? '' : `<button class="danger" type="submit" value="hold">${actions.hold}</button>`}</fieldset>
    <small>${record ? t('每条记录只能延长一次，重启即清。解除隔离不会重新提交交易。',
      'Each isolation can be extended once. Restart clears it. Release does not resubmit the transaction.') :
      t('只影响本节点。重启会清除暂扣，到期后不自动重提。','Local only. Restart clears holds. Expired holds are not resubmitted.')}</small>
  </form>`;
}

function witnessIdentity(item) {
  return [[hashLabel,copy(item.tx_hash)],[digestLabel,copy(item.witness_digest)],
    [t('隔离编号','Isolation ID'),esc(item.id)],[stageLabel,stages[item.stage]]];
}

function witnessInspector(item) {
  return `<header><h2 tabindex="-1">${filters.witness_bans}</h2>${iconBtn('close',t('关闭','Close'),'data-dismiss')}</header>
    ${pairs([...witnessIdentity(item),[t('开始时间','Started'),when(item.created_at_ms / 1000)],
      [expiresLabel,witnessExpiry(item)],[hitsLabel,`<span id="ban-hits">${fmt(item.hits)}</span>`]])}
    ${note(t('本机验证超时不代表恶意。仅拦截相同交易的相同见证版本，同哈希的其他签名仍可正常验证。',
      'A local timeout does not establish malicious intent. Only this signed version is isolated. Other signatures for the same hash can still be verified.'))}
    ${reviewForm(null,item)}`;
}

function renewedWitness(record, next) {
  if (!next || typeof next.id !== 'string' || !/^\d+$/.test(next.id) || next.id === record.id ||
      ['tx_hash','witness_digest','stage','created_at_ms'].some(key => next[key] !== record[key]) ||
      !Number.isSafeInteger(next.hits) || next.hits < record.hits ||
      !Number.isSafeInteger(next.expires_at_ms)) return false;
  // The server starts the new lease at approval, while the old lease is live.
  const approved = next.expires_at_ms - extensionSeconds * 1000;
  return approved >= record.created_at_ms && approved < record.expires_at_ms;
}

function simulation(report) {
  const result = report.simulation;
  const halt = result.vmstate === 'HALT';
  const timedOut = result.timed_out === true;
  const capped = result.rpc_gas_capped && !halt && !timedOut;
  const warning = t('结果取自本地快照。签名有效性和上链结果需另行核实。','Local snapshot only. Verify signatures and inclusion separately.');
  return pairs([
    [t('VM 试运行','VM simulation'),timedOut
      ? badge(t('本机超时，结果未定','Local timeout, inconclusive'),'warn')
      : badge(result.vmstate,halt ? 'ok' : capped ? 'warn' : 'err')],
    [t('快照高度','Snapshot height'),fmt(report.height)],
    [t('执行消耗','Consumed'),gas(result.gasconsumed) + ' GAS'],
    [t('本地计算上限','Local work limit'),gas(report.work_limit) + ' GAS · ' + fmt(report.timeout_ms) + ' ms'],
  ]) + (timedOut ? note(t('试运行未能在本机时限内完成。请稍后重试，不要据此拒绝交易。',
    'The local run reached its deadline. Retry later. Do not reject the transaction on this result alone.'),'warn')
    : result.exception ? note(result.exception,'warn') : '') +
    (capped ? note(t('本地计算上限低于签名预算，失败可能与此有关。','The local work cap is lower than the signed budget and may explain the failure.'),'warn') : '') +
    note(warning);
}

const disabledByPolicy = () => S.overview?.capabilities?.vm_simulation === false;

function canInspectCouncil(tx) {
  return !disabledByPolicy() && tx?.status === 'verified' && tx.council_candidate === true && tx.review_revision &&
    !tx.hold && !tx.quarantine && !tx.flags.includes('expired');
}

function inspector(tx, model) {
  const restricted = disabledByPolicy() || tx.hold || tx.quarantine || tx.flags.includes('expired');
  return `<header><h2 tabindex="-1">${t('交易详情','Transaction details')}</h2>${iconBtn('close',t('关闭','Close'),'data-dismiss')}</header>
    <span id="review-status">${status(tx)}</span><p>${hashLabel}</p><div class="hash-box">${copy(tx.hash)}</div><div id="inspection-outcome">${outcomeCheck(tx.hash)}</div>${explorerLink(tx.hash)}
    ${pairs([[sender,copy(tx.address)],
      [t('系统费用 (GAS)','System fee (GAS)'),gas(tx.system_fee)],[fee,gas(tx.network_fee)],
      [t('交易大小','Size'),fmt(tx.size) + ' B'],[expiry,fmt(tx.valid_until_block)]])}
    ${flags(tx)}${evidence(tx)}
    <fieldset id="analysis">
    ${canInspectCouncil(tx) ? `<button class="wide" type="button" id="inspect-council">${t('解析委员会交易','Inspect Council transaction')}</button>` : ''}
    <button class="wide" id="simulate" ${restricted ? 'disabled' : ''}>${t('本地试运行','Simulate locally')}</button>
    <div id="trial" aria-live="polite"><small>${disabledByPolicy() ?
      t('节点已禁用本地试运行。请核对 RPC 的 max_gas_invoke 配置。','Local simulation is disabled. Check the RPC max_gas_invoke setting.') : restricted ?
      t('暂扣、隔离和过期交易不能试运行。','Held, quarantined or expired entries cannot be simulated.') :
      t('在当前快照执行，不写入账本，不广播。','Run on a snapshot without ledger changes or broadcast.')}</small></div>
    <button class="wide" id="advise" ${model ? '' : 'disabled'}>${icon('assistant')}${t('请求 AI 分析','Request AI review')}</button>
    <div id="advice" aria-live="polite"></div>
    ${model ? '' : `<small>${t('需配置模型并在访问安全中允许分析。','Configure a model and allow analysis in Access security.')}</small>`}
    </fieldset>${reviewForm(tx)}`;
}

function pagination(data) {
  const pages = Math.ceil(data.filtered/data.limit), page = Math.floor(data.offset/data.limit);
  const start = Math.max(0,Math.min(page-2,pages-5));
  const link = (n,label) => `<button data-index="${n}" aria-pressed="${n === page}" ${n < 0 || n >= pages ? 'disabled' : ''}>${label}</button>`;
  return `<div class="pagination"><span>${t('共 ','Total ')}${fmt(data.filtered)}${t(' 条','')}</span>
    <div class="actions">${link(page-1,'‹')}${Array.from({length:Math.min(pages,5)},(_,i) => link(start+i,start+i+1)).join('')}${link(page+1,'›')}</div></div>`;
}

function workerInfo(sample, trial = false) {
  if (!sample) return [];
  const {capacity, in_flight, overdue, oldest_overdue_ms, deferred_total} = sample;
  if (![capacity,in_flight,overdue,oldest_overdue_ms,deferred_total].every(n => Number.isSafeInteger(n) && n >= 0)
    || overdue > in_flight || in_flight > capacity) return [];
  if (trial && !capacity && !deferred_total) return [];
  const used = trial ? t('本进程应用模拟线程占用 ','Process simulation workers in use ')
    : t('本进程见证线程占用 ','Process witness workers in use ');
  const none = trial ? t('本进程暂无应用模拟线程','No simulation workers in this process')
    : t('本进程暂无见证线程','No witness workers in this process');
  const info = [capacity ? used + fmt(in_flight) + ' / ' + fmt(capacity) : none];
  if (overdue) {
    const delay = oldest_overdue_ms ? fmt(oldest_overdue_ms) : '<1';
    info.push(t('超期未完成 ','Overdue ') + fmt(overdue) + t('（最长 ',' (longest delay ') + delay + t(' ms）',' ms)'));
  }
  if (deferred_total) {
    const label = trial ? t('累计暂缓模拟 ','Simulations deferred since start ')
      : t('累计暂缓验证 ','Checks deferred since start ');
    info.push(label + fmt(deferred_total) + t(' 次',''));
  }
  return info;
}

function blockVmNotice(sample) {
  if (!sample) return '';
  const {tracked,oldest_ms,oldest_block,oldest_txid,slow_total,untracked_total} = sample;
  if (![tracked,oldest_ms,oldest_block,slow_total,untracked_total].every(n => Number.isSafeInteger(n) && n >= 0)
    || !tracked || oldest_ms < 30_000 || oldest_block > 0xffffffff ||
    typeof oldest_txid !== 'string' || !/^0x[0-9a-f]{64}$/.test(oldest_txid)) return '';
  const height = fmt(oldest_block), seconds = fmt(Math.floor(oldest_ms / 1000));
  const title = t(`区块应用 VM · 高度 ${height} · 最长已运行 ${seconds} 秒`,
    `Block application VM · Height ${height} · Longest running ${seconds} s`);
  const stats = [t('观测中 ','Tracking ') + fmt(tracked)];
  if (slow_total) stats.push(t(`已结束的慢执行（≥30 秒）累计 ${fmt(slow_total)} 次`,
    `Completed runs of ≥30 s (${fmt(slow_total)})`));
  if (untracked_total) stats.push(t(`观测容量不足累计漏记 ${fmt(untracked_total)} 次`,
    `Runs missed at capacity (${fmt(untracked_total)})`));
  const hint = t('请核对本机区块进度和日志。统计含常规执行、推测、重算和重放，不含预检、见证验证、模拟或跳过 VM 的原生调用。未确认交易隔离单独处理。此观测不能证明交易已确认或拒绝。请勿据此跳过区块、拉黑交易、重签或重启。',
    'Check local block progress and logs. Runs may be regular, speculative, recomputed or replayed. This excludes preflight, witness checks, simulations and native calls that bypass the VM. Pending transaction isolation is separate. This observation cannot establish confirmation or rejection. Do not skip a block, blacklist a transaction, sign again or restart on this basis.');
  return `<div><strong>${esc(title)}</strong><p>${hashLabel} <code>${esc(oldest_txid)}</code></p>
    <p>${esc(stats.join(' · '))}</p><p>${esc(hint)}</p></div>`;
}

export function pool(root,arg) {
  let filter = 'all', query = '', offset = 0, tx = null, selected = arg || '', data;
  let stage = '', ban = null, banDeadline, banTimer, sampledFrom;
  let listRequest = 0, detailRequest = 0, typing, changed = false, pendingReview;
  let vmTimer, vmExpiredThrough = 0;
  const limit = 15;
  let lookup = '', lookupRevision;
  const searchHint = t('交易哈希查结果，或按发送方筛选','Check a transaction hash or filter by sender');
  root.innerHTML = `<div id="queue"><form id="query" role="search">${icon('search')}
    <input aria-label="${t('搜索交易','Find transaction')}" type="search" maxlength="66" pattern="[A-Za-z0-9]*"
      placeholder="${searchHint}" autocomplete="off"></form>
    <div id="queue-outcome"></div>
    <section class="panel"><div id="filters"></div>
      <div id="block-vm-info" class="notice warn" role="status" hidden></div>
      <label id="ban-filter" class="field" hidden>${stageLabel}
        ${select('witness_stage',[['',t('全部阶段','All stages')],...Object.entries(stages)],'')}</label>
      <div id="queue-items"></div></section>
    <p class="muted" id="pool-info"></p>
    <p class="muted" id="trial-info" hidden></p></div>
    <button id="drawer-backdrop" type="button" tabindex="-1" aria-hidden="true" data-dismiss hidden></button>
    <aside id="inspection" class="panel" aria-label="${t('交易详情','Transaction details')}" hidden></aside>`;
  const page = root.closest('#page'), panel = $('#inspection',root);
  const vm = $('#block-vm-info',root);
  function clearVm() {
    clearTimeout(vmTimer);
    vm.hidden = true;
    vm.replaceChildren();
  }
  function expireVm() {
    vmExpiredThrough = listRequest;
    clearVm();
  }
  const narrow = matchMedia('(max-width:1220px)');
  function adjustDrawer() {
    const modal = narrow.matches && !panel.hidden;
    for (const el of document.querySelectorAll('#sidebar,.topbar,.page-head,#queue')) el.inert = modal;
    $('#drawer-backdrop',root).hidden = !modal;
    if (modal) {
      panel.setAttribute('role','dialog');
      panel.setAttribute('aria-modal','true');
      if (!panel.contains(document.activeElement)) $('h2,button',panel)?.focus({preventScroll:true});
    } else {
      panel.removeAttribute('role');
      panel.removeAttribute('aria-modal');
    }
  }
  narrow.addEventListener('change',adjustDrawer);
  function draw() {
    if (!data) return;
    $('#page-status',page).innerHTML = badge(fmt(data.counts.total),'ok');
    const controls = $('#filters',root);
    const scroll = controls.firstElementChild?.scrollLeft || 0;
    controls.innerHTML = tabs(Object.entries(filters).map(([id,label]) =>
      [id,id === 'attention' ? label + ' ' + fmt(data.attention) :
        id === 'witness_bans' ? label + ' ' + fmt(data.counts.witness_bans) : label]),filter);
    controls.firstElementChild.scrollLeft = scroll;
    const area = $('#queue-items',root);
    const left = $('.scroll',area)?.scrollLeft || 0;
    area.innerHTML = (filter === 'witness_bans' ? witnessTable(data.items,ban?.id) :
      queueTable(data.items,selected)) + pagination(data);
    $('.scroll',area).scrollLeft = left;
    const c = data.counts;
    $('#pool-info',root).textContent = [
      t('容量 ','Capacity ') + fmt(c.total) + ' / ' + fmt(data.capacity),
      ...['verified','unverified','held','quarantined'].map(id => filters[id] + ' ' + fmt(c[id])),
      t('发送方上限 ','Sender limit ') + (data.sender_limit === null ? t('不限','Unlimited') : fmt(data.sender_limit)),
      t('费率下限 ','Fee floor ') + fmt(data.fee_floor_bps) + ' bps',
      ...workerInfo(data.witness_workers),
      ...(data.witness_timeouts_total > 0
        ? [t('本次启动以来入池见证超时 ', 'Admission witness timeouts since start ') + fmt(data.witness_timeouts_total)]
        : []),
    ].join('   ·   ');
    const trial = $('#trial-info',root);
    trial.textContent = workerInfo(data.trial_workers,true).join('   ·   ');
    trial.hidden = !trial.textContent;
  }
  // A poll may see another operator's decision or a newly confirmed block.
  // Preserve the draft, but never apply it to a different disposition.
  function compareSelection(item, result) {
    if (!item || item !== tx || changed) return;
    if (item.review_revision && item.review_revision === result.watched_revision) return;
    changed = true;
    pendingReview?.abort();
    const label = t('状态已变化','Status changed');
    $('#review-status',panel).innerHTML = badge(label,'warn','warn');
    const update = $('#review-update',panel);
    update.hidden = false;
    update.innerHTML = note(t('交易状态已变化。重新读取后再操作，当前草稿会清空。',
      'The transaction changed. Reload before acting. This clears the draft.'),'warn') +
      `<button type="button" class="text" data-reread>${icon('refresh')}${t('重新读取','Reload transaction')}</button>`;
    $('#review fieldset',panel).disabled = true;
    $('#analysis',panel).disabled = true;
    $('#inspection-outcome',panel).innerHTML = outcomeCheck(item.hash);
    $('#advice',panel).replaceChildren();
    $('#trial',panel).replaceChildren();
  }
  function expireBan(record) {
    if (!record || record !== ban || changed || !root.isConnected) return;
    clearTimeout(banTimer);
    changed = true;
    const update = $('#review-update',panel);
    update.hidden = false;
    update.innerHTML = note(t('该隔离记录已变化或到期。请重新选择当前记录后再操作。',
      'This isolation changed or expired. Select a current record before acting.'),'warn');
    $('#review fieldset',panel).disabled = true;
  }
  function currentBan(record) {
    if (performance.now() >= banDeadline) expireBan(record);
    return root.isConnected && record === ban && !changed;
  }
  function compareBan(record, watched) {
    if (!record || !currentBan(record)) return;
    if (!watched || ['id','tx_hash','witness_digest','stage','created_at_ms','expires_at_ms']
      .some(key => record[key] !== watched[key])) {
      expireBan(record);
      return;
    }
    // Matching retries update the counter without extending the lease or losing a draft.
    $('#ban-hits',panel).textContent = fmt(watched.hits);
  }
  // A full hash also works after the transaction leaves the queue. Only an
  // explicit click reads the ledger. Replacing the button detaches late replies.
  function resetLookup() {
    const check = outcomeCheck(lookup);
    $('#queue-outcome',root).innerHTML = check
      ? `<section class="panel">${copy(lookup)}${check}${explorerLink(lookup)}</section>` : '';
  }
  async function list() {
    const id = ++listRequest;
    const item = tx, record = ban, started = performance.now();
    const params = new URLSearchParams({status:filter,q:query,offset,limit});
    if (filter === 'witness_bans') {
      if (stage) params.set('stage',stage);
      if (record && !changed) params.set('watch_ban',record.id);
    } else if (item && !changed) params.set('watch',item.hash);
    else if (lookup) params.set('watch',lookup);
    let result;
    try { result = await api('/mempool?' + params); }
    catch (error) {
      if (id === listRequest) clearVm();
      throw error;
    }
    if (!root.isConnected || id !== listRequest) return;
    // Retain a live observation for at most two polling intervals, including
    // request time. Redrawing a selection must never revive a previous ID.
    clearVm();
    const remaining = started + 10_000 - performance.now();
    if (id > vmExpiredThrough && remaining > 0) {
      const notice = blockVmNotice(result?.block_vm_activity);
      if (notice) {
        vm.innerHTML = notice;
        vm.hidden = false;
        vmTimer = setTimeout(clearVm,remaining);
      }
    }
    compareBan(record, result.watched_ban);
    if (offset && offset >= result.filtered) { offset = 0; return list(); }
    data = result;
    sampledFrom = started;
    draw();
    // The list follows each hold/release immediately. The overview sample
    // may still predate it. Publish the unfiltered total in both places.
    if (S.page === 'pool') {
      const counter = $('#pool-count');
      counter.hidden = false;
      counter.textContent = fmt(result.counts.total);
    }
    if (lookup && params.get('watch') === lookup) {
      if (lookupRevision !== undefined && lookupRevision !== result.watched_revision) resetLookup();
      lookupRevision = result.watched_revision;
    }
    compareSelection(item, result);
  }
  function dismiss() {
    pendingReview?.abort();
    clearTimeout(banTimer);
    detailRequest++;
    const restore = !panel.hidden && (panel.contains(document.activeElement) || narrow.matches);
    const previous = ban?.id || selected, kind = ban ? 'ban' : 'tx';
    ban = null;
    panel.hidden = true;
    adjustDrawer();
    panel.replaceChildren();
    tx = null;
    page.classList.remove('inspecting');
    selected = '';
    draw();
    if (restore) {
      const trigger = Array.from(root.querySelectorAll('button[data-'+kind+']')).find(el => el.dataset[kind] === previous);
      (trigger || $('#query input',root)).focus({preventScroll:true});
    }
  }
  on(root,'click','[data-ban]',button => {
    if (filter !== 'witness_bans') return;
    const record = data?.items.find(row => row.id === button.dataset.ban);
    if (!record) return;
    clearTimeout(banTimer);
    ban = record;
    changed = false;
    panel.hidden = false;
    page.classList.add('inspecting');
    panel.innerHTML = witnessInspector(record);
    panel.scrollTop = 0;
    draw();
    adjustDrawer();
    $('h2',panel).focus({preventScroll:true});
    // Use the server's remaining lifetime, conservatively including request time.
    banDeadline = sampledFrom + (record.expires_at_ms - data.sampled_at_ms);
    if (performance.now() < banDeadline) {
      banTimer = setTimeout(() => expireBan(record), banDeadline - performance.now());
    } else expireBan(record);
  });
  async function show(hash) {
    pendingReview?.abort();
    const id = ++detailRequest;
    selected = hash;
    tx = null;
    draw();
    panel.hidden = false;
    page.classList.add('inspecting');
    panel.innerHTML = iconBtn('close',t('关闭','Close'),'data-dismiss') + empty(t('正在读取交易…','Loading transaction…'));
    adjustDrawer();
    try {
      const result = await api('/mempool/transaction/' + encodeURIComponent(hash));
      if (detailRequest !== id || !root.isConnected) return;
      tx = result;
      changed = false;
      panel.innerHTML = inspector(result,data?.model_configured && data.model_allowed);
      panel.scrollTop = 0;
      $('h2',panel).focus({preventScroll:true});
    } catch (error) {
      if (id !== detailRequest) return;
      panel.innerHTML = iconBtn('close',t('关闭','Close'),'data-dismiss') + note(error.message,'warn');
      $('button',panel).focus({preventScroll:true});
    }
  }
  on(root,'click','[data-dismiss]',dismiss);
  on(root,'click','[data-reread]',() => show(selected));
  on(root,'click','[data-tab]',async button => {
    const wasWitness = filter === 'witness_bans';
    filter = button.dataset.tab;
    const witness = filter === 'witness_bans';
    if (witness !== wasWitness) {
      data = null;
      $('#queue-items',root).replaceChildren();
      $('#ban-filter',root).hidden = !witness;
      const field = $('#query input',root);
      field.placeholder = witness ? t('按交易哈希或见证摘要筛选','Filter by transaction hash or witness digest') : searchHint;
      // A digest looks like a transaction hash. Never offer a receipt lookup for it.
      if (!witness) {
        clearTimeout(typing);
        field.value = query = '';
      }
      lookup = '';
      lookupRevision = undefined;
      resetLookup();
    }
    offset = 0;
    dismiss();
    await list();
  });
  on(root,'change','[name=witness_stage]',async field => {
    stage = field.value;
    offset = 0;
    await list();
  });
  on(root,'click','[data-index]',async button => {
    offset = Number(button.dataset.index) * limit;
    await list();
  });
  on(root,'click','[data-tx]',button => show(button.dataset.tx));
  on(root,'submit','#query',async form => {
    clearTimeout(typing);
    query = $('input',form).value.trim();
    lookup = filter === 'witness_bans' ? '' : lookupHash(query);
    lookupRevision = undefined;
    resetLookup();
    offset = 0;
    await list();
  });
  on(root,'input','#query input',node => {
    lookup = '';
    $('#queue-outcome',root).replaceChildren();
    clearTimeout(typing);
    typing = setTimeout(() => node.form.requestSubmit(),350);
  });
  on(root,'click','#inspect-council',async () => {
    const item = tx;
    if (!canInspectCouncil(item) || changed) return;
    pendingReview?.abort();
    const review = pendingReview = new AbortController();
    try {
      await inspectPendingCouncil(item,() => tx === item && !changed && root.isConnected && !review.signal.aborted,review.signal);
    } finally {
      if (pendingReview === review) pendingReview = null;
    }
  });
  on(root,'click','#simulate',async () => {
    const item = tx;
    if (!item || changed || disabledByPolicy()) return;
    const output = $('#trial',panel);
    output.textContent = t('试运行中…','Simulating…');
    let report;
    try { report = await api('/mempool/simulate','POST',{hash:item.hash,review_revision:item.review_revision}); }
    catch (error) {
      output.textContent = t('未获得试运行结果。请刷新后核对交易状态。','No result. Refresh and check the transaction status.');
      throw error;
    }
    if (tx !== item || changed || !root.isConnected || item.hash !== report.hash || !report.read_only) return;
    output.innerHTML = simulation(report);
  });
  on(root,'click','#advise',async () => {
    const item = tx;
    if (!item || changed) return;
    const output = $('#advice',panel);
    let result;
    try {
      output.textContent = t('正在请求建议…','Requesting priorities…');
      result = await change('/mempool/advise',{hash:item.hash,review_revision:item.review_revision},{
        title:t('请求 AI 分析','Request AI review'),sensitive:false,
        stillCurrent:() => root.isConnected && tx === item && !changed,
        confirm:note(t('仅向已配置的模型发送大小、费用分档、验证状态等数值和本机标记，供其选择检查项。处置仍需人工确认。',
          'Send numeric signals such as size, fee range and local flags to the configured model to rank checks. Actions require human approval.')),
      });
    } catch (error) {
      output.textContent = error.name === 'AbortError' ? '' :
        t('未获得可用建议。请重新核对交易状态。','No usable recommendations. Recheck the transaction status.');
      throw error;
    }
    if (item !== tx || changed || !root.isConnected || result.hash !== item.hash || !result.advisory_only) return;
    output.innerHTML = priorities(result,item);
    output.scrollIntoView({block:'nearest'});
  });
  async function reviewBan(record, reason, action) {
    if (!currentBan(record)) return;
    const extend = action === 'extend_witness_ban';
    if (extend && extended(record)) return;
    const decision = {action,id:record.id};
    if (extend) decision.seconds = extensionSeconds;
    let result;
    try {
      result = await change('/mempool/review',{hash:record.tx_hash,reason,decision},{
        title:actions[action],label:actions[action],danger:true,sensitive:true,
        stillCurrent:() => currentBan(record),
        confirm:pairs([...witnessIdentity(record),[t('原因','Reason'),esc(reason)]]) +
          note(extend ? extensionHint : releaseHint,'warn'),
      });
    } catch (error) {
      if (extend && error.status === 409 && error.reason === 'witness_extension_limit') {
        if (currentBan(record)) {
          const update = $('#review-update',panel);
          update.hidden = false;
          update.innerHTML = note(t('本机或该交易的延长名额已满。原截止时间不变，仍可解除当前隔离。',
            'The node or transaction reached its extension limit. The original expiry still applies. You can still release this isolation.'),'warn');
        }
        return;
      }
      if (error.status === 409) expireBan(record);
      throw error;
    }
    if (!root.isConnected) return;
    const outcome = extend ? 'witness_ban_extended' : 'witness_ban_released';
    if (result?.outcome !== outcome || result.hash !== record.tx_hash ||
        result.id !== record.id || result.local_only !== true ||
        (extend && (result.action !== action || !renewedWitness(record,result.record)))) {
      expireBan(record);
      throw new Error(extend ? t('延长结果未知，请重新核对本机记录。','Extension outcome unknown. Check the local records again.') :
        t('解除结果未知，请重新核对本机记录。','Release outcome unknown. Check the local records again.'));
    }
    toast(extend ? t('该见证版本的本机隔离已延长至 15 分钟。','Local isolation of this signed version extended to 15 minutes.') :
      t('本机见证隔离已解除，未重新提交交易。','Local isolation cleared. No transaction was resubmitted.'));
    if (record === ban) dismiss();
    await list();
  }
  on(root,'keydown','#review input',(_,event) => { if (event.key === 'Enter') event.preventDefault(); });
  on(root,'submit','#review',async (form,event) => {
    // Require a specific button. Enter on the reason field must never imply a release.
    const button = event.submitter?.value, item = tx;
    if (!button || (!item && !ban) || changed) return;
    const reason = form.elements.reason.value.trim();
    if (!reason || new TextEncoder().encode(reason).length > 256) {
      throw new Error(t('请提供 1 到 256 字节的单行原因。','Provide a single-line reason of 1 to 256 bytes.'));
    }
    if (button === 'release_witness_ban' || button === 'extend_witness_ban') {
      if (ban) await reviewBan(ban,reason,button);
      return;
    }
    if (ban) return;
    const untilExpiry = button === 'hold' && form.elements.seconds.value === 'expiry';
    const action = untilExpiry ? 'hold_until_expiry' : button;
    const decision = { action };
    if (action === 'hold') decision.seconds = Number(form.elements.seconds.value);
    if (action === 'release') decision.id = item.hold.id;
    if (action === 'clear_quarantine') {
      decision.created_at_ms = item.quarantine.created_at_ms;
      decision.episode = item.quarantine.episode;
    }
    const explanation = untilExpiry
      ? t('本节点将拒绝该交易再次入池，直到达到有效高度、交易上链、手动解除或节点重启。','Block local re-entry until expiry, confirmation, manual release or node restart.')
      : action === 'hold'
      ? t('将移出本地交易池，暂扣期内阻止再次入池。','Evict locally and prevent re-entry during the hold.')
      : action === 'clear_quarantine'
        ? t('仅清除本次隔离记录，其他策略和协议校验继续生效。','Clear only this quarantine. All other policy and protocol checks remain.')
        : t('按当前节点规则重新验证。可能被拒绝，不会强制上链。','Resubmit to normal verification. Admission and inclusion are not guaranteed.');
    const result = await change('/mempool/review',{hash:item.hash,review_revision:item.review_revision,reason,decision},{
      title:actions[action], label:actions[action], danger:button === 'hold',
      stillCurrent:() => root.isConnected && tx === item && !changed,
      confirm:pairs([[hashLabel,copy(item.hash)],[t('原因','Reason'),esc(reason)],
        ...(untilExpiry ? [[expiry,fmt(item.valid_until_block)]] : []),
        ...(decision.seconds ? [[t('时长','Duration'),decision.seconds + ' s']] : [])]) + note(explanation,'warn'),
    });
    const messages = {
      held:result.expires_at_block == null ? t('已暂扣至 ','Held until ') + when(result.expires_at_ms / 1000) :
        t('已暂扣至高度 ','Held until block ') + fmt(result.expires_at_block),
      quarantine_cleared:t('自动隔离已解除','Quarantine cleared'),
      admitted:t('已通过正常验证','Admitted after verification'),
      not_admitted:t('未通过验证','Not admitted') + ' · ' + result.admission,
      unknown:t('处置结果未知。请先刷新交易池。','Result unknown. Refresh the pool first.'),
    };
    toast(messages[result.outcome],['unknown','not_admitted'].includes(result.outcome));
    if (lookup === item.hash) resetLookup();
    if (item === tx) dismiss();
    if (root.isConnected) await list();
  });
  function close(event) {
    if (event.key === 'Escape' && !$('#modal').open && !panel.hidden) dismiss();
  }
  document.addEventListener('keydown',close);
  return {
    async refresh() { await list(); if (root.isConnected && selected) await show(selected); },
    tick:list,
    expire:expireVm,
    dispose() {
      expireVm();
      pendingReview?.abort();
      clearTimeout(banTimer);
      clearTimeout(typing);
      document.removeEventListener('keydown',close);
      narrow.removeEventListener('change',adjustDrawer);
      panel.hidden = true;
      adjustDrawer();
      page.classList.remove('inspecting');
    },
  };
}
