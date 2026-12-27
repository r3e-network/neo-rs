/* Explicit operator diagnostics and provider configuration. */
import {
  $, S, api, badge, change, check, councilNode, esc, field, fmt, input, note, on, pairs, safeUrl,
  section, select, t, toggleLabel, when,
} from './base.js';
import { applied, profileRequired, restart } from './config.js';

const settings = t('诊断设置','Diagnostic settings');
const inspect = (name, data) =>
  `<details><summary>${esc(name)}</summary><pre>${esc(JSON.stringify(data ?? null,null,2))}</pre></details>`;

function recommendations(overview,history) {
  const s = overview.snapshot, items = [];
  if (overview.stale) items.push(t('监控样本过期，请先核对节点进程和系统时间。','Snapshot stale. Check the node process and system clock first.'));
  else if (!s.peer_count) items.push(t('没有 P2P 连接。请检查种子地址、端口和封禁名单，再判断网络是否停滞。',
    'No peer connections. Check seed addresses, ports and bans before diagnosing a network stall.'));
  else {
    if (s.is_syncing || s.header_lag || s.peer_lag) items.push(t('节点正在追块，请对比本地高度、区块头与对等节点报告。',
      'Catching up. Compare block, header and reported peer heights.'));
    const recent = history.samples.filter(x => x.at > overview.server_time_unix - 120);
    if (recent.length >= 2 && recent.at(-1).at - recent[0].at >= 90 &&
        recent.every((sample,i) => sample.blocks === s.block_height && (!i || sample.at-recent[i-1].at <= 15))) {
      items.push(t('最近至少 90 秒未观测到新块。请与独立节点比对高度，检查共识视图和连接。单个节点无法确认全网停滞。',
        'No new block observed for at least 90s. Compare an independent node and check consensus views and peers before inferring a network-wide stall.'));
    }
    if (s.state_lag > 0) items.push(t('已验证状态根落后，请检查状态服务和指定验证人。','Validated roots lag. Check the state service and designated validators.'));
  }
  if (s.mempool_unverified > 0) items.push(t('待验证交易需要结合到期高度、见证和费用检查。请在交易池逐笔核对。',
    'Review pending transactions in the mempool, including expiry, witnesses and fees.'));
  if (s.disk_free_gb != null && s.disk_total_gb > 0 && s.disk_free_gb / s.disk_total_gb < .1) {
    items.push(t('磁盘可用空间低于 10%，请检查数据目录、快照和日志增长。','Less than 10% free storage. Check the data directory, snapshots and log growth.'));
  }
  return section(t('本地健康检查','Local checks'),
    items.length ? `<ul>${items.map(line => `<li>${esc(line)}</li>`).join('')}</ul>` :
      note(t('已采集的指标未触发本地提醒。','No local alerts for the available observations.'),'ok'),
    `<div class="actions">${councilNode() ? `<button data-go="council">${t('核对委员会交易','Review Council transaction')}</button>` : ''}
      <button data-go="pool">${t('检查交易池','Inspect mempool')}</button></div>`);
}

function diagnosis(result) {
  if (!result) return '';
  const { detection:d = {}, observation:o = {},sync = {} } = result;
  const elapsed = sync?.no_progress_ms ?? d.no_progress_ms;
  return pairs([
    [t('共识判定','Consensus verdict'),badge(d.status || '—',d.status === 'healthy' ? 'ok' : 'warn')],
    ...(d.reason ? [[t('判定原因','Verdict reason'),esc(d.reason)]] : []),
    ...(d.level ? [[t('停滞等级','Stall level'),esc(d.level)]] : []),
    [t('观测时间','Observed'),when(result.observed_at_unix_ms / 1000)],
    [t('本地 / 网络高度','Local / network'),fmt(o.local_height) + ' / ' + fmt(o.network_height)],
    [t('落后对等节点的区块数','Blocks behind peers'),fmt(sync?.peer_gap_blocks)],
    [t('本高度已观察 / 预期席位','Seats seen at this height / expected'),
      o.expected_validators ? fmt(o.active_validators) + ' / ' + fmt(o.expected_validators) : '—'],
    [t('视图','View'),o.expected_validators ? fmt(o.view_number) : '—'],
    [t('同步观察','Sync observation'),esc(sync?.reason || '—')],
    [t('下次检查','Next check'),esc(sync?.next_check || '—')],
    [t('距离上次进展','Since last progress'),elapsed == null ? '—' : fmt(elapsed) + ' ms'],
    [t('证据导出','Evidence export'),esc(result.evidence_export || '—')],
  ]) + inspect(t('完整诊断','Full diagnosis'),result);
}
function runtime(report) {
  const state = report.status || {};
  const override = report.autopilot ? note(t(
    '--autopilot 会启用诊断并关闭只观察模式。要按配置文件控制这两项，请移除该启动参数并重启。',
    '--autopilot enables diagnostics and turns off observe-only mode. Remove this flag and restart to use the saved settings for both switches.'),'warn') : '';
  return section(t('诊断服务','Diagnostic service'),override + pairs([
    [t('工作线程','Worker'),toggleLabel(state.worker_running)],
    [t('采样器','Sampler'),toggleLabel(state.sampler_running)],
    [t('只观察','Observe only'),toggleLabel(state.observe_only)],
    [t('紧急停止','Kill switch'),toggleLabel(state.kill_switch)],
    [t('模型已配置','Model configured'),toggleLabel(state.model_provider_configured)],
    [t('接收 / 分析事件','Received / analyzed'),fmt(state.received_events) + ' / ' + fmt(state.analyzed_events)],
    [t('交易分析授权','Review permission'),toggleLabel(S.session.model_analysis_enabled)],
  ]) + inspect(t('采样和队列','Sampling & queue'),state) +
    inspect(t('观测与阈值','Observations & thresholds'),{latest:report.latest_perception,thresholds:report.adaptive_thresholds}) +
    inspect(t('当前策略和恢复记录','Active policies & recovery'),{leases:report.active_defense_leases,self_heal:report.self_heal}) +
    inspect(t('学习记录','Learned observations'),{stats:report.episodic_stats,skills:report.learned_skills}),
    `<button data-go="access" data-arg="otp">${t('授权设置','Permissions')}</button>`);
}

function configure(c) {
  const provider = c.model_provider, endpoint = provider?.endpoint || '';
  const choices = [['ollama','Ollama'],['open_ai_compatible','OpenAI compatible'],['anthropic','Anthropic'],['hermes','Hermes']];
  return `<form data-guard id="ai-form" class="panel" tabindex="-1"><h2>${settings}</h2>
    ${check('enabled',t('启用诊断','Enable diagnostics'),c.enabled)}
    ${check('observe_only',t('只观察','Observe only'),c.observe_only)}
    ${check('kill_switch',t('禁止诊断服务执行运维操作','Disable operational actions'),c.kill_switch)}
    ${check('audit_enabled',t('记录审计事件','Write audit log'),c.audit_enabled,
      t('启用诊断需要开启审计。','Required when diagnostics are enabled.'))}
    ${field(t('采样间隔 (ms)','Sampling interval (ms)'),input('sampling',c.sampling_interval_ms,'type="number" required'),
      t('修改时可填 100 至 86400000 毫秒。','Set a new interval between 100 and 86400000 ms.'))}
    ${field(t('提供方','Provider'),select('kind',choices,provider?.kind || 'ollama'))}
    ${field(t('模型','Model'),input('model',provider?.model || ''))}
    ${field(t('服务地址','Endpoint'),input('endpoint',endpoint,`type="url" ${provider?.credential_env ? 'readonly' : ''}`),
      t('除 Ollama 外，需在主机配置 credential_env 并提供对应的环境变量。',
        'For providers other than Ollama, set credential_env and its environment variable on the host.'))}
    ${safeUrl(endpoint) ? `<a href="${safeUrl(endpoint)}" target="_blank" rel="noopener noreferrer">${t('查看服务地址','Open endpoint')}</a>` : ''}
    ${!provider ? '' : provider.credential_env
      ? note(t('此提供方使用主机凭据。请在主机上更改地址或移除提供方。','Change the endpoint or remove this credential-backed provider on the host.'))
      : check('remove_model_provider',t('移除模型提供方','Remove model provider'),false,
        t('重启后不再调用该模型。可保留本地诊断。','After restart this model will no longer be called. Local diagnostics can stay enabled.'))}
    <footer><span>${restart}</span><button type="submit" class="primary">${t('保存','Save')}</button></footer></form>`;
}

export function assistant(root, arg) {
  let last, revision, options;
  let locateModel = arg === 'model';
  async function refresh() {
    const history = await api('/history?hours=1');
    const local = recommendations(S.overview,history);
    if (!S.overview.capabilities.diagnostics) {
      root.innerHTML = local + note(t('本节点未编译 ai-diagnostics。模型建议和共识诊断需启用该编译功能。',
        'This build omits ai-diagnostics. Enable that feature for model advice and consensus diagnostics.'));
      return;
    }
    options = await api('/ai-agent');
    revision = options.revision;
    const audit = options.audit || {};
    const running = options.status?.enabled === true;
    if (!running) last = undefined;
    root.innerHTML = local + section(t('共识与同步诊断','Consensus & sync diagnostics'),
      note(running ? t('按需导出一次快照并在本地分类，不调用模型。','Export one snapshot and classify locally without a model call.')
        : t('诊断服务尚未启用。请启用诊断和审计，保存配置后重启节点。','Diagnostics are inactive. Enable diagnostics and auditing, save the settings and restart the node.')) +
      `<div id="diagnosis">${diagnosis(last)}</div>`,
      `<button id="diagnose" class="primary" ${running ? '' : 'disabled'}>${t('立即诊断','Run diagnosis')}</button>`) +
      `<div class="two">${runtime(options)}${options.error ? note(options.error,'warn') : revision ? configure(options.config) : profileRequired()}</div>` +
      section(t('诊断审计','Diagnostic audit'),pairs([
        [t('文件','File'),esc(audit.path || '—')],[t('已核验事件','Verified events'),fmt(audit.verified_events)],
        [t('完整性','Integrity'),audit.chain_valid == null ? '—' : audit.chain_valid ? badge(t('验证通过','Verified'),'ok') :
          badge(t('未通过','Failed'),'err')],
      ]) + (audit.chain_error ? note(audit.chain_error,'warn') : '') +
        inspect(t('最近事件','Recent events'),audit.entries?.slice().reverse()));
    if (locateModel && root.isConnected && revision && !options.error) {
      locateModel = false;
      const form = $('#ai-form',root);
      if (form) {
        form.focus({preventScroll:true});
        form.scrollIntoView({block:'center'});
      }
    }
  }
  on(root,'click','#diagnose',async () => {
    if (!options?.status?.enabled) return;
    last = await change('/ai-agent/diagnose',{}, {sensitive:false});
    $('#diagnosis',root).innerHTML = diagnosis(last);
  });
  on(root,'change','#ai-form [name=remove_model_provider]',control => {
    for (const name of ['kind','model','endpoint']) control.form.elements[name].disabled = control.checked;
  });
  on(root,'submit','#ai-form',async form => {
    const e = form.elements;
    const body = {role:'ai_agent',revision};
    // Existing host profiles can use intervals outside the console's editing range.
    const interval = e.sampling.valueAsNumber;
    if (interval !== options.config.sampling_interval_ms) {
      if (!Number.isSafeInteger(interval) || interval < 100 || interval > 86400000) {
        throw new Error(t('请输入 100 至 86400000 之间的整数毫秒数。','Enter a whole number between 100 and 86400000 ms.'));
      }
      body.sampling_interval_ms = interval;
    }
    for (const key of ['enabled','observe_only','kill_switch','audit_enabled']) body[key] = e[key].checked;
    const endpoint = e.endpoint.value.trim(), model = e.model.value.trim();
    const removing = e.remove_model_provider?.checked;
    if (removing) body.remove_model_provider = true;
    else if (endpoint || model || options.config.model_provider) {
      if (!safeUrl(endpoint) || !model) throw new Error(t('请提供模型和有效的端点。','Enter a model name and a valid endpoint.'));
      body.model_provider = {kind:e.kind.value,model};
      if (!options.config.model_provider?.credential_env) body.model_provider.endpoint = endpoint;
    }
    const result = await change('/roles/configure',body,{title:removing ? t('确认移除模型提供方','Remove model provider?') : settings,
      danger:removing,
      confirm:note(restart,'warn') + pairs([[t('只观察','Observe only'),toggleLabel(body.observe_only)],
        [t('模型','Model'),esc((removing ? options.config.model_provider.model : model) || '—')],
        [t('服务地址','Endpoint'),esc((removing ? options.config.model_provider.endpoint : endpoint) || '—')]])});
    applied(root,result);
    await refresh();
  });
  return {refresh};
}
