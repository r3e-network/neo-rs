// Shared by the queue, manual signing and Council handoff. Never send a raw
// transaction, signature, proposal ID or site URL to the local receipt reader.
import { $, S, api, badge, copy, fmt, networkMagic, note, on, pairs, t } from './base.js';

export const lookupHash = raw => typeof raw === 'string' && /^(?:0x)?[0-9a-f]{64}$/i.test(raw)
  ? '0x'+raw.slice(-64).toLowerCase() : '';
const height = n => Number.isInteger(n) && n >= 0 && n <= 0xffffffff;
const observed = () => networkMagic(S.overview?.snapshot?.network_magic);
const localStates = {
  held:t('本机暂扣','Held here'),
  quarantined:t('本机隔离','Quarantined here'),
  mempool_verified:t('已通过本机验证，待入块','Verified locally, awaiting inclusion'),
  mempool_unverified:t('等待本机验证','Awaiting local verification'),
  recently_rejected:t('本机近期拒绝','Recently rejected here'),
  not_found:t('本机暂无记录','No local record'),
};

export function outcomeCheck(raw, network = observed()) {
  const hash = lookupHash(raw), magic = networkMagic(network);
  if (!hash || !height(magic) || magic !== observed()) return '';
  return `<div class="outcome-check"><button type="button" class="text" data-outcome="${hash}" data-network="${magic}">${t('查本机交易结果','Check local transaction')}</button>
    <div role="status" aria-live="polite"></div></div>`;
}

// Separate inclusion from execution. In particular, a HALT in one source
// cannot settle a disagreement between an application log and the ledger.
function describe(result) {
  const state = result.status;
  const facts = [
    [t('网络魔数','Network magic'),String(result.network_magic)],
    [t('本机高度','Local height'),fmt(result.current_height)],
  ];
  let label, tone = 'info', hint = '';
  if (state === 'confirmed') {
    const block = result.blockindex;
    if (!height(block) || block > result.current_height ||
        result.confirmations !== result.current_height - block + 1 ||
        (result.blockhash != null && !lookupHash(result.blockhash))) throw new Error();
    const evidence = result.execution_evidence;
    const vm = result.vmstate;
    const supported = ['consistent','ledger_only','log_only'].includes(evidence);
    facts.push([t('所在区块','Included at'),fmt(block)],
      [t('确认数','Confirmations'),fmt(result.confirmations)]);
    if (result.blockhash) facts.push([t('区块哈希','Block hash'),copy(result.blockhash)]);
    if (result.compact_history === true) {
      facts.push([t('历史来源','History source'),t('NCSP 精简历史','Compact NCSP history')],
        [t('原始见证','Original witnesses'),result.witnesses_may_be_incomplete === true
          ? badge(t('可能不完整','May be incomplete'),'warn') : t('未核实','Unverified')]);
    }
    if (supported && (vm === 'HALT' || vm === 'FAULT')) {
      tone = vm === 'HALT' ? 'ok' : 'err';
      label = (vm === 'HALT' ? t('已入块，执行成功','Included, execution succeeded')
        : t('已入块，执行失败','Included, execution failed'))+' · '+vm;
      facts.push([t('执行依据','Execution evidence'),evidence === 'consistent'
        ? t('账本与应用日志一致','Ledger and application log agree')
        : evidence === 'ledger_only' ? t('账本','Ledger') : t('应用日志','Application log')]);
      hint = vm === 'HALT'
        ? t('执行成功不代表款项入账或治理参数已生效。请再核对实际状态。','Check the resulting state. HALT alone does not prove payment or activation.')
        : t('请核对执行日志与费用。不要根据确认数判断执行成功。','Review the execution log and fees. Confirmations alone cannot establish success.');
    } else {
      label = t('已入块，执行结果待核实','Included, execution unresolved');
      tone = 'warn';
      hint = evidence === 'conflict' ? t('账本与应用日志不一致。请核对索引，暂停依赖该结果的操作。',
        'Ledger and application log disagree. Check the index before acting.')
        : t('本机缺少一致的执行依据。','The node lacks reliable execution evidence.');
    }
  } else {
    if (!Object.hasOwn(localStates,state)) throw new Error();
    label = localStates[state];
    tone = state === 'mempool_verified' ? 'info' : 'warn';
    if (height(result.valid_until_block)) facts.push([t('有效高度','Valid until'),fmt(result.valid_until_block)]);
    hint = t('仅反映本机所见。离池或未找到都不能证明已上链或交易失败。',
      'Local view only. A missing or dropped transaction proves neither inclusion nor failure.');
    if (result.tracked_for_rebroadcast === true)
      facts.push([t('重播跟踪','Rebroadcast tracking'),t('本机已登记','Registered locally')]);
  }
  facts.push([t('本机链顶哈希','Local tip hash'),copy(result.tip_hash)]);
  return badge(label,tone) + pairs(facts) + note(hint,tone === 'warn' ? 'warn' : '');
}

on(document,'click','[data-outcome]',async button => {
  const hash = lookupHash(button.dataset.outcome), magic = Number(button.dataset.network);
  const session = S.session?.session_id;
  const output = $('[role="status"]',button.parentElement);
  if (!session || !hash || !output || !height(magic) || magic !== observed()) return;
  output.innerHTML = note(t('正在读取本机账本…','Checking the local ledger…'));
  const current = () => button.isConnected && output.isConnected && session === S.session?.session_id;
  try {
    const result = await api('/transactions/'+hash);
    if (!current()) return;
    if (observed() !== magic || result.network_magic !== magic || lookupHash(result.txid) !== hash ||
        !height(result.current_height) || !lookupHash(result.tip_hash)) throw new Error();
    output.innerHTML = describe(result);
    button.textContent = t('刷新本机结果','Refresh local result');
  } catch (error) {
    if (!current()) return;
    const message = error.status === 403 ? t('节点策略已停用交易结果查询。','Transaction lookup is disabled by node policy.')
      : t('暂时无法核对交易结果。请检查网络和本机状态，勿重复提交。',
          'Could not verify the result. Check the network and node status before resubmitting.');
    output.innerHTML = note(message,'warn');
  }
});
