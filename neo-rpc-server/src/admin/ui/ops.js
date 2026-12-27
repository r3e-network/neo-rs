/* Peer management, diagnostics and telemetry. */
import {
  $, S, api, badge, change, check, copy, dialog, empty, esc, field, fmt, input,
  note, on, pairs, row, section, select, t, table, tabs, toast, when,
} from './base.js';
import { applied, profileRequired, restart, saved } from './config.js';

const address = t('地址','Address'), reasonLabel = t('原因','Reason');
const ban = t('封禁节点','Ban peer'), unban = t('解封','Unban');
const ipOf = endpoint => endpoint.startsWith('[')
  ? endpoint.slice(1,endpoint.indexOf(']')) : endpoint.replace(/:\d+$/,'');
const search = label => `<input class="search" aria-label="${label}" placeholder="${label}" type="search" autocomplete="off">`;

export function peers(root) {
  let data, order = 'last_block_index', asc = false, version = 0;
  const canBan = S.overview?.capabilities?.ban ?? true;
  const columns = {
    address,listen_port:t('监听端口','Port'),version:t('版本','Version'),services:t('服务位','Services'),
    last_block_index:t('报告高度','Height'),last_seen_unix:t('最后活动','Last seen'),
  };
  root.innerHTML = section(t('已连接节点','Connected peers'),
    `<div id="connections"></div>`,search(t('按地址搜索','Find address'))) +
    section(t('P2P 封禁名单','P2P bans'),note(t('P2P 封禁会断开该地址现有连接。Web 登录限制请在访问安全中配置。',
      'Banning an IP disconnects its peers. Configure Web login restrictions under Access security.')) +
    '<div id="ban-save" role="status"></div><div id="banned"></div>',canBan ? `<button class="danger" data-ban="">${ban}</button>` : '');

  function render() {
    if (!data) return;
    const q = $('.search',root).value.toLowerCase();
    const matches = data.peers.filter(p => p.address.toLowerCase().includes(q))
      .sort((a,b) => (asc ? 1 : -1) * (order === 'address' ? a.address.localeCompare(b.address) : a[order]-b[order]));
    $('#page-status').innerHTML = badge(fmt(data.count),'ok');
    const target = $('#connections',root);
    const left = $('.scroll',target)?.scrollLeft || 0;
    const header = Object.entries(columns).map(([k,label]) =>
      `<th><button class="plain" data-order="${k}">${label} ${order === k ? asc ? '↑' : '↓' : ''}</button></th>`).join('');
    const rows = matches.map(p => row(copy(p.address),esc(p.listen_port),esc(p.version),'0x'+p.services.toString(16),
      fmt(p.last_block_index),when(p.last_seen_unix,true),
      canBan ? `<button class="text" data-ban="${esc(ipOf(p.address))}">${ban}</button>` : '')).join('');
    target.innerHTML = `<div class="scroll"><table><thead><tr>${header}<th></th></tr></thead><tbody>${rows}</tbody></table></div>` +
      (matches.length ? '' : empty(t('没有匹配的对等节点','No matching peers')));
    $('.scroll',target).scrollLeft = left;
    $('#banned',root).innerHTML = table([address,reasonLabel,t('封禁时间','Banned'),t('到期时间','Expires'),''],
      data.banned.map(b => row(copy(b.address),esc(b.reason),when(b.banned_at_unix),when(b.expires_at_unix),
        canBan ? `<button data-unban="${esc(b.address)}">${unban}</button>` : '')));
  }
  async function refresh() {
    const id = ++version, result = await api('/peers');
    if (root.isConnected && version === id) { data = result; render(); }
  }
  on(root,'input','.search',render);
  on(root,'click','[data-order]',node => {
    asc = node.dataset.order === order ? !asc : true;
    order = node.dataset.order;
    render();
  });
  on(root,'click','[data-ban],[data-unban]',async button => {
    const remove = button.hasAttribute('data-unban');
    let body = {ip:button.dataset.unban,command:'remove'};
    if (!remove) {
      const form = await dialog(ban,field('IP',input('ip',button.dataset.ban,'required')) +
        field(t('封禁时长','Duration'),select('seconds',[
          [3600,t('1 小时','1 hour')],[86400,t('24 小时','24 hours')],
          [604800,t('7 天','7 days')],[2592000,t('30 天','30 days')],
        ],86400)) + field(reasonLabel,input('reason','','required maxlength="128"')),t('继续','Continue'));
      body = {ip:form.get('ip').trim(),command:'add',bantime:Number(form.get('seconds')),reason:form.get('reason').trim()};
    }
    const result = await change('/peers/setban',body,{sensitive:false,title:remove ? unban : ban,danger:!remove,
      confirm:pairs([['IP',esc(body.ip)],...(remove ? [] : [[t('秒','Seconds'),fmt(body.bantime)],[reasonLabel,esc(body.reason)]])])});
    const failed = result.persistence === 'failed';
    const message = failed
      ? t('已更新当前 P2P 封禁名单，但无法确认保存。重启前请检查节点日志和封禁文件。',
        'The live P2P ban list changed, but saving could not be confirmed. Check the node log and ban file before restarting.')
      : result.persistence === 'disabled'
        ? t('已更新当前 P2P 封禁名单。未配置 ban_list_path，重启后将丢失更改。',
          'P2P bans updated in memory. Configure ban_list_path to retain changes across restarts.')
        : result.persistence === 'saved'
          ? t('P2P 封禁名单已更新并保存','P2P bans updated and saved')
          : t('P2P 封禁名单已更新','P2P bans updated');
    toast(message,failed);
    if (!root.isConnected) return;
    $('#ban-save',root).innerHTML = failed || result.persistence === 'disabled' ? note(message,'warn') : '';
    if (!data) return refresh();
    version++;
    data.banned = result.banned;
    render();
  });
  return {refresh,tick:refresh};
}

const views = { metrics:t('运行指标','Metrics'),logs:t('节点日志','Node logs'),report:t('监控配置','Telemetry') };
function logs(report,root) {
  const query = $('.search',root).value.toLowerCase();
  const filters = new Set(Array.from(root.querySelectorAll('[name=level]:checked'),c => c.value));
  const area = $('#stream',root), scroll = area.scrollTop;
  const items = report.entries.filter(e => {
    const level = String(e.level).toUpperCase();
    return filters.has(['ERROR','WARN','INFO'].includes(level) ? level : 'OTHER') &&
      [e.target,e.timestamp,e.message].some(v => String(v).toLowerCase().includes(query));
  });
  area.innerHTML = items.map(e => `<div class="entry-line"><time>${esc(e.timestamp)}</time>
    ${badge(e.level || '—', e.level === 'ERROR' ? 'err' : e.level === 'WARN' ? 'warn' : '')}
    <span>${esc(e.target)} ${esc(e.message)}</span></div>`).join('') || empty(t('没有匹配的日志','No matching logs'));
  area.scrollTop = $('[name=follow]',root).checked ? area.scrollHeight : scroll;
}
function telemetry(root,report,revision) {
  const m = report.metrics;
  return `<form id="telemetry" class="panel" data-guard data-revision="${esc(revision)}">
    <h2>Prometheus</h2>${check('enabled',t('启用独立指标端口','Expose a metrics port'),m.enabled)}
    ${field(t('监听地址（主机设置）','Listen address (host setting)'),input('addr',m.bind_address || '—','readonly'))}
    ${field(t('端口','Port'),input('port',m.port || '','type="number" min="1" max="65535"'))}
    <footer><span>${restart}</span><button type="submit" class="primary">${t('保存','Save')}</button></footer></form>`;
}

export function metrics(root,arg) {
  let view = Object.hasOwn(views,arg) ? arg : 'metrics', data, serial = 0;
  let switching = false, edited = false;
  function render() {
    if (view === 'logs') logs(data,root);
    else if (view === 'metrics') {
      const query = $('.search',root).value.toLowerCase();
      const pre = $('pre',root);
      const position = pre.scrollTop;
      pre.textContent = data.split('\n').filter(line => line.toLowerCase().includes(query)).join('\n') ||
        t('没有匹配的指标','No matching metrics');
      pre.scrollTop = position;
    }
  }
  async function load(reset = false, target = view) {
    // A poll must not supersede the request that installs the tab's controls.
    if (!reset && (switching || view === 'report')) return;
    const id = ++serial;
    switching = reset;
    let panel, next;
    try {
      if (target === 'report') {
        if (!S.overview.capabilities.profile) panel = profileRequired();
        else {
          const settings = await api('/monitoring');
          if (settings.error) throw new Error(settings.error);
          panel = telemetry(root,settings,settings.revision);
        }
      } else if (S.overview.capabilities[target] === false) {
        panel = empty(t('此节点未启用该数据源。','This data source is disabled.'));
      } else next = await api('/' + target);
    } finally {
      if (id === serial) switching = false;
    }
    if (!root.isConnected || id !== serial) return;
    view = target;
    data = next;
    const prefix = tabs(Object.entries(views),view);
    if (reset) { edited = false; saved(root); }
    if (panel) { root.innerHTML = prefix + panel; return; }
    if (reset) {
      const options = view === 'logs' ? `<div class="actions">${['ERROR','WARN','INFO','OTHER'].map(level =>
        `<label><input type="checkbox" value="${level}" name="level" checked>${level}</label>`).join('')}
        <label><input type="checkbox" name="follow" checked>${t('跟随','Follow')}</label></div>
        <small>${esc(data.path)} ${data.truncated ? t(' · 仅显示末尾',' · Tail only') : ''}</small><div id="stream"></div>` :
        '<pre id="stream"></pre>';
      root.innerHTML = prefix + section(view === 'logs' ? views.logs : 'Prometheus',options,search(t('过滤','Filter')));
    }
    render();
  }
  on(root,'click','[data-tab]',async b => {
    if (edited && !window.confirm(t('放弃未保存的监控设置？','Discard unsaved telemetry changes?'))) return;
    await load(true,b.dataset.tab);
  });
  on(root,'input','#telemetry',() => {
    edited = true;
    if (switching) { serial++; switching = false; }
  });
  on(root,'input','.search, [name=level], [name=follow]',render);
  on(root,'submit','#telemetry',async form => {
    const metrics = {enabled:form.elements.enabled.checked};
    if (form.elements.port.value) metrics.port = form.elements.port.valueAsNumber;
    form.inert = true;
    try {
      const result = await change('/telemetry/configure',{metrics,revision:form.dataset.revision},{
        title:views.report,confirm:note(restart,'warn')});
      if (!form.isConnected) return;
      edited = false;
      applied(root,result);
      await load(true);
    } finally { form.inert = false; }
  });
  return {refresh:() => load(true),tick:() => load()};
}
