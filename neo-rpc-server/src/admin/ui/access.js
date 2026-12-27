import {
  $, S, api, badge, change, check, devnet, dialog, empty, esc, fmt, icon, input, neofs, note,
  on, otp, row, t, table, tabs, toast, when,
} from './base.js';

const names = {
  policy:t('登录策略','Login policy'), otp:t('二次验证','Two-step verification'),
  sessions:t('会话与封禁','Sessions & bans'), events:t('安全事件','Security events'),
};
const save = t('保存策略','Save policy');
export const tokenFileHint = t('在 --admin-token-file 后填写固定管理令牌文件的路径，勿填写令牌内容。',
  'Use --admin-token-file with the path to a fixed admin token file. Keep the token itself out of the command.');
const changes = t('更改策略需要重新验证身份','Policy changes require reauthentication');
const revoked = devnet || neofs ? t('此更改会撤销其他管理会话。','This revokes other sessions.') :
  t('此更改会撤销其他管理会话和待签名请求。','This revokes other sessions and pending signing requests.');
const inactiveGrant = report => report.policy.allow_signing && !report.signing_available;
const signingWarning = note(t('本次启动未启用手动签名。保存策略将撤销已保存的手动签名许可。',
  'Manual signing is unavailable on this run. Saving the policy will revoke the saved manual signing permission.'),'warn');
const numeric = [
  ['requests_per_second',t('每秒请求数','Requests per second'),1,10000],
  ['burst',t('突发请求数','Burst capacity'),1,20000],
  ['failures_before_ban',t('登录失败次数','Failed attempts'),4,100],
  ['ban_seconds',t('封禁时长（秒）','Ban (seconds)'),30,86400],
  ['idle_minutes',t('空闲超时（分钟）','Idle (minutes)'),1,1440],
  ['lifetime_minutes',t('最大生存期（分钟）','Lifetime (minutes)'),1,1440],
  ['max_sessions',t('最大会话数','Maximum sessions'),1,64],
];
function policyPanel(body) {
  return `<form data-guard class="panel settings" id="policy" autocomplete="off">${body}
    <footer>${icon('access')}<span>${changes}</span><div class="spacer"></div>
    <button type="reset">${t('重置','Reset')}</button><button type="submit" class="primary">${save}</button></footer></form>`;
}

function policy(report) {
  const p = report.policy;
  const numbers = list => list.map(([k,label,min,max]) =>
    `<label class="number">${label}${input(k,p[k],`type="number" required min="${min}" max="${max}" title="${min} – ${max}"`)}</label>`).join('');
  const ips = (name,label,hint) => `<label class="field"><b>${label}</b>
    <textarea name="${name}" rows="5" placeholder="${hint}" spellcheck="false">${esc(p[name].join('\n'))}</textarea></label>`;
  return policyPanel(`<div class="split">
    <div><h2>${t('来源限制','Source restrictions')}</h2>
    ${check('loopback_only',t('仅允许本机访问','Loopback only'),p.loopback_only,
      t('远程管理请通过 SSH 隧道。此选项不会更改系统 SSH 设置。','Use an SSH tunnel for remote access. This does not change system SSH settings.'))}
    ${ips('allowed_ips', t('IP 白名单','IP allowlist'),t('每行一个 IP 或 CIDR，留空不限制来源','One IP or CIDR per line. Empty allows all sources.'))}
    ${ips('denied_ips', t('IP 黑名单','IP denylist'),t('每行一个 IP 或 CIDR，拒绝规则优先','One IP or CIDR per line. Deny rules take precedence.'))}
    <small>${t('当前来源','Current source')} · <code>${esc(report.source)}</code></small></div>
    <div><h2>${t('限流与封禁','Rate limits & bans')}</h2>${numbers(numeric.slice(0,4))}
      <hr><h2>${t('会话','Sessions')}</h2>${numbers(numeric.slice(4))}
      <small>${t('IP 限额按 IPv4 地址或 IPv6 /64 网段共享。','Limits are shared per IPv4 address or IPv6 /64.')}</small></div>
    </div>`);
}

function agentPermissions(report) {
  const level = report.policy.agent_access;
  if (!level) return '';
  const credentials = !report.agent_configured ? t('本次启动未开启 Agent','Agent is off for this run') :
    report.agent_control_configured ? t('已配置控制令牌','Control token configured') :
    t('仅配置只读令牌','Read token only');
  const monitoring = 'mfa_read_only';
  const enrolled = report.otp_enabled;
  const choices = [
    ['configured',enrolled ? t('按启动配置（已暂停）','Configured (paused)') : t('按启动配置','Use configured tokens')],
    ['read_only',enrolled ? t('只读令牌（已暂停）','Read token (paused)') : t('仅接受只读令牌','Accept read token only')],
  ];
  if (enrolled && (report.agent_configured || level === monitoring))
    choices.push([monitoring,t('授权只读监控','Allow read-only monitoring')]);
  choices.push(['off',t('暂停全部 Agent 访问','Pause Agent access')]);
  const hint = !enrolled ?
    t('仅限制 --agent。关闭令牌自动化或绑定验证器时，所有 Agent 令牌都会暂停。',
      'Applies to --agent only. Disabling bearer automation or enrolling an authenticator pauses all Agent tokens.') :
    !report.agent_configured && level !== monitoring ?
      t('首次授权只读监控需同时启动 --web 和 --agent。','Start both --web and --agent to authorize monitoring.') :
      t('只有“授权只读监控”允许独立只读令牌查询。控制令牌和 Web 令牌停用。解绑会撤销授权。',
        'Only “Allow read-only monitoring” enables a dedicated read token. Control and Web bearer tokens stay off. Removing the authenticator revokes monitoring.');
  return `<label class="field"><b>${t('外部 Agent 权限上限','External Agent access')}</b>
    <select name="agent_access">${choices.map(([value,label])=>
      `<option value="${value}"${value===level ? ' selected' : ''}>${label}</option>`).join('')}</select>
    <small>${credentials} · ${hint}</small></label>`;
}

function factors(report) {
  const p = report.policy, enabled = report.otp_enabled;
  return policyPanel(`<div class="split"><div><h2>${t('验证器','Authenticator')} ${badge(enabled ?
    t('已绑定','Active') : t('未绑定','Inactive'), enabled ? 'ok' : 'warn')}</h2>
    <p>${neofs ? t('绑定后，每次登录和修改访问策略都需要新的动态验证码。','Sign-in and access changes require a fresh code after enrollment.') :
      devnet ? t('绑定后，每次登录、修改策略、启停和重启节点都需要新的动态验证码。',
      'Once enrolled, sign-in, policy changes and validator controls require a fresh code.') :
      t('绑定后，每次登录、更改安全策略、处置交易、修改配置和管理密钥都要输入新的动态验证码。',
      'After enrollment, login, policy changes, transaction reviews, configuration and key management require a fresh code.')}</p>
    <button type="button" id="factor" class="${enabled ? 'danger' : 'primary'}">${enabled ?
      t('解绑验证器','Remove authenticator') : t('绑定验证器','Set up authenticator')}</button>
    <hr>${devnet || neofs ? '' : check('otp_for_all_changes',t('所有写操作均验证','Verify every write'),p.otp_for_all_changes,
      t('未绑定时不生效。关闭后敏感操作仍需验证。','Requires enrollment. Sensitive actions always require a code once enrolled.'))}
    ${check('allow_bearer',t('允许令牌自动化','Allow bearer automation'),p.allow_bearer && !enabled,
      t('仅供受保护的本地脚本。绑定验证器后自动禁用。','Only for protected scripts. Enrollment disables this option.'),enabled)}</div>
    <div><h2>${t('操作授权','Operation permissions')}</h2>${agentPermissions(report)}
    ${neofs ? note(t('存储监控只读取本机指标和网络成员状态。请在主机上管理 NeoFS 钱包、分片和服务进程。',
      'Monitoring reads local metrics and Netmap membership. Manage the NeoFS wallet, shards and process on the host.')) :
    devnet ? note(t('控制令牌仅能管理单个测试节点。可能导致签名人数不足的操作需要管理员登录后额外确认。',
      'A control token can manage one test validator at a time. Operations that risk losing quorum require a signed-in operator and extra confirmation.')) : `
    ${check('allow_signing',t('允许手动签名','Allow manual signing'),p.allow_signing && report.signing_available && enabled,
      (report.signing_available ? '' : t('配置专用签名器后以 --web --admin-signing 启动。','Configure a dedicated signer and start with --web --admin-signing.') + ' ' + tokenFileHint + ' ') +
      t('绑定 TOTP 后，每笔交易须先预览，再用钱包密码和新验证码审批。',
        'Enroll in TOTP, then review each transaction and approve it with the wallet password and a fresh code.'),
      !report.signing_available || !enabled)}
    ${check('allow_model_analysis',t('允许 AI 分析交易','Allow AI transaction analysis'),p.allow_model_analysis,
      t('由管理员逐笔发起，仅向配置的模型发送数值、标记及预设的治理类别。模型不能处置交易或签名。',
        'Operators opt in per transaction. Only numbers, flags and predefined governance categories reach the model. It cannot act or sign.'))}`}
    ${note(t('Web 登录策略不会修改宿主机 SSH 配置，也不会改变共识节点自动签名规则。',
      'Web login settings leave host SSH and consensus signing unchanged.'))}</div></div>`);
}

function sessions(report) {
  return `<section class="panel"><header><h2>${t('在线会话','Sessions')}</h2></header>` +
    table([t('来源','Source'), t('登录时间','Signed in'),t('最后活动','Last active'), t('操作','Action')],
      report.sessions.map(s => row(esc(s.source),when(s.created),when(s.last_seen),
        s.current ? badge(t('当前会话','Current'),'ok') :
          `<button class="danger" data-revoke="${esc(s.id)}">${t('撤销','Revoke')}</button>`))) +
    `</section><section class="panel"><header><h2>${t('自动封禁','Temporary bans')}</h2></header>` +
    table(['IP',t('解封时间','Expires'),t('操作','Action')], report.bans.map(b =>
      row(esc(b.source),when(b.until),`<button data-unban="${esc(b.source)}">${t('解封','Unban')}</button>`))) + '</section>';
}
function events(report) {
  return `<section class="panel"><header><h2>${names.events}</h2><small>${t('本次运行最近 256 条','Latest 256 events since startup')}</small></header>` +
    table([t('时间','Time'),t('来源','Source'),t('操作','Action'),'HTTP'],
      report.events.slice().reverse().map(e => row(when(e.at),esc(e.source),esc(e.action),badge(fmt(e.status),e.status >= 400 ? 'warn' : 'ok')))) + '</section>';
}

function qr(matrix) {
  // Draw the locally generated bit matrix. No remote QR service or image URL.
  const size = matrix.length + 8;
  const d = matrix.map((line,y) => Array.from(line,(bit,x) =>
    bit === '1' ? `M${x+4} ${y+4}h1v1h-1z` : '').join('')).join('');
  return `<svg viewBox="0 0 ${size} ${size}" shape-rendering="crispEdges" class="qr" aria-label="TOTP QR">
    <rect width="${size}" height="${size}" fill="white"/><path d="${d}" fill="black"/></svg>`;
}

export function access(root, arg) {
  const render = { policy,otp:factors,sessions,events };
  let tab = Object.hasOwn(render,arg) ? arg : 'policy';
  let report, changed = false, revision = 0, draft = 0;
  function saved() {
    changed = false;
    root.dispatchEvent(new Event('saved',{bubbles:true}));
  }
  function draw() {
    root.innerHTML = tabs(Object.entries(names),tab) + (report.persistent ? '' :
      note(t('当前部署没有策略文件。配置和验证器绑定仅在本次运行有效。','No policy file. Settings and enrollment will be lost on restart.'),'warn')) +
      (inactiveGrant(report) && (tab === 'policy' || tab === 'otp') ? signingWarning : '') + render[tab](report);
    saved();
  }
  async function refresh(afterSave = false) {
    const sessionId = S.session?.session_id, id = ++revision, before = draft;
    const result = await api('/security/access');
    // An accepted policy change affects the session even if its page closed.
    // Never apply its response to a subsequent login.
    const session = S.session;
    if (!sessionId || session?.session_id !== sessionId || result.session_id !== sessionId ||
        id !== revision || (!afterSave && !root.isConnected)) return;
    const signing = session.signing_enabled;
    for (const key of Object.keys(session)) session[key] = result[key];
    window.dispatchEvent(new CustomEvent('sessionupdate',{detail:{signing:signing !== session.signing_enabled}}));
    if (!root.isConnected || draft !== before) return;
    report = result;
    draw();
  }
  async function apply(command, title, confirm = '', danger = false) {
    const sessionId = S.session?.session_id;
    const result = await change('/security/access',command,{title,confirm,danger});
    if (!sessionId || S.session?.session_id !== sessionId) return;
    if (command.action === 'enroll') return result;
    toast(t('安全设置已更新','Security settings updated'));
    await refresh(true);
  }
  function allowReset() {
    return !changed || window.confirm(t('放弃未保存的策略更改？','Discard policy edits?'));
  }
  on(root,'input','#policy', () => { changed = true; draft++; });
  on(root,'reset','#policy', saved);
  on(root,'click','[data-tab]',async button => {
    if (!allowReset()) return;
    tab = button.dataset.tab;
    if (tab === 'sessions' || tab === 'events') await refresh();
    else draw();
  });
  on(root,'submit','#policy',async form => {
    const p = { ...report.policy };
    for (const el of form.elements) {
      if (!el.name || !Object.hasOwn(p,el.name)) continue;
      if (el.type === 'checkbox') p[el.name] = el.checked;
      else if (el.type === 'number') p[el.name] = el.valueAsNumber;
      else if (el.type === 'select-one') p[el.name] = el.value;
      else p[el.name] = el.value.split('\n').map(x => x.trim()).filter(Boolean);
    }
    if (p.idle_minutes > p.lifetime_minutes) throw new Error(t('空闲超时不能大于最大生存期。','Idle timeout must not exceed the session lifetime.'));
    const revoke = inactiveGrant(report);
    if (revoke) p.allow_signing = false;
    const diffs = Object.keys(p).filter(k => JSON.stringify(p[k]) !== JSON.stringify(report.policy[k]));
    if (!diffs.length) { saved(); return toast(t('没有更改','No changes')); }
    const summary = diffs.map(k => `<li><code>${esc(k)}</code> · ${esc(JSON.stringify(p[k]))}</li>`).join('');
    form.inert = true;
    try { await apply({action:'set',policy:p}, save,
      `<ul>${summary}</ul>` + (revoke ? signingWarning : '') + note(revoked,'warn')); }
    finally { form.inert = false; }
  });
  on(root,'click','#factor',async button => {
    if (!allowReset()) return;
    if (report.otp_enabled) {
      const revokeRead = report.policy.agent_access === 'mfa_read_only' ?
        t(' 同时撤销 Agent 只读监控授权。',' This also revokes Agent monitoring access.') : '';
      return apply({action:'disable'}, t('解绑验证器','Remove authenticator'),
        note((neofs ? t('将关闭登录和访问策略的二次验证。','This disables verification for login and access policy changes.') :
          devnet ? t('将关闭登录和节点控制的二次验证。','This disables verification for login and network controls.') :
          t('将关闭登录二次验证和手动签名。','This disables two-step login and manual signing.')) + revokeRead + ' ' + revoked,'warn'),true);
    }
    const step = await apply({action:'enroll'},t('绑定验证器','Set up authenticator'),
      note(t('请在可信环境中扫码，并在安全的离线位置保存恢复密钥。','Scan in a trusted location. Keep the recovery secret offline.')));
    if (!step || !button.isConnected) return;
    const expire = setTimeout(() => $('#modal [data-cancel]')?.click(), 300000);
    let proof;
    try {
      proof = await dialog(t('扫描二维码','Scan with an authenticator'),
        qr(step.qr) + `<details><summary>${t('手动输入密钥','Manual setup key')}</summary><code>${esc(step.secret)}</code></details>
        <small>${t('有效期至','Expires')} ${when(step.expires_at,true)}</small>
        <label class="field">${t('输入验证器生成的 6 位数字','Enter the six-digit code')}${otp()}</label>`, t('下一步','Next'));
    } finally { clearTimeout(expire); }
    await apply({action:'activate',code:proof.get('otp')},t('确认启用二次验证','Enable two-step verification'),
      note(t('绑定后将停用 Web 令牌自动化，并暂停所有 Agent 令牌。','Enrollment disables Web bearer automation and pauses all Agent tokens.') + ' ' + revoked,'warn'));
  });
  on(root,'click','[data-revoke]',btn => apply({action:'revoke',id:btn.dataset.revoke},
    t('撤销会话','Revoke session'),note(btn.closest('tr').cells[0].textContent),true));
  on(root,'click','[data-unban]',btn => apply({action:'unban',source:btn.dataset.unban},
    t('解除封禁','Unban source'),note(btn.dataset.unban)));
  return { refresh };
}
