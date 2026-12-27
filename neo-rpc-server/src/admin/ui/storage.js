import { S, badge, esc, fmt, icon, pairs, row, section, stale, t, table } from './base.js';

const unknown = t('未知','Unknown');
const memberships = {
  online: t('在线','Online'),
  not_listed: t('尚未加入','Not listed'),
  maintenance: t('维护中','Maintenance'),
  offline: t('离线','Offline'),
};

function known(n) {
  return Number.isSafeInteger(n) && n >= 0;
}
function bytes(n) {
  if (!known(n)) return '—';
  const units = ['B','KiB','MiB','GiB','TiB','PiB'];
  let i = 0;
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
  return n.toLocaleString('en-US',{maximumFractionDigits:2})+' '+units[i];
}
function percent(ok,total) {
  return known(total) && total && known(ok) && ok <= total ?
    (100*ok/total).toLocaleString('en-US',{maximumFractionDigits:2})+'%' : '—';
}
function indication(ok,label,other=unknown) {
  const color = ok ? 'active' : ok === false ? 'stale' : '';
  return `<span class="indicator ${color}"><i class="dot ${color}"></i>${esc(ok ? label : other)}</span>`;
}
export function storageBadge(d) {
  if (stale(d)) return badge(t('数据过期','Stale'),'err','warn');
  if (!d.metrics_available) return badge(t('等待指标','Awaiting metrics'),'warn');
  if (d.service_ready) return badge(t('服务就绪','Service ready'),'ok','check');
  return badge(t('服务未就绪','Not ready'),'warn');
}

function gauge(value,yes,no) {
  if (value !== 0 && value !== 1) return indication(null,yes);
  return indication(value === 1,yes,no);
}

function guidance(d) {
  if (stale(d)) return t('上次采样已过期，请刷新后再检查状态。','Refresh to obtain a current sample.');
  if (!d.metrics_available) return t('暂未收到本机指标。请查看存储进程日志和 Prometheus 监听配置。',
    'No local metrics. Check the storage process log and Prometheus listener.');
  if (!d.service_ready) return t('请检查本地服务健康状态和各分片的写入权限。','Check local service health and shard write access.');
  if (d.netmap_online == null) return t('服务已就绪。尚未核实当前周期和成员表版本，请检查本地 gRPC 监听配置。',
    'Service ready. The current epoch and Netmap version are unconfirmed. Check the local gRPC listener.');
  if (!d.netmap_online) return t('网络映射未确认该节点在线，请核对存储节点身份和当前周期的成员列表。',
    'This node is not online in Netmap. Check the storage identity and membership for this epoch.');
  return t('服务就绪仅表示本地存储正常，网络成员状态以 Netmap 为准。',
    'Service readiness reflects local storage health. Network membership comes from Netmap.');
}

export function storage(root) {
  root.className = 'storage';
  function draw() {
    const view = S.overview;
    const d = stale(view) ? {} : view;
    const {shards, read_only_shards: readOnly} = d;
    const writable = known(shards) && known(readOnly) && readOnly <= shards ? fmt(shards-readOnly) : '—';
    const stats = [
      ['clock',t('当前周期','Epoch'),fmt(d.epoch ?? d.network_epoch)],
      ['roles',t('物理对象','Physical objects'),fmt(d.physical_objects)],
      ['pool',t('有效载荷','Payload'),bytes(d.payload_bytes)],
      ['storage',t('可写分片','Writable shards'),writable+' / '+fmt(shards)],
    ];
    const sizes = pairs([
      [t('声明容量','Declared capacity'),bytes(d.capacity_bytes)],
      [t('只读分片','Read-only shards'),fmt(readOnly)],
      [t('根对象','Root objects'),fmt(d.root_objects)],
      [t('巡检轮次','Policer cycles'),fmt(d.policer_cycles)],
    ]);
    const status = pairs([
      [t('存储进程','Storage process'),indication(d.process_running,t('运行中','Running'))],
      [t('网络成员','Netmap'),indication(d.netmap_online,memberships.online,memberships[d.netmap_status] ?? unknown)],
      [t('成员表版本 / 生成周期','Map version / epoch'),fmt(d.netmap_version)+' / '+fmt(d.netmap_epoch)],
      [t('分片巡检','Consistency'),gauge(d.policer_consistent,t('已同步','Consistent'),t('未同步','Pending'))],
      [t('对象放置','Placement'),gauge(d.placement_optimal,t('最优','Optimal'),t('待优化','Suboptimal'))],
    ]);
    const operations = table([t('操作','Operation'),t('请求次数','Requests'),t('成功次数','Successful'),t('成功率','Success rate')],[
      row(t('读取 GET','GET'),fmt(d.get_requests),fmt(d.get_successes),percent(d.get_successes,d.get_requests)),
      row(t('写入 PUT','PUT'),fmt(d.put_requests),fmt(d.put_successes),percent(d.put_successes,d.put_requests)),
    ]);
    root.innerHTML = `<section class="stats panel">${stats.map(([key,label,value]) =>
      `<div class="stat"><div>${icon(key)}${label}</div><strong>${value}</strong></div>`).join('')}</section>
      <div class="two">${section(t('存储分片','Storage shards'),sizes)}${section(t('节点状态','Node status'),status)}</div>` +
      section(t('对象请求','Object requests'),operations+
        `<p class="explanation">${icon('info')}${esc(guidance(view))}</p>`,
        `<span>${t('本次启动以来','Since startup')}</span>`);
  }
  return { refresh:draw, tick:draw, expire:draw };
}
