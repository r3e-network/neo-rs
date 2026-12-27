// Governance advice is bound to a single open review. The model selects
// applicable checks. All displayed facts and explanations come from the node.
import { $, S, api, esc, field, fmt, gas, icon, note, stale, t } from './base.js';

const topics = {
  setGasPerBlock:'issuance', setMillisecondsPerBlock:'timing',
  setAttributeFee:'attribute_fee',
  setMinimumDeploymentFee:'deployment_fee',
  setMaxValidUntilBlockIncrement:'validity_window',
  setMaxTraceableBlocks:'traceability',
  setMaxNotValidBeforeDelta:'notary_window',
  setTemporaryStorageMaxTTL:'temporary_storage',
  setFeePerByte:'fee_schedule', setExecFeeFactor:'fee_schedule', setStoragePrice:'fee_schedule',
  setRegisterPrice:'registration', setPrice:'oracle_price', blockAccount:'account_block',
  unblockAccount:'account_release', designateAsRole:'designation',
};

const guidance = {
  attribute_fee:t('先核对属性类型和单价，再按签名方数量或公证密钥数复算需要的网络费。','Check the attribute type and unit fee. Recalculate the total using the applicable signer or notary key count.'),
  deployment_fee:t('复核新合约的部署预算。最低部署费与本次治理交易支付的系统费是两项费用。','Recheck the deployment budget for new contracts. This minimum is separate from the system fee on the Council transaction.'),
  validity_window:t('按新上限核对提现和多签待办的有效高度，同时检查公证时限和可追溯区块数。','Compare withdrawal and multisig expiry heights with the proposed limit. Also check the notary and traceability windows.'),
  traceability:t('核对调整后最早可追溯的区块，检查交易所补扫范围。缩短前要确认归档副本可用。','Check the earliest queryable block and exchange backfill range. Verify the archive before shortening the window.'),
  notary_window:t('检查公证请求的 NotValidBefore 与到期高度之差，对照验证人数量和交易有效期上限。','Check the validity interval of notary requests against the validator count and the transaction lifetime limit.'),
  temporary_storage:t('单位是毫秒。核对依赖临时存储的合约能否在新时限内完成操作。','Values are milliseconds. Review operations that rely on temporary storage before reducing its lifetime.'),
  issuance:t('逐块发行量影响持有者、投票人和委员的奖励。按目标出块间隔复算每日发行量。','Per-block issuance affects holder, voter and committee rewards. Estimate daily issuance at the target interval.'),
  timing:t('按新间隔复核共识轮次、区块超时告警和交易所确认等待时间。','Review consensus rounds, block age alerts and exchange confirmation times at the new interval.'),
  fee_schedule:t('用典型转账、合约调用和存储写入复算费用。检查批量提现与待广播交易的费用余量。','Reprice representative transfers, applications and storage writes. Check the fee headroom on withdrawal batches and pending transactions.'),
  registration:t('核对候选人注册预算和变更生效安排，确认不会误把注册费当作投票成本。','Check candidate registration budgets and timing. Registration and voting costs are distinct.'),
  oracle_price:t('核对依赖预言机的合约预算，尤其是服务费和回调执行费。','Check budgets of Oracle consumers, including service and callback costs.'),
  account_block:t('通过独立渠道核对目标脚本哈希、授权范围和解封条件。检查托管账户及依赖合约可能受到的影响。','Independently confirm the target script hash, authorization and release conditions. Review affected custody accounts and contracts.'),
  account_release:t('检查原处理依据、解除限制的授权和目标脚本哈希，再核对依赖此限制的业务。','Review the original restriction, authorization to lift it and the target script hash. Check services that rely on this restriction.'),
  designation:t('按角色逐个核对新公钥及其持有者。确认交接节点已同步，检查轮换后的服务可用性。','Match each designated key to its operator and role. Verify node sync and continuity through rotation.'),
  call_order:t('按顺序核对所有调用，检查后续调用是否会覆盖前一次变更，或改变另一项参数的效果。','Review the sequence for later calls that overwrite or change the effect of an earlier decision.'),
  cosigners:t('独立联系其余委员，逐一核对签名人、交易哈希和网络，确保各方接力的是同一份交易。','Coordinate with remaining members and compare signers, transaction hash and network across handoffs.'),
  fees:t('对照完整多签的最低网络费、模拟消耗及签名器上限，核对两项费用各自的余量。','Compare the full witness cost, simulation cost and signer limit. Review both fee margins.'),
  expiry:t('为收集其余签名、广播和确认预留区块。若接近截止高度，先确认是否要重新发起。','Allow blocks for remaining signatures, broadcast and confirmation. Ask the proposer about renewal near expiry.'),
};

const enabled = () => S.overview?.capabilities?.transaction_advisor && S.session?.model_analysis_enabled;
const title = t('AI 治理解读','AI governance review');
const needsCode = () => S.session?.otp_enabled && S.session.otp_for_all_changes;

export function reviewSetup() {
  if (enabled()) return '';
  const cap = S.overview?.capabilities ?? {};
  let reason, link = '';
  if (cap.transaction_advisor) {
    reason = t('治理解读需要在访问安全中允许 AI 交易分析。','Allow AI transaction analysis in Access security for governance reviews.');
    link = `<button type="button" data-go="access" data-arg="otp">${t('授权设置','Permissions')}</button>`;
  } else if (cap.diagnostics === false) {
    reason = t('本机核对清单可用。AI 解读需要带 ai-diagnostics 的节点版本。','The local checklist is available. AI review requires a build with ai-diagnostics.');
  } else if (cap.profile === false) {
    reason = t('本机核对清单可用。请使用 --config 指定配置文件后再设置 AI 模型。','The local checklist is available. Select a file with --config to configure an AI model.');
  } else {
    reason = t('如需 AI 解读，请在 AI 助手中启用诊断并配置模型，保存后重启。','For AI review, enable diagnostics and configure a model in AI assistant. Save and restart.');
    link = `<button type="button" data-go="assistant" data-arg="model">${t('模型设置','Model settings')}</button>`;
  }
  return `<div class="council-setup"><small>${reason}</small>${link}</div>`;
}

const integer = v => typeof v === 'string' && /^\d{1,40}$/.test(v);

function magnitude(from, to) {
  if (!integer(from) || !integer(to)) return '';
  const old = BigInt(from), next = BigInt(to);
  if (old === next) return t(' · 无变化',' · Unchanged');
  if (old === 0n) return '';
  const change = (old > next ? old-next : next-old) * 10000n;
  const points = change / old;
  if (points === 0n) return next > old
    ? t(' · 增幅不足 0.01%',' · Up less than 0.01%') : t(' · 降幅不足 0.01%',' · Down less than 0.01%');
  const amount = (points / 100n).toString() + (points % 100n ? '.' + (points % 100n).toString().padStart(2,'0') : '');
  const sign = next > old ? '+' : '−';
  return ' · ' + (change % old ? '≈' : '') + sign + amount + '%';
}

// A role can rotate keys without changing the number of designated nodes.
export function keyRotation(call) {
  const active = call.active_keys, proposed = call.arguments?.[1];
  if (call.method !== 'designateAsRole' || !Array.isArray(active) || !Array.isArray(proposed)) return null;
  const was = new Set(active), next = new Set(proposed);
  return {added:proposed.filter(pk=>!was.has(pk)),removed:active.filter(pk=>!next.has(pk))};
}

// Key rotation compares against H. Service continuity instead starts with
// the H+1 roster, if scheduled. Never infer a report for an older node.
export function serviceHandover(call, height, index) {
  const h = call.handover;
  if (call.method !== 'designateAsRole' || !h || Object.keys(h).length !== 8 ||
      !Array.isArray(call.arguments) || call.arguments.length !== 2 ||
      !Number.isInteger(height) || height < 0 || height > 0xffffffff-2) return '';
  const [role, proposed] = call.arguments;
  if (role !== '4' && role !== '8') return '';
  const scheduled = call.scheduled_keys != null;
  const baseline = scheduled ? call.scheduled_keys : call.active_keys;
  const roster = keys => Array.isArray(keys) && keys.length <= 32 && new Set(keys).size === keys.length &&
    keys.every(key=>typeof key === 'string' && /^0[23][0-9a-f]{64}$/.test(key));
  if (!roster(call.active_keys) || call.current !== call.active_keys.length ||
      (scheduled && !roster(baseline)) || !roster(proposed) || !proposed.length) return '';
  const required = n => n ? n-Math.floor((n-1)/3) : 0;
  const retained = proposed.filter(key=>baseline.includes(key)).length;
  if (h.baseline !== (scheduled ? 'scheduled' : 'active') || h.baseline_nodes !== baseline.length ||
      h.baseline_required !== required(baseline.length) || h.proposed_nodes !== proposed.length ||
      h.proposed_required !== required(proposed.length) || h.retained !== retained ||
      h.minimum_new_signers !== Math.max(0,h.proposed_required-retained) || h.earliest_height !== height+2) return '';

  const service = role === '8' ? 'Oracle' : 'StateValidator';
  const from = h.baseline_nodes ? h.baseline_required+'/'+h.baseline_nodes : t('尚未指定','None designated');
  const next = 'H'+fmt(height+1), earliest = 'H'+fmt(h.earliest_height);
  const source = scheduled ? t(next+' 已安排名单','Scheduled '+next+' roster')
    : t('H'+fmt(height)+' 当前名单','Current H'+fmt(height)+' roster');
  const n = h.minimum_new_signers;
  const needed = n ? t('至少需 '+n+' 名新成员签名','At least '+n+' new signer'+(n===1?'':'s')+' required')
    : t('留任成员均参与时无需新成员签名','If all retained members sign, no new signer is needed');
  return `<div class="service-handover">
    <b>${index ? '#'+index+' · ' : ''}${service} ${t('服务签名门槛','service signature threshold')}</b>
    <div>${source} · <b>${from} → ${h.proposed_required}/${h.proposed_nodes}</b></div>
    <div>${t('留任 '+retained+' 名',retained+' retained')} · ${needed}</div>
    <small>${t('若在 '+next+' 入块，最早可在 '+earliest+' 生效。请另行核实在线与实际签名情况。',
      'If included at '+next+', effective no earlier than '+earliest+'. Verify availability and actual signatures separately.')}</small>
  </div>`;
}

export function parameterValue(method, n) {
  if (['setMillisecondsPerBlock','setTemporaryStorageMaxTTL'].includes(method)) return n+' ms';
  if (['setMaxTraceableBlocks','setMaxValidUntilBlockIncrement','setMaxNotValidBeforeDelta'].includes(method))
    return fmt(n)+t(' 个区块',' blocks');
  if (['setExecFeeFactor','setStoragePrice'].includes(method)) return n;
  return gas(n)+' GAS';
}

export function presentBaseline(call) {
  const n = call.current;
  if (n == null) return t('现值无法直接比较','No comparable current value');
  const label = t('现值','Current');
  if (typeof n === 'boolean') return n ? t('已屏蔽','Currently blocked') : t('未屏蔽','Currently allowed');
  if (call.method === 'designateAsRole') {
    const diff = keyRotation(call);
    const changed = diff ? t(' · 新增 ',' · Added ')+fmt(diff.added.length)+t(' · 移除 ',' · Removed ')+fmt(diff.removed.length) : '';
    return t('当前公钥数 ','Current key count ')+fmt(n)+changed;
  }
  if (!/^\d+$/.test(n)) return '—';
  const proposed = call.arguments?.[call.method === 'setAttributeFee' ? 1 : 0];
  return label+' '+parameterValue(call.method,n)+magnitude(n,proposed);
}

// The server computes both rates on the same snapshot, in datoshi. Never
// coerce an amount into a JavaScript Number, even for display.
function issuance(tx) {
  const rate = tx.issuance;
  if (!rate || !integer(rate.daily_datoshi) || !integer(rate.proposed_daily_datoshi) ||
      ![rate.target_ms,rate.proposed_target_ms].every(n=>Number.isSafeInteger(n) && n>0)) return '';
  const trend = new Map([
    ['unchanged',t('按目标出块间隔折算，单位时间内的 GAS 发行量不变。','GAS issuance per unit of time is unchanged at the target intervals.')],
    ['increase',t('按目标出块间隔折算，GAS 发行量增加。','GAS issuance increases at the target intervals.')],
    ['decrease',t('按目标出块间隔折算，GAS 发行量减少。','GAS issuance decreases at the target intervals.')],
  ]).get(rate.direction);
  if (!trend) return '';
  const compact = amount => {
    const [whole, fraction] = gas(amount).split('.');
    const part = fraction.replace(/0+$/,'');
    return BigInt(whole).toLocaleString('en-US') + (part ? '.'+part : '');
  };
  const daily = compact(rate.daily_datoshi)+' → '+compact(rate.proposed_daily_datoshi)+' GAS';
  const interval = fmt(rate.target_ms)+(rate.proposed_target_ms === rate.target_ms ? '' : ' → '+fmt(rate.proposed_target_ms))+' ms';
  const pending = integer(rate.scheduled_gas_per_block)
    ? note(t('链上已安排下一块按每块 ','The ledger already schedules ')+gas(rate.scheduled_gas_per_block)+
        t(' GAS 发行。估算以当前高度为基准，包含这项已安排的变更。',' GAS per block for the next height. The estimate includes this scheduled change relative to the current height.'),'warn') : '';
  return `<div class="issuance-estimate"><strong>${t('预计每日发行','Estimated daily issuance')}</strong>
    <b>${esc(daily)}</b><small>${esc(interval+magnitude(rate.daily_datoshi,rate.proposed_daily_datoshi))} · ${trend}</small></div>${pending}`;
}

function checks(tx) {
  const rows = new Map();
  tx.calls.forEach(({method},i)=>{
    const topic = topics[method];
    if (!Object.hasOwn(guidance,topic)) return;
    if (!rows.has(topic)) rows.set(topic,[]);
    rows.get(topic).push('#'+(i+1));
  });
  if (tx.calls.length > 1) rows.set('call_order',[]);
  if (tx.signature_count < tx.threshold) rows.set('cosigners',[]);
  for (const key of ['fees','expiry']) rows.set(key,[]);
  return rows;
}

function feeMargins(tx) {
  const values = [tx.network_fee,tx.min_network_fee,tx.system_fee,tx.simulation?.gasconsumed];
  if (!values.every(integer)) return gas(tx.total_fees)+' GAS';
  const [offered,minimum,limit,used] = values.map(n=>BigInt(n));
  const margins = [
    t('网络费余量 ','Network margin ')+gas(offered-minimum),
    t('系统费余量 ','System margin ')+gas(limit-used),
  ];
  if (integer(tx.max_fees) && integer(tx.total_fees)) {
    margins.push(t('距签名上限 ','Signer headroom ')+gas(BigInt(tx.max_fees)-BigInt(tx.total_fees)));
  }
  return margins.join(' GAS · ')+' GAS';
}

// Price the byte component only. Witness, attribute and execution fees
// depend on the transaction and must be calculated separately.
function byteCost(calls) {
  const setters = calls.filter(call=>call.method==='setFeePerByte');
  if (setters.length !== 1) return '';
  const {current,arguments:[proposed]} = setters[0];
  if (!integer(current) || !integer(proposed)) return '';
  const delta = (BigInt(proposed)-BigInt(current))*1024n;
  return t('仅字节费用每 KiB 变化 ','Byte fee change per KiB ')+(delta>0n?'+':'')+gas(delta)+' GAS';
}

function explain(tx, keys, ranked = false) {
  const applicable = checks(tx);
  const text = {
    cosigners: t('尚需 ','Still needed ')+fmt(tx.threshold-tx.signature_count)+t(' 份签名。',' signatures.'),
    expiry: t('预览时还剩 ','At review ')+fmt(tx.valid_until_block-tx.block_height)+t(' 个区块。',' blocks remained.'),
    fees: feeMargins(tx),
    fee_schedule: byteCost(tx.calls),
  };
  return '<ol>'+keys.map(key => {
    const ref = [...applicable.get(key),text[key]].filter(Boolean).join(' · ');
    const hint = key==='expiry' && tx.signature_count===tx.threshold
      ? t('核对是否已入块，临近截止高度时重新查询交易状态。','Check inclusion and refresh transaction status near expiry.')
      : guidance[key];
    const handovers = ranked && key === 'designation'
      ? tx.calls.map((call,i)=>serviceHandover(call,tx.block_height,i+1)).join('') : '';
    return '<li>'+(ref ? '<strong>'+esc(ref)+'</strong> ' : '')+esc(hint)+handovers+'</li>';
  }).join('')+'</ol>';
}

function localAlerts(tx, signals) {
  const warnings = [];
  const remaining = tx.valid_until_block - tx.block_height;
  if (remaining <= 2) warnings.push(t('交易即将到期，剩余区块数为 ','Transaction near expiry. Blocks remaining ')+fmt(remaining));
  if (signals?.near_fee_limit) warnings.push(t('总费用达到签名器上限的 90% 或以上。','Total fees reach at least 90% of the signer limit.'));
  if (signals?.tight_network_fee) warnings.push(t('最低网络费已占网络费预算的 90% 或以上。','The full witness cost uses at least 90% of the network fee.'));
  if (signals?.tight_system_fee) warnings.push(t('模拟消耗已占系统费的 90% 或以上。','The simulation uses at least 90% of the system fee.'));
  return warnings.length ? note(warnings.join(' '),'warn') : '';
}

export function governanceReview(tx, signals) {
  const rate = issuance(tx);
  const local = `<details><summary>${t('本机核对清单','Local review checklist')}</summary>${explain(tx,[...checks(tx).keys()])}</details>`;
  const code = needsCode() ? field(t('本次分析的动态验证码','Authenticator code for analysis'),
    '<input id="council-ai-code" inputmode="numeric" autocomplete="off" maxlength="6">',
    tx.public_key ? t('签名时还需一组新验证码。','Signing requires a separate fresh code.') : '') : '';
  const ai = enabled() ? `<div class="governance-model">
    <small>${t('仅在点击时向配置的模型发送治理类别、变化幅度、角色节点数量、签名进度、剩余区块及费用余量标记。模型不能签名或提交。',
      'On request, send only change categories, magnitude bands, role counts, signature progress, remaining blocks and fee flags to the configured model. It cannot sign or submit.')}</small>
    ${code}<button type="button" id="council-advise">${icon('assistant')}${title}</button>
    <div id="council-findings" role="status" aria-live="polite"></div></div>` : '';
  return `<div class="governance-review">${localAlerts(tx,signals)}${rate}${local}${ai}</div>`;
}

// The credential used for model consent is unnamed, cleared immediately, and
// never taken from the wallet or approval fields in the same dialog.
export function bindGovernanceReview(preview, valid, signal) {
  if (!enabled()) return;
  const button = $('#council-advise'), output = $('#council-findings');
  const code = needsCode() ? $('#council-ai-code') : null;
  const tx = preview.transaction;
  const allowed = checks(tx);
  const session = S.session?.session_id;
  const attached = () => session && S.session?.session_id === session && button.isConnected && output.isConnected;
  const unavailable = t('分析暂不可用。请查看本机核对清单，签名仍需另行审批。',
    'Advice unavailable. Use the local checklist. Signing requires a separate approval.');
  if (!button || !output) return;
  const disable = message => {
    button.disabled = true;
    if (code) { code.value = ''; code.disabled = true; }
    output.innerHTML = note(message,'warn');
  };
  const expired = () => {
    if (attached()) disable(t('交易状态已变化。关闭后请重新读取并核对交易。','The transaction changed. Close and reload it before reviewing again.'));
  };
  // A paused console can go stale while this dialog remains open. Replace
  // its pending message without reviving a closed or superseded review.
  const visible = () => {
    if (signal?.aborted || !attached()) return false;
    if (valid() && enabled()) return true;
    disable(stale(S.overview)
      ? t('节点状态已过期。请关闭窗口，刷新后重新核对交易。','Node status is stale. Close this dialog, refresh and review the transaction again.')
      : t('交易或授权已变化。请关闭窗口并重新核对。','The transaction or permissions changed. Close this dialog and review again.'));
    return false;
  };
  if (signal?.aborted) return expired();
  signal?.addEventListener('abort',expired,{once:true});
  if (!preview.review_id) return disable(unavailable);
  code?.addEventListener('keydown',event=>{
    if (event.key==='Enter') { event.preventDefault(); button.click(); }
  });
  button.addEventListener('click',async()=>{
    if (button.disabled || !visible()) return;
    if (code && !/^\d{6}$/.test(code.value)) {
      output.innerHTML = note(t('请输入本次分析的六位动态验证码。','Enter the six-digit code for this review.'),'warn');
      code.focus();
      return;
    }
    const headers = code ? {'x-neo-otp':code.value} : {};
    if (code) code.value = '';
    button.disabled = true;
    output.textContent = t('正在分析已核对的交易…','Analyzing the reviewed transaction…');
    try {
      const result = await api('/council/advise','POST',{review_id:preview.review_id},headers);
      if (!visible()) return;
      const keys = result?.advice?.checks;
      if (result?.advisory_only !== true || result.hash !== tx.hash || result.network_magic !== tx.network_magic ||
          result.block_hash !== tx.block_hash || result.block_height !== tx.block_height ||
          !Array.isArray(keys) || keys.length !== 2 || new Set(keys).size !== keys.length ||
          !keys.every(k=>allowed.has(k)) || !allowed.get(keys[0]).length) throw new Error();
      const warning = result.observations_changed ? note(t('本机高度已变化。请刷新预览并重新核对。','Height changed. Refresh the preview before proceeding.'),'warn') : '';
      output.innerHTML = `<div class="governance-priorities"><strong>${t('AI 建议优先核对','AI review priorities')}</strong>
        <small> · H${fmt(tx.block_height)}</small>${explain(tx,keys,true)}
        <small>${t('模型选择核对顺序，说明和数据来自本机。','The model ranks checks. Facts and explanations come from this node.')}</small></div>${warning}`;
    } catch (error) {
      if (visible()) {
        const reason = error.status===401 ? t('验证码已使用或无效，请使用新验证码。','Use a fresh authenticator code.')
          : [400,409].includes(error.status) ? t('预览已失效，请重新预览。','Review the transaction again.') : unavailable;
        output.innerHTML = note(reason,'warn');
      }
    } finally {
      if (attached() && !signal?.aborted && valid() && enabled()) button.disabled = false;
    }
  });
}
