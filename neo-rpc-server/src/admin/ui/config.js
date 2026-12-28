/* Profile editing and deployment reports. Mutations require a restart. */
import {
  $, S, api, badge, change, check, copy, dialog, empty, esc, field, fmt, icon, input,
  note, on, pairs, row, section, select, stale, t, table, toast, toggleLabel,
} from './base.js';
import { initialSyncHint, roundProgress } from './consensus.js';

export const profileRequired = () => note(t(
  '当前使用内置配置。用 neo-node init 的 --role 指定当前角色，--output 指定新文件。保留工作目录、原网络参数和 --web，使用 --config 加载新文件。如果已有访问策略，用 --admin-policy-file 指向原文件。先用 --check-config 检查，通过后去掉它再启动。',
  'This node uses a built-in profile. Run neo-node init with --role for the current role and --output for a new file. Keep the working directory, network options and --web. Load the file with --config and keep any existing policy with --admin-policy-file. Check with --check-config first, then remove it to start.'));
export const restart = t('配置将在下次启动时生效，命令行覆盖项优先。','Changes take effect at restart. CLI overrides take precedence.');
export const saved = root => root.dispatchEvent(new Event('saved',{bubbles:true}));
export function applied(root,result) {
  saved(root);
  toast(t('已保存。重启后生效。备份文件 ','Saved for restart. Backup ') + (result.backup || '—'));
}
const yesNo = [[true,t('开启','On')],[false,t('关闭','Off')]];
const renderValue = value => typeof value === 'string' ? value : JSON.stringify(value);

function configRow(key, entry, id) {
  let control;
  if (!entry.editable) control = `<code>${esc(renderValue(entry.value))}</code>${badge(t('只读','Read only'))}`;
  else if (entry.type === 'boolean') control = select('value',yesNo,entry.value);
  else if (entry.type === 'array' || (entry.type === 'string' && entry.value.includes('\n'))) {
    control = `<textarea name="value" rows="3" spellcheck="false">${esc(renderValue(entry.value))}</textarea>`;
  } else control = input('value',entry.value,entry.type === 'integer' ? 'type="number" required step="1"' :
    entry.type === 'float' ? 'type="number" required step="any"' : 'spellcheck="false"');
  return `<div data-id="${id}" class="setting-row"><label><span><code>${esc(key)}</code>
    <small>${esc(entry.type)}${entry.type === 'array' ? ' · JSON' : ''}</small></span>${control}</label>
    ${entry.editable ? `<button type="button" class="text" data-remove>${t('移除','Remove')}</button>` : ''}</div>`;
}

function parseField(control, type) {
  if (type === 'boolean') return control.value === 'true';
  if (type === 'string') return control.value;
  if (type === 'array') {
    const values = JSON.parse(control.value);
    if (!Array.isArray(values) || values.some(v => !['string','boolean','number'].includes(typeof v) ||
        typeof v === 'number' && (!Number.isFinite(v) || Number.isInteger(v) && !Number.isSafeInteger(v)))) {
      throw new Error(t('请填写 JSON 标量数组。','Enter a JSON array of scalars.'));
    }
    return values;
  }
  if (!Number.isFinite(control.valueAsNumber) || type === 'integer' && !Number.isSafeInteger(control.valueAsNumber)) {
    throw new Error(t('数值超出安全范围。','Number outside the safe range.'));
  }
  return control.valueAsNumber;
}

export function config(root) {
  let view, entries, current, draft = 0;
  const changed = new Set();
  function count() {
    $('#edits',root).textContent = t(`已修改 ${changed.size} 项`, `${changed.size} changes`);
    $('#apply',root).disabled = !changed.size;
    if (!changed.size) saved(root);
  }
  function draw() {
    draft++;
    entries = [];
    changed.clear();
    if (!view.configured) { root.innerHTML = profileRequired(); return; }
    const sections = Object.entries(view.tree).filter(([,items]) => Object.keys(items).length);
    if (!sections.some(([name]) => name === current)) current = sections[0]?.[0];
    const menu = sections.map(([name]) =>
      `<button type="button" data-cfg-section="${esc(name)}" aria-pressed="${current === name}">${esc(name)}</button>`).join('');
    const content = sections.map(([name,items]) =>
      `<div data-section="${esc(name)}" ${current === name ? '' : 'hidden'}><header><h2>${esc(name)}</h2>
      <button type="button" class="text" data-revert-section="${esc(name)}">${t('还原本节','Revert section')}</button></header>` +
      Object.entries(items).map(([key,entry]) => {
        const id = entries.push({table:name,key,...entry}) - 1;
        return configRow(key,entry,id);
      }).join('') + '</div>').join('');
    root.innerHTML = `<form class="panel" id="editor" data-guard autocomplete="off"><header>
      <h2>${t('节点配置文件','Node profile')}</h2>${copy(view.path)}
      <button type="button" id="masked">${t('查看脱敏 TOML','Masked TOML')}</button></header>
      <p class="muted">${restart}</p>
      ${content ? `<div class="editor"><div class="section-list">${menu}</div><div>${content}</div></div>` :
        empty(t('没有可显示的配置项。可通过角色与服务页面添加设置。','No fields in this profile. Use Roles & services to configure services.'))}
      <footer><span id="edits"></span><div class="spacer"></div>
      <button type="button" id="reset">${t('全部还原','Revert all')}</button>
      <button type="submit" id="apply" class="primary">${t('预检并核对','Review changes')}</button></footer></form>`;
    count();
  }

  async function refresh() {
    const before = draft, next = await api('/config');
    if (!root.isConnected || before !== draft) return;
    view = next;
    draw();
  }
  on(root,'click','[data-cfg-section]',button => {
    current = button.dataset.cfgSection;
    for (const section of root.querySelectorAll('[data-section]')) section.hidden = section.dataset.section !== current;
    for (const b of root.querySelectorAll('[data-cfg-section]')) b.setAttribute('aria-pressed',String(b === button));
  });
  on(root,'click','#masked',() => dialog(t('脱敏配置','Masked profile'),`<pre>${esc(view.raw_masked)}</pre>`));
  on(root,'click','#reset',draw);
  on(root,'click','[data-revert-section]',button => {
    draft++;
    for (const row of button.closest('[data-section]').querySelectorAll('[data-id]')) {
      const id = Number(row.dataset.id);
      row.outerHTML = configRow(entries[id].key,entries[id],id);
      changed.delete(id);
    }
    count();
  });
  on(root,'click','[data-remove]',button => {
    const row = button.closest('[data-id]'), control = $('[name=value]',row);
    control.disabled = !control.disabled;
    button.textContent = control.disabled ? t('撤销','Undo') : t('移除','Remove');
    control.dispatchEvent(new Event('input',{bubbles:true}));
  });
  on(root,'input','[data-id]',row => {
    draft++;
    const id = Number(row.dataset.id), control = $('[name=value]',row);
    const dirty = control.disabled || control.value !== renderValue(entries[id].value);
    row.classList.toggle('changed',dirty);
    if (dirty) changed.add(id); else changed.delete(id);
    count();
  });
  on(root,'submit','#editor',async form => {
    if (!changed.size) return;
    const submitted = draft;
    const changes = [], rows = [];
    for (const id of changed) {
      const field = entries[id], control = $(`[data-id="${id}"] [name=value]`,root);
      const value = control.disabled ? null : parseField(control,field.type);
      changes.push({table:field.table,key:field.key,value});
      rows.push([field.table + '.' + field.key,
        `<s>${esc(renderValue(field.value))}</s> ${icon('arrow')} <b>${esc(value == null ? t('移除','Remove') : renderValue(value))}</b>`]);
    }
    const patch = {changes,revision:view.revision};
    await api('/config/preview','POST',patch);
    if (!form.isConnected) return;
    if (draft !== submitted) {
      return toast(t('配置已修改，请重新预检。','The profile changed. Review it again.'),true);
    }
    form.inert = true;
    try {
      const result = await change('/config',patch,{method:'PUT',title:t('预检通过，核对修改','Validation passed. Review changes'),
        label:t('保存配置','Save profile'),confirm:pairs(rows) + note(restart,'warn')});
      if (!form.isConnected) return;
      applied(root,result);
      await refresh();
    } finally { form.inert = false; }
  });
  return { refresh };
}

const labels = {
  consensus:t('共识服务','Consensus'), oracle:t('预言机','Oracle'),
  state_service:t('状态服务','State service'), rpc:'JSON-RPC', p2p:'P2P',
  mempool:t('交易池','Mempool'), signer_service:t('签名服务','Signer service'),
  ai_agent:t('AI 助手','AI assistant'),
};
const settings = {
  rpc:['enabled','port','max_connections','max_batch_size','max_requests_per_second','rate_limit_burst','admission_requests_per_second','admission_burst'],
  p2p:['listen_port','min_desired_connections','max_connections','max_connections_per_address','enable_compression'],
  mempool:['max_transactions','max_transactions_per_sender','rebroadcast_interval_secs'],
  consensus:['enabled','auto_start','auto_recover','min_sync_peers'],
  oracle:['enabled','auto_start','nodes','max_task_timeout','max_oracle_timeout','neofs.endpoint','neofs.timeout','neofs.auto_sign_bearer'],
  state_service:['enabled','full_state','auto_verify'],
  signer_service:['enabled'],
  ai_agent:['enabled'],
};
const fields = {
  enabled:t('启用服务','Enabled'), auto_start:t('自动启动','Auto-start'),
  auto_recover:t('自动恢复 dBFT','Automatic dBFT recovery'),
  min_sync_peers:t('签名前最少同步节点数','Minimum synced peers before signing'),
  nodes:t('预言机节点，每行一个','Oracle nodes, one per line'),
  max_task_timeout:t('任务超时','Task timeout'),max_oracle_timeout:t('预言机超时','Oracle timeout'),
  'neofs.endpoint':t('NeoFS 服务地址','NeoFS endpoint'),'neofs.timeout':t('NeoFS 超时','NeoFS timeout'),
  'neofs.auto_sign_bearer':t('自动签署 NeoFS 令牌','Automatically sign NeoFS bearer'),
  full_state:t('保留完整状态','Retain full state'),auto_verify:t('自动验证状态根','Verify state roots'),
  port:t('RPC 端口','RPC port'),max_connections:t('最大连接数','Maximum connections'),
  max_batch_size:t('批量请求上限','Batch size limit'),max_requests_per_second:t('每秒请求数','Requests per second'),
  rate_limit_burst:t('突发请求数','Burst capacity'),admission_requests_per_second:t('准入请求速率','Admission requests per second'),
  admission_burst:t('准入突发请求数','Admission burst'),listen_port:t('监听端口','Listen port'),
  max_connections_per_address:t('每个地址的连接上限','Connections per address'),
  min_desired_connections:t('目标最小连接数','Minimum desired connections'),
  enable_compression:t('压缩数据','Compression'),max_transactions:t('交易容量','Transaction capacity'),
  max_transactions_per_sender:t('单个发送方交易上限','Limit per sender'),
  rebroadcast_interval_secs:t('重播间隔（秒，0 表示关闭）','Rebroadcast interval (seconds, 0 disables)'),
};
const booleans = new Set(['enabled','auto_start','auto_recover','auto_verify','full_state','neofs.auto_sign_bearer','enable_compression']);
const runtimeFields = {
  observed_height:t('观测高度','Observed height'),registered:t('已注册','Registered'),votes:t('票数','Votes'),
  committee:t('委员会成员','Committee member'),committee_count:t('委员会人数','Committee size'),
  validator_for_next_block:t('下一块验证人','Next validator'),validator_count:t('验证人数量','Validator count'),
  dbft_running:'dBFT', signing_height:t('签名高度','Signing height'), designated:t('已获指定','Designated'),
  designated_count:t('指定节点数','Designated nodes'), worker_running:t('后台任务运行中','Worker running'),
  service_active:t('服务就绪','Service ready'),
  designation_height:t('指定名单查询高度','Designation height'),
  required_signatures:t('签名门槛','Required signatures'),
  indexes_caught_up:t('索引已追平','Indexes caught up'),
  application_logs_height:t('应用日志高度','Log index height'), tokens_tracker_height:t('代币索引高度','Token index height'),
};
const oracleFields = {
  endpoints:t('出站协作地址数','Outbound endpoints'), in_flight:t('处理中','In flight'),
  pending:t('待聚合响应','Pending responses'), submissions_received:t('已接收入站提交','Inbound submissions'),
  peer_acks:t('对端确认次数','Peer acknowledgements'), peer_failures:t('未获确认次数','Unacknowledged attempts'),
  relay_queued:t('已提交本地预检','Queued for verification'),
  relay_errors:t('提交队列失败','Queue errors'),
  admitted:t('本地验证通过','Admitted locally'), already_known:t('本地已有','Already known'),
  not_admitted:t('未通过本地验证','Not admitted'), unconfirmed:t('未收到验证结果','No verdict received'),
  last_rejection:t('最近一次拒收原因','Last rejection'),
  retries_queued:t('已重试本地验证','Local retries queued'),
};
const votingFields = {
  signing_error:t('签名异常','Signing error'),
  synchronized:t('已完成同步','Synchronized'),pending:t('待验证的状态根数','Pending roots'),
  local_root:t('本轮本地根高度','Local root for current round'),
  last_vote:t('上次投票高度','Last vote height'),last_announcement:t('上次提交高度','Last submission height'),
  last_validated:t('已验证的状态根高度','Validated root height'),
};
const lifecycle = {
  running:t('运行中','Running'),starting:t('启动中','Starting'),validating:t('参与共识','Validating'),
  observer:t('观察中','Observing'),elected_observer:t('已当选，仅观察','Elected observer'),
  committee_member:t('委员会成员','Committee member'),
  standby:t('候选待命','Standby'),waiting_for_round:t('等待下一轮','Waiting for round'),
  signer_unavailable:t('签名器不可用','Signer unavailable'),
  synchronizing:t('同步中','Synchronizing'),signing_error:t('签名暂时停用','Signing suspended'),
  waiting_for_designation:t('等待链上指定','Awaiting designation'),indexing:t('建立索引中','Indexing'),
  inactive:t('未激活','Inactive'),stopped:t('已停止','Stopped'),unavailable:t('暂不可用','Unavailable'),
};
export function roleLabel(state) {
  return Object.hasOwn(lifecycle,state) ? lifecycle[state] : t('未确认','Unknown');
}
// The actor's initial peer sample is independent of the health probe's peer threshold.
export function initialPeerWait(live) {
  const tip = S.overview?.snapshot;
  if (!live || !['candidate','consensus'].includes(live.role) || live.role !== S.overview?.role ||
      live.state !== 'waiting_for_round' || live.dbft_running !== true || live.ready !== false ||
      live.signing_height !== null || !Number.isSafeInteger(live.observed_height) ||
      live.observed_height < 0 || live.observed_height >= 0xffffffff || live.observed_height !== tip?.block_height ||
      tip.header_lag !== 0 || tip.fast_sync !== false) return '';
  const hint = initialSyncHint(live);
  return hint ? note(hint,'warn') : '';
}
const display = value => value == null ? '—' : typeof value === 'boolean'
  ? badge(value ? t('是','Yes') : t('否','No'),value ? 'ok' : '') : esc(String(value));

const recoveryStates = {
  starting:t('共识任务启动中','Consensus worker starting'),
  healthy:t('心跳正常','Heartbeat current'),
  disconnected:t('对等连接中断，请核对种子节点与网络。','Peers disconnected. Check seeds and connectivity.'),
  stalled:t('高度停滞，请对照其他节点的账本和共识轮次。','Height stalled. Compare peer heights and rounds.'),
  unresponsive:t('共识任务无响应，请核对心跳与日志。','Consensus worker unresponsive. Check its heartbeat and logs.'),
  backoff:t('等待重试','Waiting to retry'),
  restarting:t('共识任务重启中','Restarting consensus worker'),
  exhausted:t('重试已耗尽，请检查节点日志。','Retries exhausted. Check the node log.'),
  stopped:t('已停止','Stopped'),
};
const recoveryActions = {
  retry_peers:t('重试连接','Retry peer connections'),
  request_recovery:t('请求共识恢复','Request consensus recovery'),
  restart_actor:t('重启共识任务','Restart consensus worker'),
  stop_unresponsive:t('停止无响应任务','Stop unresponsive worker'),
};
function recoveryPanel(r) {
  const count = n => Number.isSafeInteger(n) && n >= 0;
  if (!r || typeof r.enabled !== 'boolean' || !Object.hasOwn(recoveryStates,r.state) ||
      ![r.restarts,r.recovery_requests,r.peer_retries].every(count) ||
      ![r.height,r.heartbeat_age_ms,r.height_age_ms,r.retry_in_ms].every(n=>n == null || count(n)) ||
      r.height > 0xffffffff || (r.state === 'healthy' && (r.height == null || r.height_age_ms == null ||
        r.heartbeat_age_ms == null))) return '';
  const ms = n => n == null ? '—' : fmt(n)+' ms';
  const state = note(recoveryStates[r.state],r.state === 'healthy' ? '' : 'warn');
  return section(t('共识恢复','Consensus recovery'),state + pairs([
    [t('自动恢复','Automatic recovery'),r.enabled ? toggleLabel(true) : t('仅监控','Monitor only')],
    [t('心跳距今','Heartbeat age'),ms(r.heartbeat_age_ms)],
    [t('上报高度 / 持续时间','Reported height / age'),(r.height == null ? '—' : 'H'+fmt(r.height))+' / '+ms(r.height_age_ms)],
    [t('重连 / 恢复请求 / 重启','Peer retries / recovery requests / restarts'),
      [r.peer_retries,r.recovery_requests,r.restarts].map(n=>fmt(n)).join(' / ')],
    [t('最近动作','Last action'),Object.hasOwn(recoveryActions,r.last_action) ? recoveryActions[r.last_action] : '—'],
    ...(r.retry_in_ms == null ? [] : [[t('采样时距重试','Retry delay at sample'),ms(r.retry_in_ms)]]),
  ]) + note(t('仅统计本次进程。重启次数不能证明恢复，请核对新出块和下一轮签名身份。',
    'Counts cover this process only. Restarts do not prove recovery. Verify new blocks and the next signing seat.')));
}

function runtime(report, progress = '', peerWait = '', recovery = '') {
  const live = report.live, d = report.deployment;
  const state = live ? badge(roleLabel(live.state),live.ready ? 'ok' : 'warn') : '';
  const items = [[t('运行角色','Role'),esc(d.role || t('自定义','Custom'))],[t('网络','Network'),esc(report.network)],
    [t('身份公钥已设置','Identity configured'),display(d.identity_configured)]];
  if (d.role_public_key) items.push([t('当前身份公钥','Active public key'),copy(d.role_public_key)]);
  if (live) for (const [key,label] of Object.entries(runtimeFields)) {
    if (Object.hasOwn(live,key)) items.push([label,display(live[key])]);
  }
  if (live?.voting) for (const [key,label] of Object.entries(votingFields)) {
    items.push([label,display(live.voting[key])]);
  }
  if (live?.oracle) for (const [key,label] of Object.entries(oracleFields)) {
    items.push([label,display(live.oracle[key])]);
  }
  const posture = [
    ['RPC',toggleLabel(d.rpc.enabled)],[t('RPC 提交交易','RPC tx relay'),toggleLabel(d.rpc.sendrawtransaction)],
    [t('应用日志','Application logs'),toggleLabel(d.application_logs)],
    [t('代币索引','Token indexes'),esc(d.tokens_tracker?.join(' / ') || '—')],
    [t('交易池持久化','Persistent pool'),toggleLabel(d.mempool_persistence)],
    [t('自动重播间隔','Rebroadcast interval'),d.rebroadcast_interval_secs ? fmt(d.rebroadcast_interval_secs) + ' s' : '—'],
  ];
  const profile = section(t('运行配置','Active profile'),pairs(posture),S.overview?.role === 'council' ?
    `<button data-go="council">${t('委员会治理','Council governance')}</button>` : '');
  const round = progress ? section(t('本机共识进度','Local consensus progress'),progress) : '';
  const right = round || recovery ? '<div>' + round + recovery + profile + '</div>' : profile;
  return `<div class="two">${section(t('节点身份','Node identity'),pairs(items)+peerWait,state)}${right}</div>`;
}

// The console and role monitor sample independently. A standalone controller
// can report a round on e.g. a dev profile without establishing an identity.
function roleRound({live,consensus,deployment,legacy_height,legacy_round}) {
  const tip = S.overview.snapshot?.block_height, role = deployment.role ?? null;
  if (role !== (S.overview.role ?? null) || (live?.role != null && live.role !== role)) return;
  if (role !== 'consensus' && role !== 'candidate') {
    if ((!role && live) || !Number.isSafeInteger(legacy_height) || legacy_height < 0 || legacy_height !== tip) return;
    return [legacy_round,legacy_height+1];
  }
  const next = live?.signing_height;
  if (live?.state !== 'validating' || !live.ready || !Number.isSafeInteger(next) || next < 1 ||
      (live.observed_height != null && live.observed_height !== next-1) ||
      (tip != null && tip !== next-1)) return;
  return [consensus,next];
}

function roleOptions(role, c = role.config) {
  return role.id === 'consensus' && c.dbft?.present ? c.dbft : c;
}
export function candidateField(report) {
  const key = (report.next_boot || report.deployment).role_public_key || '';
  return field(t('候选人公钥','Candidate public key'),input('role_public_key',key,
    'required pattern="0[23][a-fA-F0-9]{64}" maxlength="66" spellcheck="false" '+(report.identity_locked?'readonly':'')),
    report.identity_locked ? t('公钥由启动参数指定。','Pinned by the launch options.') :
      t('请填写以 02 或 03 开头的 66 位压缩公钥。','Enter 66 hexadecimal digits starting with 02 or 03.'));
}
function candidate(report) {
  if (report.deployment.role !== 'candidate') return '';
  const next = report.next_boot || report.deployment;
  const controls = report.editable ? `<div class="actions">
    <button data-observe>${t('配置观察模式','Observe only')}</button>
    ${S.overview.capabilities.attach ? `<button data-go="keys">${t('去绑定待命钱包','Bind standby wallet')}</button>` : ''}</div>` : '';
  return section(t('候选人身份','Candidate identity'),pairs([
    [t('下次启动','Next boot'),next.dbft_auto_start ? lifecycle.standby : lifecycle.observer],
    [t('跟踪公钥','Tracked public key'),next.role_public_key ? copy(next.role_public_key) : '—'],
  ]) + note(t('观察模式只跟踪投票和选举。待命节点需绑定钱包并同步完成，只有下一高度当选时才会自动签名。身份设置不会发起链上注册、投票或转账。',
    'Observers only track votes and elections. A synced standby with a bound wallet signs only when elected for the next height. These settings do not register, vote or transfer funds.')),controls);
}
function serviceStatus(role) {
  return role.running == null ? badge(t('内置','Built-in')) : role.running
    ? badge(lifecycle.running,'ok') : badge(lifecycle.stopped);
}
function roleRow(role,editable) {
  const c = roleOptions(role);
  const state = c.enabled == null ? '' : t('下次启动 ','Next boot ') + toggleLabel(c.enabled);
  return `<div class="service"><strong>${esc(labels[role.id])}</strong><span data-running="${esc(role.id)}">${serviceStatus(role)}</span>
    <span>${state}</span>${role.id === 'ai_agent' ? `<button data-go="assistant">${t('查看','View')}</button>` :
    `<button data-edit-role="${esc(role.id)}" ${editable ? '' : 'disabled'}>${t('设置','Configure')}</button>`}</div>`;
}

function control(key,value) {
  const possible = [['',t('使用默认设置','Use default')],...yesNo];
  if (booleans.has(key)) return select(key,value == null ? possible : yesNo,value ?? '');
  if (key === 'nodes') return `<textarea rows="3" name="nodes">${esc((value || []).join('\n'))}</textarea>`;
  if (key === 'neofs.endpoint') return input(key,value || '');
  const max = ['port','listen_port','min_sync_peers'].includes(key) ? 65535 : Number.MAX_SAFE_INTEGER;
  return input(key,value ?? '',`type="number" min="0" max="${max}" step="1" placeholder="${t('默认值','Default')}"`);
}
const option = (c,key) => key.startsWith('neofs.') ? c.neofs?.[key.slice(6)] : c[key];
const thisBoot = t('本次启动','This boot');
const nextBoot = t('下次启动预览','Next boot preview');
const pinned = (role,key) => role.overrides?.includes(key);
const recoveryReset = t('停用 dBFT 会清除自动恢复设置，再次启用时默认开启自动恢复。',
  'Disabling dBFT clears this preference. Automatic recovery defaults to on when dBFT is enabled again.');

function serviceField(role,c,key) {
  const value = option(c,key);
  if (pinned(role,key)) {
    return field(fields[key],`<output>${display(value)}</output>`,
      t('由启动参数指定，修改配置文件不会覆盖该值。','Set at startup. Profile edits cannot override this value.'));
  }
  return field(fields[key],control(key,value),key === 'auto_recover' ?
    t('默认开启。关闭后仍监控心跳，停止自动重连、请求恢复和重启共识任务。',
      'On by default. Turning this off keeps heartbeat monitoring but stops automatic peer retries, recovery requests and consensus worker restarts.') : '');
}

// Only compare the same public fields the service editor displays. A revision
// can change for a comment or a value superseded by a launch argument.
function pendingSettings(report) {
  const rows = [];
  for (const role of report.roles) {
    if (!role.startup_config) continue;
    const before = roleOptions(role,role.startup_config), after = roleOptions(role);
    for (const key of settings[role.id] || []) {
      const a = option(before,key), b = option(after,key);
      if (JSON.stringify(a ?? null) === JSON.stringify(b ?? null)) continue;
      rows.push(row(esc(labels[role.id]),esc(fields[key]),display(a),display(b)));
    }
  }
  const summaryChanged = report.next_boot && JSON.stringify(report.deployment) !== JSON.stringify(report.next_boot);
  const identity = [];
  if (report.wallet_changed) identity.push(t('钱包绑定','Wallet binding'));
  if (report.signer_changed) identity.push(t('本地签名策略','Local signing policy'));
  if (summaryChanged) identity.push(t('角色配置，见启动参数详情','Role settings, see deployment details'));
  if (!rows.length && !identity.length) {
    return report.profile_changed ? note(t('配置文件已修改。此处列出的服务设置没有变化，请在节点配置中核对其他字段和启动参数。',
      'The profile file changed. The listed service settings are unchanged. Review other fields and launch options in Node profile.')) : '';
  }
  const details = rows.length ? table([t('服务','Service'),t('设置','Setting'),thisBoot,nextBoot],rows) : '';
  return section(t('等待重启','Pending restart'),details +
    (identity.length ? note(identity.join(' · '),'warn') : '') +
    `<p class="muted">${t('按本次启动参数预览。重启后请复核服务状态和签名账户。','Preview uses the current launch options. Check service status and signer accounts after restart.')}</p>`);
}

function bootDetails(report) {
  const summary = (title,data) => `<div><h3>${title}</h3><pre>${esc(JSON.stringify(data,null,2))}</pre></div>`;
  return `<details class="panel"><summary>${t('启动参数详情','Deployment details')}</summary><div class="two">
    ${summary(thisBoot,report.deployment)}${summary(nextBoot,report.next_boot || report.deployment)}</div></details>`;
}

const sourceIndexes = [
  ['application_logs',t('应用日志','Application logs')],
  ['tokens_tracker',t('代币索引','Token tracker')],
  ['state_reads',t('状态读取记录','State reads')],
];
const digest = value => typeof value === 'string' && /^[0-9a-f]{64}$/.test(value);
const sourceIndex = item => Number.isSafeInteger(item?.rows) && item.rows > 0 && digest(item.sha256);
const rowCount = count => fmt(count) + t(' 行',count === 1 ? ' row' : ' rows');

function sourceIndexDetails(indexes) {
  if (!indexes) return '';
  const rows = [];
  for (const [name,label] of sourceIndexes) {
    const item = indexes[name];
    if (sourceIndex(item)) rows.push([label+' · '+rowCount(item.rows),copy(name+'='+item.sha256)]);
  }
  if (!rows.length) return '';
  return note(t('原包索引不代表本机已启用。复制校验值作为 neo-node ncsp inspect --expect-index 的参数。',
    'Source package indexes may be disabled locally. Copy a value for neo-node ncsp inspect --expect-index.')) + pairs(rows);
}

function checkpointChecks(source) {
  const checks = source?.assurance;
  if (!checks || Object.keys(checks).some(key =>
    !['root_authority','state_validator_witness','rpc_origins','matched_indexes','proof'].includes(key))) return '';
  const {root_authority:root,state_validator_witness:witness,rpc_origins:origins,matched_indexes:matched,proof} = checks;
  const pinned = root === 'pinned_checkpoint';
  if (typeof witness !== 'boolean' || (!pinned && (root !== 'state_validator' || !witness)) ||
      !Number.isSafeInteger(origins) || origins < (pinned ? 2 : 1) || origins > 0xffffffff ||
      !Array.isArray(matched)) return '';
  const sections = sourceIndexes.filter(([name]) => matched.includes(name) && sourceIndex(source.indexes?.[name]));
  if (matched.length !== sections.length || sections.some(([name],i) => name !== matched[i])) return '';
  const rows = [
    [t('状态根依据','Root authority'),pinned ? t('固定检查点','Pinned checkpoint') : t('状态验证人','State validator')],
    [t('状态验证人见证','State validator witness'),witness ? t('已提供','Present') : t('未提供','Absent')],
    [t('RPC 来源数','RPC origins'),fmt(origins)],
    [t('已比对索引','Matched indexes'),sections.map(([,label]) => label).join(' · ') || t('无','None')],
  ];
  const label = t('合约状态证明','Contract-state proof');
  if (proof == null) {
    rows.push([label,t('未记录合约状态证明','No contract-state proof recorded')]);
  } else {
    if (Object.keys(proof).some(key =>
      !['scope','mode','vkey','verifier_sha256','proven_rows','verified_shards','rows_per_shard'].includes(key))) return '';
    const {mode,vkey,verifier_sha256:verifier,proven_rows:count,verified_shards:shards,rows_per_shard:limit} = proof;
    if (proof.scope !== 'contract_state_only' || typeof vkey !== 'string' || !/^0x[0-9a-f]{64}$/.test(vkey) ||
        !digest(verifier) || !Number.isSafeInteger(count) || count < 1 || count !== source.contract_state_rows) return '';
    const details = [t('仅合约状态','Contract state only')];
    if (mode === 'single') {
      if (count > 8192 || shards != null || limit != null) return '';
      details.push(t('单帧','Single frame'),rowCount(count));
    } else {
      if (mode !== 'shards' || !Number.isSafeInteger(shards) || shards < 1 || shards > Math.min(count,131072) ||
          !Number.isSafeInteger(limit) || limit < 1 || limit > 8192 || count > shards * limit) return '';
      details.push(rowCount(count),fmt(shards) + t(' 个分片',shards === 1 ? ' shard' : ' shards'),
        t('每片最多 ','Limit per shard ')+rowCount(limit));
    }
    rows.push([label,details.join(' · ')],[t('程序验证键','Program verification key'),copy(vkey)],
      [t('验证器 SHA-256','Verifier SHA-256'),copy(verifier)]);
  }
  return '<h3>'+t('导入时的校验','Checks at import')+'</h3>'+pairs(rows);
}

function checkpointDetails(h) {
  const source = h.source;
  if (!source && !h.block_hash && !h.state_root) return '';
  const rows = [
    [t('区块哈希','Block hash'), copy(h.block_hash)],
    [t('状态根','State root'), copy(h.state_root)],
  ];
  if (source) rows.push(
    [t('快照 ID','Snapshot ID'), copy(source.snapshot_id)],
    [t('原包 SHA-256','Package SHA-256'), copy(source.package_sha256)],
    [t('签名公钥 SHA-256','Signing key SHA-256'), copy(source.operator_key_sha256)],
    [t('合约状态 SHA-256','Contract state SHA-256'), copy(source.contract_state_sha256)],
    [t('合约状态行数','Contract rows'), fmt(source.contract_state_rows)]
  );
  const checks = h.version === 4 ? checkpointChecks(source) : '';
  const scope = checks
    ? t('此记录仅对应导入时的检查点，不代表当前链尖，也不证明主链归属、交易回执或转账历史。',
        'These checks cover only the imported checkpoint, regardless of the current tip. This record does not prove chain membership, transaction receipts or transfer history.')
    : t('此记录不代表已验证零知识证明，也不证明历史执行结果。','This record does not confirm a ZK proof or historical execution.');
  const message = source
    ? t('用原包 SHA-256 对照离线批准的文件。','Compare the package SHA-256 with the file approved offline. ') + scope
    : t('没有原包摘要，无法核对文件。','The original package digest is unavailable.');
  const indexes = h.version === 4 ? sourceIndexDetails(source?.indexes) : '';
  return `<details><summary>${t('链上锚点与原包摘要','Checkpoint and package digests')}</summary>${pairs(rows)}${indexes}${checks}${note(message)}</details>`;
}

function importedHistory(h) {
  if (!h || !Number.isSafeInteger(h.height) || h.height < 1) return '';
  const logs = h.application_logs, tokens = h.tokens_tracker;
  const absent = t('未包含','Not included');
  const rows = [
    [t('导入高度','Imported height'),fmt(h.height) + ' · NCSP v' + fmt(h.version)],
    [t('保留区块头起点（不含创世块）','First retained non-genesis header'),fmt(h.ledger_from)],
  ];
  if (h.compact_through != null) rows.push([t('精简历史截止（含）','Compact history through'),fmt(h.compact_through)]);
  rows.push([t('已核对的应用日志','Verified application logs'),!logs ? absent :
    Number.isSafeInteger(logs.verified_from) && logs.verified_from > (h.compact_through ?? 0) && logs.verified_from <= h.height
      ? fmt(logs.verified_from) + ' – ' + fmt(h.height) : t('未核实区间','No verified range')]);
  if (logs?.block_logs != null || logs?.transaction_logs != null) {
    rows.push([t('区块回执 / 交易回执','Block / transaction receipts'),fmt(logs.block_logs) + ' / ' + fmt(logs.transaction_logs)]);
  }
  if (tokens) {
    rows.push([t('NEP-17 / NEP-11 余额索引','NEP-17 / NEP-11 balance indexes'),
      toggleLabel(tokens.nep17) + ' / ' + toggleLabel(tokens.nep11)]);
    const seed = tokens.seed;
    if (seed) rows.push(
      [t('余额核对高度','Balance check height'),fmt(seed.height)],
      [t('持有人线索数','Holder hints'),fmt(seed.holder_hints)],
      [t('核实的 NEP-17 / NEP-11 余额条目','NEP-17 / NEP-11 balances checked'),
        fmt(seed.nep17_verified) + ' / ' + fmt(seed.nep11_verified)]
    );
  }
  rows.push([t('转账历史索引','Transfer history index'),tokens ? toggleLabel(tokens.transfers) : absent]);
  if (tokens?.transfers && tokens.retention_blocks != null) {
    rows.push([t('转账保留块数','Transfer retention in blocks'),fmt(tokens.retention_blocks)]);
  }
  if (tokens?.transfers && tokens.max_transfers_per_account != null) {
    rows.push([t('每账户上限','Limit per account'),fmt(tokens.max_transfers_per_account)]);
  }
  const reads = h.state_reads;
  rows.push([t('持久化状态读取记录','Persistent read sets'),reads ? toggleLabel(reads.persistent) : absent]);
  if (reads?.retention_blocks != null) {
    rows.push([t('读取记录保留块数','Read-set retention in blocks'),fmt(reads.retention_blocks)]);
  }
  const coverage = reads?.coverage;
  const from = coverage?.continuous_from;
  if (Number.isSafeInteger(from) && from >= 0 && from <= h.height) {
    rows.push([t('连续读取记录区间','Continuous read sets'),fmt(from) + ' – ' + fmt(h.height)],
      [t('已记录块数 / 区间数','Recorded blocks / ranges'),fmt(coverage.covered_blocks) + ' / ' + fmt(coverage.ranges)]);
  }
  rows.push([t('从起始状态保留历史树','Keep state history from the starting state'),toggleLabel(h.full_state)]);
  const compact = h.compact_through == null ? '' : t('精简区间可能缺少交易原文或见证。','Compact history may omit transaction bodies or witnesses. ');
  const seed = tokens?.seed ? t('余额核对只覆盖已知持有人。','The balance check only covers known holders. ') : '';
  const gaps = coverage?.ranges > 1
    ? t('较早的读取记录存在缺口。','Earlier read sets have gaps. ') : '';
  return section(t('NCSP 导入时的历史范围','History at NCSP import'),pairs(rows) + note(compact + gaps + seed +
    t('开启索引或核实余额不保证转账历史完整。当前可查询范围还取决于保留策略和索引进度。',
      'An index or a verified balance does not guarantee complete transfer history. Retention and indexing progress affect current query coverage.')) +
    checkpointDetails(h));
}

export function roles(root) {
  let report, timer;
  const dispose = () => clearTimeout(timer);
  function expire() {
    dispose();
    const area = $('#role-state',root);
    if (!area || !root.isConnected) return;
    const unavailable = t('运行状态已过期','Runtime status stale');
    area.innerHTML = note(unavailable,'warn');
    for (const status of root.querySelectorAll('[data-running]')) status.innerHTML = badge(unavailable,'warn');
  }
  function draw(next,started) {
    dispose();
    if (stale(S.overview)) return runtime(next);
    const [round,height] = roleRound(next) || [];
    // The actor's 0..=5000 ms window is independent of the overview lifetime.
    // Include queue and request time. Older servers did not send an age.
    const age = round?.sample_age_ms;
    const lifetime = age == null ? 5000 : Number.isSafeInteger(age) && age >= 0 ? 5001-age : 0;
    const elapsed = performance.now() - started;
    const progress = elapsed < lifetime ? roundProgress(round,height) : '';
    const peerWait = elapsed < lifetime && next.live?.role === next.deployment.role ? initialPeerWait(next.live) : '';
    // A worker may be unresponsive even while the height sampler is fresh.
    // Bound the lifetime of a healthy heartbeat independently of vote counts.
    const r = next.consensus_recovery;
    const recoveryLife = r?.state === 'healthy' ? 5001-r.heartbeat_age_ms : 5001;
    const recovery = elapsed < recoveryLife ? recoveryPanel(r) : '';
    if (!progress && !peerWait && !recovery) return runtime(next);
    const remaining = Math.min(progress || peerWait ? lifetime : Infinity, recovery ? recoveryLife : Infinity) - elapsed;
    timer = setTimeout(() => {
      if (!root.isConnected) return;
      if (stale(S.overview)) return expire();
      $('#role-state',root).innerHTML = draw(next,started);
    }, Math.ceil(remaining));
    return runtime(next,progress,peerWait,recovery);
  }
  async function read() {
    try {
      const next = await api('/roles');
      if (next.error) throw new Error(next.error);
      return next;
    } catch (error) { expire(); throw error; }
  }
  async function refresh() {
    const started = performance.now();
    report = await read();
    if (!root.isConnected) return;
    root.innerHTML = `<div id="role-state">${draw(report,started)}</div>` + importedHistory(report.snapshot_history) +
      (report.editable ? '' : profileRequired()) +
      pendingSettings(report) + candidate(report) +
      (report.wallet_pinned ? note(t('启动时已指定钱包，配置文件中的钱包绑定不会替换它。',
        'The wallet was selected at startup. Profile settings cannot replace it.')) : '') +
      section(t('服务设置','Service settings'),`<p class="muted">${restart}</p>` +
        report.roles.map(role => roleRow(role,report.editable)).join('')) + bootDetails(report);
    if (stale(S.overview)) expire();
  }
  on(root,'click','[data-observe]',async () => {
    const title = t('配置观察模式','Observe only');
    const warning = note(t('重启后暂停 dBFT、签名器和钱包自动解锁。已当选节点退出共识前请确认其他验证节点能继续出块。钱包文件和恢复记录会保留。',
      'At restart, dBFT, signing and wallet auto-unlock will stop. If elected, verify quorum before leaving consensus. Wallet files and recovery logs are retained.') + ' ' + recoveryReset,'warn');
    const form = await dialog(title,candidateField(report) + warning,t('核对设置','Review'));
    const key = form.get('role_public_key');
    const result = await change('/roles/configure',{role:'candidate',revision:report.revision,
      role_public_key:key,observe_only:true},{title,danger:true,confirm:pairs([[t('公钥','Public key'),copy(key)]])+warning});
    applied(root,result);
    await refresh();
  });
  on(root,'click','[data-edit-role]',async button => {
    const role = report.roles.find(r => r.id === button.dataset.editRole);
    const c = roleOptions(role);
    const recoveryAvailable = role.id === 'consensus' && ['consensus','candidate'].includes(report.deployment.role) &&
      c.present === true && c.enabled === true && typeof c.auto_recover === 'boolean';
    const list = settings[role.id].filter(key => key !== 'auto_recover' || recoveryAvailable);
    const form = await dialog(labels[role.id], note(restart) +
      list.map(key => serviceField(role,c,key)).join('') +
      (role.id === 'consensus' ? note(t('启用共识需要已配置的签名身份。候选节点只有在下一轮当选并满足同步要求后才签名。',
        'Consensus requires a signing identity. Candidates sign only when elected for the next round and synced.'),'warn') : ''),
      t('核对修改','Review'));
    const body = {role:role.id,revision:report.revision};
    const changes = [];
    const clearRecovery = recoveryAvailable && !pinned(role,'enabled') && form.get('enabled') === 'false';
    for (const key of list) {
      if (pinned(role,key) || !form.has(key)) continue;
      if (key === 'auto_recover' && clearRecovery) continue;
      const raw = form.get(key), before = option(c,key);
      if (raw === '' && before == null) continue;
      const value = booleans.has(key) ? raw === 'true' :
        key === 'nodes' ? raw.split('\n').map(s => s.trim()).filter(Boolean) :
        key === 'neofs.endpoint' ? raw.trim() : raw === '' ? null : Number(raw);
      if (JSON.stringify(value) === JSON.stringify(before)) continue;
      if (value == null) throw new Error(t('数值不能为空。','A numeric value is required.'));
      changes.push([fields[key],display(value)]);
      if (key.startsWith('neofs.')) (body.neofs ??= {})[key.slice(6)] = value;
      else body[key] = value;
    }
    if (!changes.length) return toast(t('没有更改','No changes'));
    if (role.id === 'consensus') {
      if (clearRecovery) changes.push([fields.auto_recover,esc(recoveryReset)]);
      body.dbft = !!c.present || ['consensus','candidate'].includes(report.deployment.role);
      body.enabled ??= c.enabled;
      if (c.auto_start != null) body.auto_start ??= c.auto_start;
    }
    const result = await change('/roles/configure',body,{ title:labels[role.id],
      confirm:pairs(changes) + note(restart,'warn'),label:t('保存设置','Save settings') });
    applied(root,result);
    await refresh();
  });
  return {refresh, expire, dispose, async tick() {
    const started = performance.now();
    const next = await read();
    if (!root.isConnected) return;
    if (stale(S.overview)) return expire();
    $('#role-state',root).innerHTML = draw(next,started);
    // A service can start or stop while the operator is reviewing edits.
    // Keep the profile and its revision paired until an explicit refresh.
    for (const status of root.querySelectorAll('[data-running]')) {
      const role = next.roles.find(r => r.id === status.dataset.running);
      if (role) status.innerHTML = serviceStatus(role);
    }
  }};
}
