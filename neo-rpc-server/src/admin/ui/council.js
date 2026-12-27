// All sources use a local, session-bound review. Only explicit Neo3Scan
// actions can request an external lookup or send a signature to that site.
import {
  $, S, api, badge, copy, councilNode, dialog, esc, explorerLink, field, fmt, gas, note, on, otp,
  otpHint, pairs, password, section, stale, t, tabs, toast, when,
} from './base.js';
import { checkedStart, showOnce, signingGrant, signingSetup } from './keys.js';
import { outcomeCheck } from './outcome.js';
import {
  bindGovernanceReview, governanceReview, keyRotation, parameterValue, presentBaseline, reviewSetup, serviceHandover,
} from './governance.js';

const manual = t('手动交易','Manual transaction');
const review = t('预览交易','Review transaction');
const inspect = t('只读解析','Inspect only');
const inspectable = () => councilNode() && S.overview.capabilities?.council_inspection && !stale(S.overview);
const hash = t('交易哈希','Transaction hash');
const key = t('签名公钥','Signing public key');
const count = t('签名数 / 门槛','Signatures / threshold');
const unavailable = t('签名权限、会话或交易已变更，请重新核对。','The transaction, session or signing permissions changed. Review again.');
const signable = () => councilNode() && S.overview.capabilities?.sign &&
  S.overview.capabilities.vm_simulation !== false && S.session?.signing_enabled && !stale(S.overview);
const site = () => councilNode() && S.overview.capabilities?.council;
const origin = id => id == null ? manual : 'Neo3Scan · #'+id;
const raw = (label,value) => `<details><summary>${esc(label)}</summary><div class="hash-box">${copy(value)}</div></details>`;
const signatures = tx => fmt(tx.signature_count)+' / '+fmt(tx.threshold);
const txid = value => typeof value === 'string' ? value.toLowerCase().replace(/^0x/,'') : '';

// The API returns text for each failure. Translate only known responses
// with a concrete next step. Keep cancellation and retry details intact.
function requestHint(path, {status,message}) {
  if (status === 413 && (path.startsWith('/council/inspect') || path === '/signing/preview'))
    return t('预览请求超过 64 KiB。请核对交易体或多签上下文。','The preview exceeds 64 KiB. Check the transaction or multisig context.');
  if (status === 403 && message === 'a fresh authenticator code is required')
    return t('请重新预览，签名时使用新的动态验证码。','Review again and use a fresh authenticator code to sign.');
  if (path === '/council/inspect-pending' && ((status === 404 && message === 'transaction left the local pool') ||
      (status === 409 && message === 'transaction or local policy changed. Refresh the transaction and review it again')))
    return t('交易已离池或状态已变化。请刷新交易池并核对本机结果。','The transaction left the pool or changed. Refresh the pool and check the local result.');
  if (status !== 400) return;
  switch (message) {
    case 'Neo3Scan supports N3 MainNet and TestNet only':
      return t('Neo3Scan 仅支持主网和测试网。私网请使用“手动交易”。','Neo3Scan supports MainNet and TestNet only. Use Manual transaction on a private network.');
    case 'Neo3Scan rate limit reached':
    case 'Neo3Scan is unavailable. No signature was submitted':
      return t('暂时无法读取 Neo3Scan。请稍后加载，或使用“手动交易”核对交易体。','Neo3Scan is unavailable or rate limited. Load later or review the transaction manually.');
    case 'Neo3Scan proposal not found on this network':
    case 'Neo3Scan proposal network mismatch':
    case 'Invalid Neo3Scan proposal response':
      return t('无法核对提案。请确认节点网络并重新加载提案列表。','Cannot verify the proposal. Check the network and reload the proposal list.');
    case 'expected an N3 committee transaction or N3 signing context':
    case 'expected standard N3 transaction JSON for the current committee with matching hash, size and sender':
    case 'invalid N3 transaction context or hash':
    case 'expected a transaction context for this network':
      return t('请核对网络并提供完整的 N3 委员会交易体或多签上下文。','Check the network and supply a complete N3 Council transaction or multisig context.');
    case 'Expected a bounded sequence of literal Neo N3 council calls':
    case 'Unsupported council contract, method or arguments':
      return t('不支持此调用。请核对原生合约、方法和参数。','Unsupported call. Check the native contract, method and arguments.');
    case 'Council call failed local VM simulation or its fee budget':
      return t('本机试运行未通过。请核对调用顺序、参数和系统费预算。','Local simulation failed. Check call order, arguments and the system fee budget.');
    case 'transaction is expired or outside the allowed block window':
      return t('交易有效期超出允许范围。请核对当前高度和截止高度。','The transaction is outside its validity window. Check the current and expiry heights.');
    case 'network fee below the committee witness cost':
      return t('网络费不足。请按完整的委员会多签见证重新估算。','Recalculate the network fee for the complete committee multisig witness.');
    case 'the configured key is not a current committee member':
      return t('签名账户不在当前委员会中。请核对委员名单和绑定的公钥。','Check the bound signer key against the current committee.');
    case 'invalid, duplicate or out-of-order committee signature':
      return t('已有签名未通过核验。请核对签名成员、顺序和交易哈希。','Check the existing signatures, member order and transaction hash.');
    case 'this member already signed':
      return t('此成员已签名。请核对已有签名，勿重复签名。','This member already signed. Check the existing signature before proceeding.');
    case 'signature preview expired or replaced':
    case 'transaction details or policy changed. Review the transaction again':
    case 'the ledger advanced during review. Verify the Council transaction again':
      return t('原预览已失效。请重新预览并核对交易详情。','The preview is no longer current. Review the transaction again.');
    case 'wallet unlock failed':
      return t('钱包解锁失败。请核对钱包密码并重新预览。','Wallet unlock failed. Check the wallet password and review the transaction again.');
    case 'signer declined or failed. Check the signer audit before retrying':
      return t('签名未获确认。请先检查签名器审计记录，勿重复签名。','Signing was not confirmed. Check the signer audit before signing again.');
  }
}

async function councilPost(path,body,headers) {
  try { return await api(path,'POST',body,headers); }
  catch (error) {
    if (error?.name === 'AbortError' || !error) throw error;
    const hint = requestHint(path,error);
    if (!hint) throw error;
    throw Object.assign(new Error(hint),{status:error.status});
  }
}

// Present only locally decoded arguments. Keep the original integer strings
// and full script below the summary for independent review.
function impact({method,arguments:args}) {
  const [value,second] = args;
  const amount = parameterValue(method,method === 'setAttributeFee' ? second : value);
  switch (method) {
    case 'setGasPerBlock': return [t('每区块发行','GAS per block'),amount];
    case 'setRegisterPrice': return [t('候选人注册费','Candidate registration fee'),amount];
    case 'setPrice': return [t('预言机请求费','Oracle request fee'),amount];
    case 'setFeePerByte': return [t('每字节费用','Fee per byte'),amount];
    case 'setAttributeFee': {
      const type = {1:'HighPriority',17:'OracleResponse',32:'NotValidBefore',33:'Conflicts',34:'NotaryAssisted'}[value];
      const factor = value === '33' ? t(' × 签名方数量',' × signer count')
        : value === '34' ? ' × (NKeys + 1)' : '';
      return [t('属性单价','Attribute fee')+' · '+(type ?? value),amount+factor];
    }
    case 'setMinimumDeploymentFee': return [t('最低部署费','Minimum deployment fee'),amount];
    case 'setMaxValidUntilBlockIncrement': return [t('交易有效期上限','Maximum transaction lifetime'),amount];
    case 'setMaxTraceableBlocks': return [t('可追溯区块数上限','Maximum traceable blocks'),amount];
    case 'setMaxNotValidBeforeDelta': return [t('公证有效区间上限','Notary validity limit'),amount];
    case 'setTemporaryStorageMaxTTL': return [t('临时存储最长寿命','Temporary storage lifetime limit'),amount];
    case 'setStoragePrice': return [t('存储价格','Storage price'),amount];
    case 'setExecFeeFactor': return [t('执行费系数','Execution fee factor'),amount];
    case 'setMillisecondsPerBlock': return [t('出块间隔','Block interval'),amount];
    case 'blockAccount': return [t('屏蔽账户','Block account'),value];
    case 'unblockAccount': return [t('取消屏蔽','Unblock account'),value];
    case 'designateAsRole': {
      const role = {4:'StateValidator',8:'Oracle',16:'NeoFSAlphabetNode',32:'P2PNotary'}[value];
      return [t('指定角色','Designate role'),(role ?? value)+' · '+fmt(second.length)+t(' 个公钥',' keys')];
    }
    default: return [method,JSON.stringify(args)];
  }
}

function rotation(call) {
  const diff = keyRotation(call);
  if (!diff) return '';
  const list = (label,keys) => keys.map(key=>`<div class="council-member"><small>${label}</small>${copy(key)}</div>`).join('');
  const scheduled = Array.isArray(call.scheduled_keys)
    ? note(t('链上已安排下一块更换名单，请同时核对这次交接。下方增减以当前区块为准。',
        'A replacement is scheduled for the next block. Compare the handoff as well as the changes from the current block.'),'warn') +
      `<details><summary>${t('下一块角色公钥','Keys for the next block')} · ${fmt(call.scheduled_keys.length)}</summary>
        ${list(t('已安排','Scheduled'),call.scheduled_keys)}</details>` : '';
  if (!diff.added.length && !diff.removed.length) return scheduled;
  return scheduled + `<details><summary>${t('核对轮换公钥','Compare rotated keys')}</summary>
    ${list(t('移除','Remove'),diff.removed)}${list(t('新增','Add'),diff.added)}</details>`;
}

function changes(calls, height) {
  return '<div class="council-changes">'+calls.map((call,i)=>{
    const [label, value] = impact(call);
    return `<div><span>${i+1} · ${esc(label)}</span><strong>${esc(value)}</strong>
      <small>${esc(presentBaseline(call))}</small><code>${esc(call.method)}</code>
      ${serviceHandover(call,height)}${rotation(call)}</div>`;
  }).join('')+'</div>';
}

function members(tx) {
  const verified = new Set(tx.verified_signers);
  return `<details><summary>${t('委员会公钥','Committee public keys')} · ${fmt(tx.members.length)}</summary>
    ${tx.members.map(pk=>`<div class="council-member">${copy(pk)}
      ${pk === tx.public_key ? badge(t('本账户','This account'),'info') : ''}
      ${verified.has(pk) ? badge(t('签名已核验','Signature verified'),'ok') : ''}</div>`).join('')}</details>`;
}

function reviewHtml(tx, expires, readOnly, signals) {
  const fields = [
    [t('交易来源','Source'),badge(tx.source === 'mempool' ? t('本机交易池','Local mempool') : origin(tx.request_id),'info')],
    [hash,copy(tx.hash)],[t('网络魔数','Network magic'),esc(tx.network_magic)],
    [t('当前高度','Current height'),fmt(tx.block_height)],[t('截止区块高度','Valid until block'),fmt(tx.valid_until_block)],
    [t('委员会地址','Committee address'),copy(tx.committee_address)],
    ...(readOnly ? [] : [[t('签名账户','Signer'),copy(tx.signer_address)],[key,copy(tx.public_key)]]),
    [count,signatures(tx)],
    [t('签名范围','Scope'),esc(tx.scope)],['Nonce',esc(tx.nonce)],
    [t('系统费','System fee'),gas(tx.system_fee)+' GAS'],[t('网络费','Network fee'),gas(tx.network_fee)+' GAS'],
    [t('最低网络费','Minimum network fee'),gas(tx.min_network_fee)+' GAS'],
    readOnly ? [t('总费用','Total fees'),gas(tx.total_fees)+' GAS']
      : [t('总费用 / 上限','Total fees / limit'),gas(tx.total_fees)+' / '+gas(tx.max_fees)+' GAS'],
    [t('本地试运行','Local simulation'),esc(tx.simulation.vmstate)+' · '+gas(tx.simulation.gasconsumed)+' GAS'],
    [t('签名输入 · Hex（小端网络魔数 + 交易哈希）','Signing input · Hex (little-endian network magic + transaction hash)'),copy(tx.commitment)],
  ];
  const calls = tx.calls.map((call,index) => pairs([
    ['#'+(index+1)+' · '+t('合约','Contract'),copy(call.contract)],
    [t('方法','Method'),esc(call.method)],
    [t('调用标志','Call flags'),esc(call.flags)],
    [t('参数','Arguments'),`<pre>${esc(JSON.stringify(call.arguments,null,2))}</pre>`],
  ])).join('');
  const mode = readOnly ? note(t('只读解析不会访问钱包、签名、提交或广播。','Read-only inspection never opens a wallet, signs, submits or broadcasts.')) : '';
  const facts = `<div data-review-start tabindex="-1">${mode}${changes(tx.calls,tx.block_height)}
    <small>${t('各项均与同一已提交区块比较','Each call is compared with the same committed block')} · H${fmt(tx.block_height)}</small>
    ${governanceReview(tx,signals)}${pairs(fields)}</div>` +
    members(tx) + section(t('合约调用','Contract calls'),calls) +
    raw(t('区块哈希','Block hash'),tx.block_hash) + raw(t('委员会脚本哈希','Committee script hash'),tx.committee_hash) +
    raw(t('交易脚本','Script'),tx.script) + raw(t('未签名交易 · Hex','Unsigned transaction · Hex'),tx.unsigned_tx);
  if (readOnly) return facts;
  return facts + note(t('仅在本机签名。审批有效期至 ','Sign locally only. Approval expires at ')+when(expires,true),'warn') +
    field(t('钱包密码','Wallet password'),password('wallet_password')) +
    field(t('全新动态验证码','Fresh authenticator code'),otp(),otpHint()) +
    `<label class="consent"><input required type="checkbox">${t('已核对网络、委员会、合约调用、费用、有效期和交易哈希。',
      'I checked the network, committee, calls, fees, expiry and transaction hash.')}</label>`;
}

// Browsers can refuse clipboard writes. Only expose the long text on demand
// and keep it out of the optional Neo3Scan submission form's data.
const selectText = t('选中文本以手动复制','Select for manual copy');
function handoff(label,value,format) {
  const id = format === 'JSON' ? 'council-context' : 'council-bytes';
  return [label,`<div class="council-handoff">${copy(value,format)}
    <button type="button" class="text" data-council-select aria-controls="${id}" aria-expanded="false">${selectText}</button>
    <textarea id="${id}" class="mono" aria-label="${esc(label)} · ${format}" rows="5" wrap="soft" readonly hidden
      spellcheck="false" autocomplete="off" autocapitalize="off"></textarea></div>`];
}
on(document,'click','[data-council-select]',button=>{
  const group = button.closest('.council-handoff'), field = $('textarea',group);
  const show = field.hidden;
  field.value = show ? $('[data-copy]',group).dataset.copy : '';
  field.hidden = !show;
  button.setAttribute('aria-expanded',String(show));
  button.textContent = show ? t('隐藏文本','Hide text') : selectText;
  if (show) {
    field.focus();
    field.select();
  }
});

function receipt(signed) {
  const tx = signed.transaction;
  const fromSite = tx.source === 'neo3scan';
  const fields = [
    [t('交易来源','Source'),badge(origin(tx.request_id),'info')],[hash,copy(tx.hash)],
    [fromSite ? t('本地副本签名数 / 门槛','Local copy · signatures / threshold') : count,signatures(tx)],
    [t('签名账户','Signer'),copy(signed.signer_address)],
    [key,copy(signed.public_key)],[t('签名','Signature'),copy(signed.signature)],
    handoff(t('合并后的上下文','Merged context'),JSON.stringify(signed.context),'JSON'),
  ];
  if (signed.complete && signed.raw_transaction) fields.push(handoff(t('完整交易','Signed transaction'),signed.raw_transaction,'Base64'));
  if (!signed.complete && signed.partial_transaction) fields.push(handoff(t('部分签名交易','Partially signed transaction'),signed.partial_transaction,'Base64'));
  return `<div data-review-start tabindex="-1">${pairs(fields)}</div>` +
    members(tx) + outcomeCheck(tx.hash,tx.network_magic) + (signed.complete ? explorerLink(tx.hash) : '') +
    (fromSite ? note(t('站点可能已收到其他签名。请勿广播部分签名交易。可在提案页单独查询站点进度。',
      'The site may have received other signatures. Do not broadcast a partial transaction. Check site progress separately on the proposal page.')) :
    !signed.complete ? note(t('未达签名门槛，不可广播。将合并后的上下文交给下一位签名人。',
    'Below threshold. Do not broadcast. Share the merged context with the next signer.'),'warn') : '') +
    raw(t('本次签名成员的调用脚本 · Hex','This member’s invocation script · Hex'),signed.invocation_script) +
    raw(t('本次签名成员的验证脚本 · Hex','This member’s verification script · Hex'),signed.verification_script) +
    note(t('多签交接请复制合并后的上下文或交易。请妥善保管签名。关闭后清除本次显示。',
      'For multisig handoff, copy the merged context or transaction. Keep this signature private. Closing the dialog clears this result.'));
}

const outcomes = {
  submitted:t('Neo3Scan 已确认收到签名。本节点未广播交易。','Neo3Scan acknowledged the signature. This node did not broadcast the transaction.'),
  duplicate:t('已有此成员的签名，请到 Neo3Scan 核对。不要重复提交。','A signature already exists for this member. Check Neo3Scan. Do not resubmit.'),
  manual:t('需在 Neo3Scan 原提案页手动操作。请先核对提案，再复制签名。','Neo3Scan requires the original proposal page. Verify it before copying the signature.'),
  rejected:t('Neo3Scan 拒绝了本次提交，请在原提案页核对交易与签名身份。','Neo3Scan rejected the submission. Check the transaction and signer on the original page.'),
  unknown:t('无法确认提交结果，请先到 Neo3Scan 原提案页核对签名，勿重试。','Delivery is uncertain. Check the signature on the original Neo3Scan page. Do not retry.'),
};

async function result(sessionId, signed, fromSite) {
  const ticket = fromSite && signed.submission_ticket;
  const message = t('显示超时。请先核对原交易哈希，不要重复签名。','Display timed out. Check the original transaction hash before signing again.');
  const label = t('提交签名至 Neo3Scan','Submit signature to Neo3Scan');
  const step = ticket && S.session.otp_for_all_changes;
  const submit = await showOnce(sessionId,t('已签名，未提交，未广播','Signed locally · Not submitted or broadcast'),() =>
    receipt(signed) + (ticket ? note(t('五分钟内可单独提交签名至 www.neo3scan.com。此操作会将签名、公钥、地址和见证脚本交给该站点。也可直接关闭。',
      'For five minutes you can send the signature, public key, address and witness scripts to www.neo3scan.com. You can also close without sending.'),'warn') +
      (step ? field(t('新的动态验证码','New authenticator code'),otp(),otpHint()) : '') +
      `<label class="consent"><input required type="checkbox">${t('同意向 Neo3Scan 提交此签名。','I authorize sending this signature to Neo3Scan.')}</label>` :
      fromSite ? note(t('没有提交票据。请到 Neo3Scan 原提案页核对并手动处理。','No ticket is available. Review the original Neo3Scan page to proceed manually.'),'warn') : ''),
    message,ticket ? label : '');
  if (!ticket || !submit || S.session?.session_id !== sessionId) return;
  let outcome = t('节点状态或权限已变化，本次未提交。请在原提案页核对。','Node status or permissions changed. No submission was made. Check the original proposal.');
  let accepted = false;
  if (site() && signable()) {
    outcome = outcomes.unknown;
    try {
      const response = await api('/council','POST',{action:'submit',ticket},step ? {'x-neo-otp':submit.get('otp')} : {});
      if (response?.request_id === signed.transaction.request_id && Object.hasOwn(outcomes,response.status)) {
        outcome = outcomes[response.status];
        accepted = response.status === 'submitted';
      }
    } catch (error) {
      // The node may already have delivered the signature. Never repeat a POST.
      if ([401,403].includes(error.status)) outcome = t('本机未授权提交。请核对会话和动态验证码，并到原站核对签名。','Submission was not authorized. Check your session, code and the signature on Neo3Scan.');
      else if (error.status === 400 && ['Council ticket expired or replaced','missing, expired or already used submission ticket',
        'delivery ticket expired during review. No signature submitted'].includes(error.message))
        outcome = t('提交票据已失效。请先在 Neo3Scan 原提案页核对签名，勿重复提交。','The submission ticket is no longer valid. Check the original Neo3Scan proposal. Do not resubmit.');
    }
  }
  await showOnce(sessionId,label,() => note(outcome,accepted ? 'ok' : 'warn') + receipt(signed),outcome);
}

// Only the local hash and the node's revision may cross the pool boundary.
// No path from this view opens a signing or submission dialog.
export function inspectPendingCouncil(item, current, signal) {
  return reviewTransaction({source:'mempool',hash:item.hash,review_revision:item.review_revision},current,null,true,signal);
}

async function reviewTransaction(body, current, afterSigning, readOnly, signal) {
  const sessionId = S.session?.session_id;
  const fromSite = body.source === 'neo3scan';
  const fromPool = body.source === 'mempool';
  const expectedId = fromSite ? Number(body.proposal.id) : null;
  const valid = () => sessionId && S.session?.session_id === sessionId && current() &&
    (fromPool ? readOnly && S.overview && !stale(S.overview) : readOnly ? inspectable() : signable());
  if (!valid()) throw new Error(unavailable);
  const preview = fromPool
    ? await councilPost('/council/inspect-pending',{hash:body.hash,review_revision:body.review_revision})
    : await councilPost(readOnly ? '/council/inspect' : '/signing/preview',body);
  if (!valid()) return toast(unavailable,true);
  const tx = preview?.transaction;
  const correctMode = readOnly
    ? preview?.read_only === true && preview.review_id && !preview.challenge
    : tx?.public_key && preview?.challenge && !preview.read_only;
  if (!correctMode || tx?.kind !== 'council' || !tx.hash || !tx.commitment ||
      tx.network_magic !== Number(S.overview.snapshot.network_magic) || (tx.request_id ?? null) !== expectedId ||
      tx.source !== (fromPool ? 'mempool' : fromSite ? 'neo3scan' : 'manual') ||
      (fromPool && (tx.hash !== body.hash || tx.review_revision !== body.review_revision ||
        !Number.isInteger(tx.threshold) || tx.threshold < 1 || tx.signature_count !== tx.threshold)) ||
      (fromSite && txid(tx.hash) !== txid(body.proposal.params?.hash)) ||
      !tx.calls?.length || !tx.members?.length || tx.simulation?.vmstate !== 'HALT') {
    throw new Error(t('无法核对交易来源、网络或预览内容。','Cannot verify the source, network or transaction preview.'));
  }
  const confirmation = dialog(readOnly ? inspect : t('核对委员会交易','Review Council transaction'),
    reviewHtml(tx,preview.expires_at,readOnly,preview.signals),readOnly ? '' : t('仅签名','Sign only'),'danger');
  bindGovernanceReview(preview,valid,signal);
  const proof = await confirmation;
  if (readOnly) return;
  if (!valid()) throw new Error(unavailable);
  const signed = await councilPost('/signing/approve',{
    challenge:preview.challenge,wallet_password:proof.get('wallet_password'),
  },{'x-neo-otp':proof.get('otp')});
  if (S.session?.session_id !== sessionId) return;
  if (signed?.transaction?.hash !== tx.hash || signed.public_key !== tx.public_key || signed.relayed !== false ||
      signed.transaction.commitment !== tx.commitment || signed.transaction.source !== tx.source ||
      (signed.transaction.request_id ?? null) !== expectedId || !signed.context || !signed.signature) {
    throw new Error(t('无法核对签名结果，请先检查原交易。','Cannot verify the signing result. Check the original transaction first.'));
  }
  if (current()) afterSigning?.(tx);
  return result(sessionId,signed,fromSite);
}

function listed(page, signedIds) {
  const rows = page.proposals.map(p => `<div class="council-proposal">
    <strong>#${esc(p.id)} · ${esc(p.title)}</strong>
    <div class="actions">${signedIds.has(p.id) ? badge(t('本机已签名','Signed locally'),'info') :
      badge(p.status)+' '+fmt(p.signatures_collected)+' / '+fmt(p.signers_required)}
    <button type="button" data-proposal="${esc(p.id)}">${t('查看详情','View proposal')}</button></div>
    ${copy(p.hash)}</div>`);
  return section('Neo3Scan · '+page.network,rows.join('') || note(t('本页没有委员会提案。','No Council proposals on this page.')),
    page.next_offset == null ? '' : `<button type="button" data-next-page>${t('下一页','Next page')}</button>`);
}

function pending(detail) {
  return detail.status === 'PENDING' && detail.signatures?.length < detail.signers_required &&
    !detail.locked && !detail.executed &&
    detail.broadcast_at == null && detail.broadcast_tx_hash == null && !detail.metadata?.offchain_packet_only &&
    detail.metadata?.broadcast_witness == null && detail.params?.broadcast_witness == null && !!detail.params?.unsigned_tx && !!txid(detail.params.hash);
}

function proposal(detail) {
  return section(origin(detail.id),pairs([
    [t('标题','Title'),esc(detail.title)],[t('站点状态','Site status'),badge(detail.status)],
    [t('站点提供的哈希','Site-reported hash'),copy(detail.params?.hash)],
    [count,fmt(detail.signatures?.length)+' / '+fmt(detail.signers_required)],
  ]) + `<details><summary>${t('原始提案','Original proposal')} · JSON</summary><pre>${esc(JSON.stringify(detail,null,2))}</pre></details>` +
    (pending(detail) ? note(t('请以本机解码的交易预览为准，独立核对合约和参数。','Review the transaction decoded by this node and independently verify the contracts and arguments.')) +
      `<div class="actions"><button type="button" data-inspect-proposal>${inspect}</button>
        <button type="button" class="primary" data-sign-proposal>${review}</button></div>` :
      note(t('此提案当前不可签名，仅供查看。','Read only. This proposal is not open for signing.'),'warn')));
}

export function council(root) {
  let source = 'manual', page, selected, tracked, busy = false, mounted = false;
  const signedIds = new Set();
  const sources = [['manual',manual],['neo3scan','Neo3Scan']];
  const current = () => root.isConnected && councilNode();
  function permissions() {
    if (!current()) return;
    const ready = signable();
    const canInspect = inspectable();
    for (const button of root.querySelectorAll('[data-sign-proposal],#council-local [type=submit]')) button.disabled = !ready;
    for (const button of root.querySelectorAll('[data-inspect-proposal],#inspect-local')) button.disabled = !canInspect;
    const setup = $('#council-analysis',root);
    const info = reviewSetup();
    if (setup.innerHTML !== info) setup.innerHTML = info;
    setup.hidden = !info || !(ready || canInspect);
    const hint = $('#council-policy',root);
    hint.hidden = ready;
    if (ready) return;
    const cap = S.overview.capabilities;
    if (stale(S.overview)) hint.innerHTML = note(t('节点状态已过期。请刷新后再签名。','Node status is stale. Refresh before signing.'),'warn');
    else if (cap.vm_simulation === false) hint.innerHTML =
      note(t('本地试运行已禁用，无法解析或签名委员会交易。请核对 RPC 的 max_gas_invoke 配置。',
        'Local simulation is disabled. Check RPC max_gas_invoke to inspect or sign Council transactions.'),'warn');
    else if (!cap.sign && cap.profile === false) hint.innerHTML =
      note(t('内置配置可只读解析。要绑定委员钱包，请先停机。没有配置文件时用 neo-node init --role council --output council.toml 创建，再用 --config council.toml --web 启动。',
        'The built-in profile allows inspection. Stop the node before wallet setup. If you have no profile, run neo-node init --role council --output council.toml and use --config council.toml --web.') +
        ' ' + checkedStart,'warn');
    else if (!cap.sign && cap.attach && cap.signers) hint.innerHTML =
      note(t('只读解析无需钱包。要签名，请在密钥与签名中检查并绑定专用 NEP-6 钱包，再到签名器 → 配置签名器绑定一个账户。',
        'Inspection needs no wallet. To sign, inspect and attach a dedicated NEP-6 wallet in Keys & signing, then bind one account under Signers → Configure signer.') +
        ' ' + signingSetup(true),'warn') +
      `<button data-go="keys">${t('密钥与签名','Keys & signing')}</button>`;
    else if (!cap.sign) hint.innerHTML =
      note(t('启动参数或 RPC 策略已限制钱包配置。请核对启动时指定的钱包和交易签名器，使用专用的委员会配置启动节点。',
        'Wallet setup is restricted by startup options or RPC policy. Check the wallet and signer settings at startup and use a dedicated Council profile.'),'warn');
    else hint.innerHTML =
      note(t('本次启动已启用 --admin-signing。','This node started with --admin-signing.') + ' ' + signingGrant,'warn') +
      `<button data-go="access" data-arg="otp">${t('检查授权','Check permissions')}</button>`;
  }
  function choose(id) {
    if (!current() || (id !== 'manual' && !site())) return;
    source = id;
    $('#council-sources',root).innerHTML = site() ? tabs(sources,source) : '';
    $('#council-manual',root).hidden = source !== 'manual';
    $('#council-site',root).hidden = source !== 'neo3scan';
  }
  function refresh() {
    if (!current()) return;
    if (!mounted) {
      mounted = true;
      root.innerHTML = `<div id="council-sources"></div><div id="council-policy"></div><div id="council-analysis" hidden></div>
        <div id="council-manual">${section(t('委员会交易体','Council transaction'),
          `<form data-guard id="council-local" autocomplete="off">
            ${field(t('交易体或多签上下文','Transaction or multisig context'),'<textarea name="payload" required spellcheck="false" rows="7" class="mono"></textarea>',
              t('粘贴十六进制、Base64 或标准 N3 交易 JSON，也可使用多签上下文 JSON。无需提案编号。',
                'Paste hex, Base64, standard N3 transaction JSON or multisig context JSON. No proposal ID is needed.'))}
            <footer><span>${t('仅本机处理，不访问 Neo3Scan。','Local only. No Neo3Scan requests.')}</span>
            <div class="actions"><button type="button" id="inspect-local">${inspect}</button>
            <button type="submit" class="primary">${review}</button></div></footer></form>`,
          badge(t('手动输入','Manual input'),'info'))}</div>
        <div id="council-site" hidden>${section(t('从 Neo3Scan 加载','Load from Neo3Scan'),
          note(t('点击加载或查看详情时，节点会访问 www.neo3scan.com。签名后可单独决定是否提交。',
            'Loading a list or proposal contacts www.neo3scan.com. Submission is a separate choice after signing.')),
          `<button type="button" data-load-proposals>${t('加载提案','Load proposals')}</button>`)}
          <div id="council-detail" tabindex="-1"></div><div id="council-list"></div></div>
        <div id="council-last"></div>`;
      choose('manual');
    }
    permissions();
  }
  function once(action) {
    return async element => {
      if (!current() || busy) return;
      busy = true;
      try { await action(element); }
      finally { busy = false; }
    };
  }
  on(root,'click','[data-tab]',once(button => choose(button.dataset.tab)));
  // Keep only the reviewed unsigned identity on this page. The website
  // can update its own progress without overwriting this ledger lookup.
  function remember(tx) {
    const check = outcomeCheck(tx.hash,tx.network_magic);
    $('#council-last',root).innerHTML = check ? section(t('上次本机签名','Last local signature'),
      pairs([[hash,copy(tx.hash)],[t('网络魔数','Network magic'),esc(tx.network_magic)]]) + check +
      note(t('交易哈希不含见证。查询结果不能证明某一份签名被采用。',
        'The transaction ID excludes witnesses. Inclusion does not identify which signatures were used.'))) : '';
  }
  function manualReview(form, readOnly) {
    if (source !== 'manual') return;
    const payload = form.elements.payload.value;
    return reviewTransaction({kind:'council',payload},() => current() && form.elements.payload.value === payload,tx => {
      remember(tx);
      form.reset();
      root.dispatchEvent(new Event('saved',{bubbles:true}));
    },readOnly);
  }
  on(root,'submit','#council-local',once(form => manualReview(form,false)));
  on(root,'click','#inspect-local',once(button => {
    if (button.form.reportValidity()) return manualReview(button.form,true);
  }));
  const remote = () => current() && site() && source === 'neo3scan';
  async function load(offset) {
    if (!remote() || !Number.isSafeInteger(offset)) return;
    selected = page = tracked = null;
    signedIds.clear();
    $('#council-detail',root).replaceChildren();
    $('#council-list',root).replaceChildren();
    const next = await councilPost('/council',{action:'list',offset});
    if (!remote()) return;
    page = next;
    $('#council-list',root).innerHTML = listed(page,signedIds);
  }
  on(root,'click','[data-load-proposals]',once(() => load(0)));
  on(root,'click','[data-next-page]',once(() => load(page?.next_offset)));
  on(root,'click','[data-proposal]',once(async button => {
    const id = Number(button.dataset.proposal);
    const row = page?.proposals.find(p => p.id === id);
    if (!remote() || !row) return;
    selected = tracked = null;
    const area = $('#council-detail',root);
    area.replaceChildren();
    const data = await councilPost('/council',{action:'detail',id});
    if (!remote()) return;
    if (Number(data.id) !== id || (data.params?.hash && txid(data.params.hash) !== txid(row.hash))) {
      throw new Error(t('提案编号或交易哈希已变更，请重新加载提案。','The proposal ID or transaction hash changed. Reload the list.'));
    }
    selected = data;
    area.innerHTML = proposal(data);
    permissions();
    area.focus();
  }));
  // Keep just the locally reviewed identity on the page, never the signature or ticket.
  function progress(report = '') {
    const fields = [[hash,copy(tracked.hash)],[t('网络魔数','Network magic'),esc(tracked.magic)]];
    $('#council-detail',root).innerHTML = section(origin(tracked.id),pairs(fields) + report +
      note(t('主动查询会访问 www.neo3scan.com。站点报告不能证明你的签名已被收录，也不能证明交易已在链上执行。',
        'This check contacts www.neo3scan.com. The site report is not proof of on-chain execution or receipt of your signature.')),
      `<button type="button" data-check-proposal>${t('查询 Neo3Scan 进度','Check Neo3Scan progress')}</button>`);
  }
  on(root,'click','[data-check-proposal]',once(async () => {
    if (!remote() || !tracked || S.session?.session_id !== tracked.session) return;
    const sameNetwork = () => Number(S.overview.snapshot?.network_magic) === tracked.magic;
    const unknown = note(t('无法确认原提案进度。请到原站核对，勿重复提交。','Could not confirm proposal progress. Check the original site. Do not resubmit.'),'warn');
    if (!sameNetwork()) return progress(unknown);
    progress(note(t('正在查询…','Checking…')));
    let data;
    try { data = await api('/council','POST',{action:'detail',id:tracked.id}); }
    catch { /* A failed lookup says nothing about the earlier submission. */ }
    if (!current() || S.session?.session_id !== tracked.session) return;
    const matches = remote() && sameNetwork() && data?.id === tracked.id && txid(data.params?.hash) === txid(tracked.hash) &&
      (data.network ?? data.network_mode) === tracked.network &&
      [data.network_magic,data.params?.network_magic].every(m=>m == null || m === tracked.magic) &&
      data.signers_required === tracked.threshold && Array.isArray(data.signatures) &&
      typeof data.status === 'string' && data.status.trim() && data.status.length <= 32;
    progress(matches ? pairs([
      [t('站点报告状态','Site-reported status'),badge(data.status)],
      [t('站点报告签名数 / 门槛','Site-reported signatures / threshold'),fmt(data.signatures.length)+' / '+fmt(tracked.threshold)],
    ]) : unknown);
  }));
  function siteReview(readOnly) {
    if (!remote() || !selected || !pending(selected)) return;
    const proposal = selected;
    return reviewTransaction({kind:'council',source:'neo3scan',proposal},() => remote() && proposal === selected,tx => {
      selected = null;
      tracked = {id:tx.request_id,hash:tx.hash,magic:tx.network_magic,threshold:tx.threshold,
        network:page.network,session:S.session.session_id};
      signedIds.add(tracked.id);
      remember(tx);
      $('#council-list',root).innerHTML = listed(page,signedIds);
      progress();
    },readOnly);
  }
  on(root,'click','[data-sign-proposal]',once(() => siteReview(false)));
  on(root,'click','[data-inspect-proposal]',once(() => siteReview(true)));
  return {refresh,tick:permissions,expire:permissions,signingChanged:permissions};
}
