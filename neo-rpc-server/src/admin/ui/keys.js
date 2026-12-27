/* Local wallets, signer policy and reviewed transaction signing. */
import { outcomeCheck } from './outcome.js';
import {
  $, S, api, badge, change, copy, councilNode, dialog, empty, esc, explorerLink, field, fmt, gas, icon, input,
  note, on, otp, otpHint, pairs, password, row, section, select, t, table, tabs,
  toast, toggleLabel, when,
} from './base.js';
import { applied, candidateField, restart } from './config.js';
import { tokenFileHint } from './access.js';

const names = {
  wallet:t('钱包与账户','Wallet & accounts'),signers:t('签名器','Signers'),
  transfer:t('签名审批','Approve transfer'),security:t('密钥保护','Key protection'),
};
const actions = {
  create:t('新建钱包','Create wallet'),import:t('导入 NEP-2','Import NEP-2'),
  open:t('检查钱包','Inspect wallet'),attach:t('绑定到节点','Attach to node'),
  signer:t('配置签名器','Configure signer'),rotate:t('轮换 RPC 凭据','Rotate RPC credentials'),
};
const purposeNames = {
  transaction:t('普通交易','Transactions'),consensus:t('共识','Consensus'),
  oracle_response:t('预言机响应','Oracle response'),state_root:t('状态根','State root'),
};
const pathLabel = t('钱包文件路径','Wallet file path'),address = t('账户地址','Address');
const walletPass = t('钱包密码','Wallet password'), yes = t('是','Yes'), no = t('否','No');
const lockedCouncil = t('委员会钱包在启动时保持锁定，无需提供启动密码。检查钱包时请确认目标账户在 NEP-6 文件中未被锁定。',
  'A Council wallet stays locked at startup and needs no boot password. Inspect the wallet to check that the account itself is not locked in the NEP-6 file.');
const councilIdentity = t('委员会身份','Council identity');
const councilPurpose = t('委员会交易','Council transactions');
export const checkedStart = t('沿用原工作目录、已有 --config 和网络设置，保留原有的 --network 参数。已有策略时，用 --admin-policy-file 指向原文件。',
  'Keep the working directory, existing --config and network settings, including any --network option. Point --admin-policy-file at the existing policy if present.') +
  ' ' + tokenFileHint + ' ' + t('先加 --check-config 检查，通过后去掉它再启动。','Check with --check-config first. If it passes, remove that flag to start.');
export const signingGrant = t('在访问安全 → 二次验证中绑定或沿用 TOTP，勾选“允许手动签名”并保存策略。',
  'In Access security → Two-step verification, enroll or keep your TOTP authenticator, select Allow manual signing and save the policy.');
export function signingSetup(council) {
  const wallet = council ? t('不要提供委员钱包的启动密码。','Supply no startup password for the Council wallet.') :
    t('使用独立的 full 或 dev 节点、专用交易签名器和 --wallet-password-file 指定的钱包密码文件。',
      'Use a dedicated full or dev node with a transaction signer and a wallet password file supplied via --wallet-password-file.');
  return wallet + ' ' + t('启动参数加上 --web --admin-signing。','Include --web --admin-signing.') +
    ' ' + checkedStart + ' ' + signingGrant;
}
const mismatch = t('请选择与委员会身份公钥一致的可签名账户。','Select a signable account that matches the Council identity.');
const bool = v => v == null ? '—' : v ? yes : no;
const action = (id,primary = false) => `<button type="button" data-wallet="${id}" class="${primary ? 'primary' : ''}">${actions[id]}</button>`;
const notes = lines => `<ul>${lines.map(n => `<li>${esc(n)}</li>`).join('')}</ul>`;

function wallet(info) {
  const cap = S.overview.capabilities, w = info.wallet;
  const summary = w ? pairs([
    [t('钱包名称','Wallet name'),esc(w.name)],[pathLabel,copy(w.path)],
    [t('类型','Type'),esc(w.kind)],[t('账户数','Accounts'),fmt(w.account_count)],
  ]) + table([address,t('标签','Label'),t('默认','Default'),t('已锁定','Locked'),t('含密钥','Has key')],
    w.accounts.map(a => row(copy(a.address),esc(a.label || '—'),bool(a.is_default),bool(a.is_locked),bool(a.has_key)))) +
    (w.account_count > w.accounts.length ? note(t('仅显示前 50 个账户。','Only the first 50 accounts are listed.')) : '') :
    empty(t('当前没有已加载的钱包','No wallet loaded'));
  const buttons = cap.wallet ? `<div class="actions">${action('open')}${cap.attach ? action('attach') : ''}
    ${action('import')}${action('create',true)}</div>` : '';
  return section(t('节点钱包','Node wallet'),summary,buttons) +
    (councilNode() ? note(lockedCouncil) : '') +
    (cap.wallet ? note(t('只接受加密的 NEP-2 私钥。新钱包保存为 NEP-6 文件，创建后请单独备份文件和密码。',
      'Only encrypted NEP-2 keys can be imported. Back up the new NEP-6 file and its password separately.')) :
      note(t('此部署禁用了 Web 钱包管理。','Wallet administration is disabled for this deployment.'))) +
    section(t('密钥保管方式','Key custody'), notes(info.key_security.notes),badge(info.key_security.security_level));
}

function bindingsPanel(bindings) {
  if (!bindings?.total) return '';
  const rows = bindings.items.map(item => pairs([
    [t('用途','Purpose'),esc(purposeNames[item.purpose] || item.purpose)],
    [address,copy(item.address)],['Script hash',copy(item.script_hash)],
  ])).join('');
  return section(t('本地签名账户','Local signer accounts'),rows +
    note(t('按当前进程加载的账户和用途列出。账户可能仍处于锁定状态。更改配置后，重启并核对绑定。',
      'These account and purpose bindings were loaded at startup. Accounts may still be locked. Verify changes after restart.')),
    badge(fmt(bindings.items.length) + ' / ' + fmt(bindings.total)));
}

function signerInfo(s,bindings) {
  const actions = S.overview.capabilities.signers ? action('signer',true) : '';
  return section(t('签名服务','Signing service'),pairs([
    [t('运行状态','Status'),toggleLabel(s.enabled)],
    [t('默认提供方','Default provider'),esc(s.default_provider || '—')],
    [t('安全级别','Security level'),esc(s.security_level || '—')],
    [t('后端','Backend'),esc(s.backend || '—')],
    [t('策略版本','Policy version'),esc(s.policy_version || '—')],
    [t('请求超时','Request timeout'),fmt(s.request_timeout_ms) + ' ms'],
    [t('签名用途','Required purposes'),esc(s.required_purposes.join(' / ') || '—')],
  ]), actions) + bindingsPanel(bindings) + `<div class="two">${section(t('密钥提供方','Providers'),
    table([t('名称','Name'),t('类型','Type'),t('地址','Endpoint')],
      s.providers.map(p => row(esc(p.name),esc(p.kind),esc(p.endpoint || '—')))))}
    ${section(t('授权主体','Principals'),table([t('名称','Name'),t('范围','Scope'),t('状态','Status')],
      s.principals.map(p => row(esc(p.name),esc(p.scope),toggleLabel(p.enabled)))))}</div>`;
}

function protection(tee,score) {
  const labels = {
    signer_isolation:t('签名器隔离','Signer isolation'),tee_attestation:t('TEE 证明','TEE attestation'),
    storage_durability:t('存储持久性','Storage durability'),chain_sync_and_state:t('同步与状态','Chain sync & state'),
    peer_diversity:t('节点连接','Peer diversity'),
  };
  return section(t('节点检查','Node checks'),table([t('检查项','Check'),t('评分','Score'),t('依据','Evidence'),t('建议','Suggestion')],
    score.checks.map(c => row(esc(labels[c.name] || c.name),badge(c.score + ' / ' + c.max_score,c.status === 'ok' ? 'ok' : 'warn'),
      esc(c.detail),esc(c.hint || '—')))),badge(score.grade + ' · ' + score.score + ' / ' + score.max_score)) +
    section(t('可信执行环境','Trusted execution environment'),pairs([
      [t('模式','Mode'),esc(tee.mode)],[t('可用','Available'),bool(tee.available)],
      [t('隐私服务','Privacy'),toggleLabel(tee.privacy_enabled)],[t('加密模式','Encryption'),esc(tee.encryption_mode)],
      [t('允许模拟','Simulation allowed'),bool(tee.allow_simulation)],[t('已验证证明','Attestation verified'),bool(tee.attestation_verified)],
      [t('密钥已密封','Wallet sealed'),bool(tee.wallet_sealed)],
    ]) + notes(tee.notes)) +
    section(t('RPC 访问凭据','RPC access'),note(t('仅适用于保存在配置文件里的 RPC 用户名和密码。轮换后需重启并更新客户端。',
      'Applies to file-based RPC credentials. Restart the node and update clients after rotation.')),
      S.overview.capabilities.rotate ? action('rotate') : '');
}

const accountHash = /^0x[0-9a-f]{40}$/;
const signingAccount = t('签名账户','Signing account');
const inspectAgain = t('请重新检查钱包，选择未锁定且含密钥的标准签名账户。',
  'Inspect the wallet again and choose an unlocked standard signing account with a key.');
const eligible = a => a.has_key && a.is_locked === false && a.public_key_hex && accountHash.test(a.script_hash);

function accountField(view,roleKey) {
  if (view && !view.truncated) {
    const choices = view.accounts.filter(a => eligible(a) && (!roleKey || a.public_key_hex === roleKey)).map(a => [a.script_hash,
      a.address + (a.is_default ? t('（默认）',' (default)') : '')]);
    if (!choices.length) throw new Error(roleKey ? mismatch : inspectAgain);
    const selected = view.accounts.length === 1 ? choices[0][0] : '';
    const options = [['',t('请选择账户','Select an account')], ...choices];
    return field(signingAccount,select('account',options,selected,true),
      t('只列出未锁定的标准签名账户。更换文件请先检查新钱包。',
        'Lists unlocked signing accounts. Inspect a different wallet to change the file.'));
  }
  const hint = view ? t(`钱包共 ${view.total} 个账户，列表仅显示部分账户。请独立核对完整脚本哈希。`,
    `The list covers only part of the ${view.total} accounts. Verify the full script hash independently.`) :
    t('可先在“钱包与账户”中检查钱包，再从列表选择。','Inspect the wallet under Wallet & accounts to select from its list.');
  return field(signingAccount + ' · Script hash',
    input('account','','required pattern="0x[0-9a-f]{40}" maxlength="42" placeholder="0x…" spellcheck="false"'),hint);
}

function walletFields(kind,path,view,roleKey) {
  const make = ['create','import'].includes(kind), showSigner = kind === 'signer';
  const hint = t('相对路径以节点工作目录为准。','Relative to the node working directory.');
  const role = S.overview.role;
  const purpose = ({candidate:'consensus',consensus:'consensus',oracle:'oracle_response','state-validator':'state_root'})[role] || 'transaction';
  const purposes = councilNode() ? [['transaction',councilPurpose]] : Object.entries(purposeNames);
  const fixed = showSigner && view;
  return field(pathLabel,input('path',make ? '' : path,'required placeholder="./wallets/node.json" spellcheck="false"' + (fixed ? ' readonly' : '')),hint) +
    (showSigner && roleKey ? pairs([[councilIdentity,copy(roleKey)]]) : '') +
    (showSigner ? accountField(view,roleKey) : '') +
    (make ? field(t('钱包名称（可选）','Wallet name (optional)'),input('name')) : '') +
    (kind === 'import' ? field(t('NEP-2 加密私钥','Encrypted NEP-2 key'),password('nep2','required maxlength="128"')) +
      field(t('原密钥密码','Original key password'),password('key_password')) : '') +
    field(make ? t('新钱包密码','New wallet password') : walletPass,password('password',make ? 'required minlength="8"' : 'required'),
      make ? t('至少 8 个字符，请使用独立的长密码。','Use a unique long password of at least 8 characters.') : '') +
    (make ? field(t('再次输入新密码','Repeat password'),password('repeat')) : '') +
    (showSigner ? field(t('签名用途','Signing purpose'), select('purpose',purposes,purpose)) +
      field(t('最高总费用（datoshi）','Maximum total fee (datoshi)'),input('max_fee_units','10000000','required type="number" min="1" max="9007199254740991" step="1"'),
        '100,000,000 datoshi = 1 GAS') +
      field(t('签名记录路径','Signer journal path'), input('state_path','./data/signer-state.jsonl','required')) +
      note(t('保存前请核对账户和用途。外部签名器及自定义配置需在主机管理。',
        'Review the account and purpose before saving. Manage external signers and custom settings on the host.'),'warn') :
      kind === 'attach' ? note(councilNode() ? lockedCouncil : t('保存钱包路径并启用启动时解锁。密码不会写入配置，重启时需从节点的密码文件或环境变量提供。',
        'Saves the wallet path and enables unlock at startup. The password stays out of the profile. Supply it at restart from a file or the environment.'),'warn') : '');
}

function publicAccounts(accounts) {
  return accounts.map(a => pairs([[address,copy(a.address)],['Script hash',copy(a.script_hash)],
    [t('公钥','Public key'),copy(a.public_key_hex)],[t('默认','Default'),bool(a.is_default)],
    ...(a.has_key == null ? [] : [[t('含密钥','Has key'),bool(a.has_key)],[t('已锁定','Locked'),bool(a.is_locked)]])])).join('');
}

// The operation is complete. Wait only to display its result. A different
// dialog may already be open if the operator navigated during the request.
export async function showOnce(sessionId,title,render,expired,submit = '') {
  const modal = $('#modal'), until = performance.now() + 30000;
  while (sessionId && S.session?.session_id === sessionId) {
    const remaining = until - performance.now();
    if (remaining <= 0) return toast(expired,true);
    if (!modal.open) return dialog(title,render(),submit);
    await new Promise(resolve => {
      const timer = setTimeout(finish,remaining);
      function finish() {
        clearTimeout(timer);
        modal.removeEventListener('close',finish);
        resolve();
      }
      modal.addEventListener('close',finish);
    });
  }
}

async function manage(root,kind,path,current,view) {
  const title = actions[kind];
  const profile = ['attach','signer','rotate'].includes(kind) ? await api('/config') : null;
  if (!current()) return;
  if (kind === 'rotate') {
    const sessionId = S.session?.session_id;
    const result = await change('/security/rotate-rpc-credentials',{revision:profile.revision},{
      title,danger:true,confirm:note(restart + ' ' + t('新凭据只显示一次，请妥善保存。','Store the new credentials securely. They are displayed once.'),'warn')});
    if (!sessionId || S.session?.session_id !== sessionId) return;
    applied(root,result);
    return showOnce(sessionId,title,() => pairs([[t('用户名','Username'),copy(result.user)],[t('密码','Password'),copy(result.password)]]) +
      note(t('本次关闭后不再显示。','The new credentials will not be shown again.'),'warn'),
      t('RPC 凭据已轮换，等待显示超时。重启前请在主机核对配置文件并更新客户端。',
        'RPC credentials rotated. Display timed out. Check the host profile and update clients before restarting.'));
  }
  const candidate = kind === 'attach' && S.overview.role === 'candidate' ? await api('/roles') : null;
  const council = kind === 'signer' && councilNode();
  const roles = council ? await api('/roles') : null;
  if (!current()) return;
  const next = roles?.next_boot || roles?.deployment;
  if (council && next?.role !== 'council') throw new Error(t('请先在角色与服务核对下次启动身份。','Check the next deployment in Roles & services first.'));
  const roleKey = next?.role_public_key;
  const replacing = kind === 'signer' && !!profile.tree.signer_service;
  const standby = candidate ? note(t('下次启动将启用 dBFT 待命。只有公钥匹配、节点已同步且当选为验证人时，才会自动签名。请勿在其他签名节点重复使用此密钥。',
    'The next boot enables dBFT standby. Signing requires a matching key, synchronization and election. Never run another signer with this key.'),'warn') : '';
  const replace = replacing ? t('确认替换现有本地签名器配置','Replace the current local signer settings') : '';
  const proof = await dialog(title,walletFields(kind,path,view,roleKey) + (candidate ? candidateField(candidate) + standby : '') +
    (replacing ? `<label class="consent"><input type="checkbox" required> ${replace}</label>` : ''),t('继续','Continue'));
  if (proof.has('repeat') && proof.get('repeat') !== proof.get('password')) {
    throw new Error(t('两次密码不同。','The passwords do not match.'));
  }
  const body = { path:proof.get('path').trim(),password:proof.get('password') };
  if (profile) body.revision = profile.revision;
  if (proof.get('name')?.trim()) body.name = proof.get('name').trim();
  if (kind === 'import') Object.assign(body,{nep2:proof.get('nep2').trim(),key_password:proof.get('key_password')});
  if (kind === 'signer') Object.assign(body,{purposes:[council ? 'transaction' : proof.get('purpose')],
    state_path:proof.get('state_path').trim(),max_fee_units:Number(proof.get('max_fee_units'))});
  const summary = [[pathLabel,esc(body.path)]];
  if (candidate) {
    body.candidate_standby = true;
    body.role_public_key = proof.get('role_public_key');
    summary.push([t('候选人公钥','Candidate public key'),copy(body.role_public_key)]);
  }
  if (replacing) body.replace_existing = true;
  if (kind === 'signer') {
    body.account = proof.get('account');
    if (!accountHash.test(body.account)) {
      throw new Error(t('请填写完整的账户脚本哈希。','Enter the complete account script hash.'));
    }
    const selected = view?.accounts.find(a => a.script_hash === body.account);
    if (view && (view.path !== body.path || (selected ? !eligible(selected) : !view.truncated))) {
      throw new Error(inspectAgain);
    }
    if (roleKey && selected && selected.public_key_hex !== roleKey) throw new Error(mismatch);
    summary.push([signingAccount + ' · Script hash',copy(body.account)]);
    if (selected) summary.push([address,copy(selected.address)]);
    if (council) {
      const identity = roleKey || selected?.public_key_hex;
      summary.push([councilIdentity,identity ? copy(identity) : t('所选账户的公钥','Public key of the selected account')]);
    } else if (selected) summary.push([t('公钥','Public key'),copy(selected.public_key_hex)]);
    summary.push([t('用途','Purpose'),esc(council ? councilPurpose : purposeNames[body.purposes[0]])],
      [t('费用上限','Maximum fee'),gas(body.max_fee_units) + ' GAS'],[t('状态路径','Journal path'),esc(body.state_path)]);
  }
  const endpoint = { create:'wallet/create',import:'wallet/create',open:'wallet/open',attach:'wallet/attach',signer:'signers/configure' };
  const councilNotice = council ? note(t('下次启动将使用所选公钥作为委员会身份，仅可手动签署委员会交易。',
    'The selected public key will identify this Council node at its next start. It can only sign manually reviewed Council transactions.') +
    ' ' + signingSetup(true),'warn') : '';
  const result = await change('/'+endpoint[kind],body,{title,label:title,
    confirm:pairs(summary) + standby + councilNotice + (replacing ? note(replace,'warn') : '') + (profile ? note(restart,'warn') : ''),
    stillCurrent:current,danger:!!candidate || kind === 'signer'});
  if (!current()) return;
  if (profile) applied(root,result);
  const accounts = result.accounts || (result.account ? [result.account] : []);
  const total = result.account_count ?? accounts.length, truncated = total > accounts.length;
  const count = truncated ? note(t(`共 ${total} 个账户，仅显示前 ${accounts.length} 个。`,
    `Showing ${accounts.length} of ${total} accounts.`),'warn') : '';
  await dialog(title,pairs([[pathLabel,copy(body.path)]]) + count + publicAccounts(accounts) +
    (profile ? note(restart,'ok') : kind === 'open' ? note(t('检查完成。节点当前钱包保持不变。','Inspection complete. The active wallet has not changed.')) :
      note(t('已加密写入新文件。请备份钱包并离线保管密码。','Saved to a new encrypted file. Back up the wallet and keep the password offline.'),'ok')));
  // Keep only public inspection data, scoped to this page and this file.
  // The server reopens the file and verifies the exact account on save.
  const inspected = result.accounts ? {path:body.path,accounts,total,truncated} :
    view?.path === body.path ? view : null;
  return {path:body.path, inspected};
}

function transfer() {
  const enabled = S.session.signing_enabled && S.overview.capabilities.sign;
  const hint = t('只接受当前网络上单笔原生 NEO 或 GAS 转账的未签名 N3 上下文。签名后返回结果，由管理员单独决定是否广播。',
    'Supply an unsigned N3 context for one native NEO or GAS transfer on this network. The signed result is returned without broadcasting.');
  const need = S.overview.capabilities.sign ? signingGrant : signingSetup(false);
  const form = `<form id="transfer" autocomplete="off">${field(t('未签名上下文','Unsigned context'),
    '<textarea name="context" spellcheck="false" required rows="9" maxlength="65536" class="mono"></textarea>',
    'Neo.Network.P2P.Payloads.Transaction · network · data · items {}')}
    <footer><button type="submit" class="primary">${t('解析并预览','Review transfer')}</button></footer></form>`;
  return section(t('手动签署转账','Sign a transfer'),note(hint) + (enabled ? form : note(need,'warn') +
    `<button data-go="access" data-arg="otp">${icon('access')}${t('检查授权','Check permissions')}</button>`),
    toggleLabel(enabled));
}

function receipt(tx) {
  const amount = tx.decimals === 8 ? gas(tx.amount) : tx.amount;
  return pairs([
    [t('转账金额','Amount'),`<strong>${esc(amount)} ${esc(tx.asset)}</strong>`],
    [t('收款地址','Recipient'),copy(tx.to)],[t('付款地址','Sender'),copy(tx.from)],
    [t('网络魔数','Network magic'),esc(tx.network)],[t('代币合约','Token contract'),copy(tx.contract)],
    [t('网络费','Network fee'),gas(tx.network_fee)+' GAS'],[t('系统费','System fee'),gas(tx.system_fee)+' GAS'],
    [t('总费用','Total fees'),gas(tx.total_fees)+' GAS'],[t('费用上限','Fee cap'),gas(tx.max_fees)+' GAS'],
    [t('截止区块高度','Valid until block'),fmt(tx.valid_until_block)],[t('当前高度','Current height'),fmt(tx.height)],
    ['Nonce',esc(tx.nonce)],['Scope',esc(tx.scope)],[t('交易哈希','Transaction hash'),copy(tx.hash)],
  ]) + (tx.contract_recipient ? note(t('收款地址是合约，可能在收到资产时执行代码。','The recipient is a contract and may execute code on receipt.'),'warn') : '');
}

async function sign(form,current) {
  const draft = form.elements.context.value;
  let unsigned;
  try { unsigned = JSON.parse(draft); }
  catch { throw new Error(t('请提供有效的 JSON。','Enter valid JSON.')); }
  const preview = await api('/signing/preview','POST',unsigned);
  if (!current() || !form.isConnected) return;
  if (form.elements.context.value !== draft) {
    return toast(t('转账内容已修改，请重新预览。','The transfer changed. Review it again.'),true);
  }
  const proof = await dialog(t('逐项核对转账','Verify transfer details'), receipt(preview.transaction) +
    note(t('本次审批有效期至 ','Approval expires at ') + when(preview.expires_at,true),'warn') +
    field(walletPass,password('wallet_password')) + field(t('全新动态验证码','Fresh authenticator code'),otp(),otpHint()) +
    `<label class="consent"><input type="checkbox" required>${t('已核对网络、收款地址、金额、费用和交易哈希。',
       'I checked the network, recipient, amount, fees and transaction hash.')}</label>`,t('仅签名','Sign only'),'danger');
  const sessionId = S.session?.session_id;
  const signed = await api('/signing/approve','POST',{
    challenge:preview.challenge,wallet_password:proof.get('wallet_password'),
  },{'x-neo-otp':proof.get('otp')});
  if (!sessionId || S.session?.session_id !== sessionId) return;
  if (signed.relayed !== false || signed.transaction?.hash !== preview.transaction.hash || !signed.context) {
    throw new Error(t('无法核对签名结果。','Unable to verify the signing response.'));
  }
  // An approval already submitted still needs its one-time result.
  if (form.elements.context.value === draft) form.reset();
  return showOnce(sessionId,t('已签名，未广播','Signed, not broadcast'),() =>
    note(t('此结果可用于广播，请谨慎保管。关闭后将清除显示。','This output can authorize a transfer. Keep it private. It is cleared on close.'),'warn') +
    `<div class="hash-box">${copy(JSON.stringify(signed.context))}</div>` + outcomeCheck(signed.transaction.hash) + explorerLink(signed.transaction.hash),
    t('已签名，未广播。等待显示超时，请按原交易哈希核对状态，避免重复签名。',
      'Signed without broadcasting. Display timed out. Check the original transaction hash before signing again.'));
}

export function keys(root,arg) {
  let active = Object.hasOwn(names,arg) ? arg : 'wallet', path = '', version = 0, inspected = null;
  function currentView() {
    const id = version;
    return () => root.isConnected && id === version;
  }
  async function refresh() {
    const current = ++version;
    const items = Object.entries(names).filter(([id]) => id !== 'transfer' || !councilNode());
    if (!items.some(([id]) => active === id)) active = 'wallet';
    let content;
    if (active === 'wallet') {
      const info = await api('/keys');
      if (current !== version || !root.isConnected) return;
      path ||= info.wallet?.path || '';
      content = wallet(info);
    } else if (active === 'signers') {
      const report = await api('/signers');
      if (current !== version || !root.isConnected) return;
      const local = report.enabled && report.providers.some(p => p.kind === 'local-nep6');
      content = signerInfo(report,local ? (await api('/roles')).local_signer_bindings : null);
    }
    else if (active === 'security') content = protection(await api('/tee'),await api('/security/scorecard'));
    else content = transfer();
    if (current === version && root.isConnected) root.innerHTML = tabs(items,active) + content;
  }
  on(root,'click','[data-tab]',async b => { active = b.dataset.tab; await refresh(); });
  on(root,'click','[data-wallet]',async b => {
    const current = currentView();
    const chosen = await manage(root,b.dataset.wallet,path,current,inspected);
    if (current() && chosen) ({path,inspected} = chosen);
  });
  on(root,'submit','#transfer',form => {
    if (!councilNode()) return sign(form,currentView());
  });
  return {refresh,signingChanged() { if (active === 'transfer') refresh(); }};
}
