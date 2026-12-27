// Read-only by construction. Navigation stays in the fragment, so links
// to confirmed blocks and transactions can be copied without a router.
const $ = s=>document.querySelector(s);
function preference(key,value) {
  try {
    if (value) localStorage.setItem('neo.explorer.'+key,value);
    return localStorage.getItem('neo.explorer.'+key);
  } catch {return null;}
}
const en=preference('lang')==='en', t=(zh,english)=>en ? english : zh;
const locale=t('zh-CN','en-US');
document.documentElement.lang=locale;
if(en) for (const node of document.querySelectorAll('[data-en]')) node.textContent=node.dataset.en;
for (const button of document.querySelectorAll('[data-lang]')) {
  button.setAttribute('aria-pressed', String(button.dataset.lang===t('zh','en')));
  button.onclick=()=>{ if (preference('lang',button.dataset.lang)) location.reload(); };
}
const icons={
  sun:'M12 1v3 M12 20v3 M1 12h3 M20 12h3 M4 4l2 2 M18 18l2 2 M4 20l2-2 M18 6l2-2 M6 12a6 6 0 1 0 12 0 6 6 0 1 0-12 0',
  moon:'M20 15A9 9 0 0 1 9 4 9 9 0 1 0 20 15Z',
  copy:'M9 9h12v12H9z M15 6V3H3v12h3',
  cube:'M2 7 12 2l10 5v10l-10 5-10-5Z M2 7l10 5 10-5 M12 12v10',
  clock:'M2 12a10 10 0 1 0 20 0 10 10 0 1 0-20 0 M12 6v6l4 2',
  layers:'M2 7l10-5 10 5-10 5z M2 12l10 5 10-5 M2 17l10 5 10-5',
  prev:'M21 12H3 M10 5l-7 7 7 7', next:'M3 12h18 M14 5l7 7-7 7',
  refresh:'M3 11a9 9 0 0 1 15-6l3 3m0-6v6h-6 M21 13a9 9 0 0 1-15 6l-3-3m0 6v-6h6',
};
const svg=name=>`<svg viewBox="0 0 24 24" aria-hidden="true"><path d="${icons[name]}"/></svg>`;
const esc=value=>String(value??'—').replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'})[c]);
const fmt=n=>n==null?'—':Number(n).toLocaleString('en-US');
const date=(ms,detail=false)=>ms ? esc(new Date(ms).toLocaleString(locale,{
  ...(detail?{year:'numeric'}:{}), month:'2-digit',day:'2-digit',hourCycle:'h23',hour:'2-digit',minute:'2-digit',second:'2-digit',
})) : '—';
const time=ms=>ms ? esc(new Date(ms).toLocaleTimeString(locale,{hourCycle:'h23'})) : '—';
function gas(raw) {
  if (raw==null || !/^\d+$/.test(raw)) return '—';
  const digits=String(raw).padStart(9,'0');
  return digits.slice(0,-8)+'.'+digits.slice(-8)+' GAS';
}
function theme(mode) {
  document.documentElement.dataset.theme=mode;
  $('#theme').innerHTML=svg(mode==='dark'?'moon':'sun');
  $('#theme').setAttribute('aria-label',t('切换主题','Switch theme'));
}
theme(preference('theme')||'light');
$('#theme').onclick=()=>{
  const mode=document.documentElement.dataset.theme==='dark'?'light':'dark';
  preference('theme',mode);theme(mode);
};
const input=$('form input');
const hint=t('输入区块高度、区块哈希或交易哈希','Enter a height, block hash or transaction hash');
input.setAttribute('aria-label',hint);
$('#refresh').innerHTML=svg('refresh');
$('#refresh').setAttribute('aria-label',t('刷新','Refresh'));

let timer,active,paused=false,latest=null,shown=null,notice;
const title=t('区块浏览器','Block explorer'),hashLabel=t('区块哈希','Block hash');
const compact=window.matchMedia('(max-width:640px)'),narrow=window.matchMedia('(max-width:1150px)');
function updateHint(){
  input.placeholder=compact.matches?t('区块高度或哈希、交易哈希','Height or hash'):hint;
}
updateHint();
compact.addEventListener('change',updateHint);
const short=hash=>hash.slice(0,compact.matches?6:narrow.matches?18:44)+'…'+hash.slice(-4);
const link=(id,label)=>`<a href="#lookup/${esc(id)}">${esc(label??id)}</a>`;
function copy(value,brief=false,clickable=false){
  if (!value) return '—';
  const label=brief?short(value):value;
  return `<span class="copy"><code>${clickable?link(value,label):esc(label)}</code>
    <button aria-label="${t('复制','Copy')}" data-copy="${esc(value)}">${svg('copy')}</button></span>`;
}
const pairs=rows=>`<dl>${rows.map(([name,value])=>`<div><dt>${name}</dt><dd>${value}</dd></div>`).join('')}</dl>`;
const table=(headers,rows,style='')=>`<div class="scroll"><table class="${style}"><thead><tr>
  ${headers.map(h=>`<th>${h}</th>`).join('')}</tr></thead><tbody>${rows.map(row=>`<tr>
  ${row.map(cell=>`<td>${cell}</td>`).join('')}</tr>`).join('')}</tbody></table></div>`;
function pager(label,id,next=false) {
  const text=next?label+svg('next'):svg('prev')+label;
  return id==null ? `<button class="bordered" disabled>${text}</button>` :
    `<a class="bordered ${next?'next':''}" href="#${id}">${text}</a>`;
}
const home=()=>pager(t('最新区块','Latest blocks'),'blocks/latest');
function blocks({data:list,height}) {
  const first=list[0].index, from=list.at(-1).index;
  // Pin both directions. A new tip between clicks must not skip a block.
  const prev=first===height?null:'blocks/'+Math.min(first+8,height);
  return table([t('高度','Height'),hashLabel,t('出块时间','Time'),t('主节点','Primary'),t('交易数','Transactions'),t('大小','Size')],
    list.map(b=>[link(b.index,fmt(b.index)),copy(b.hash,true,true),
      compact.matches?'<time title="'+date(b.time,true)+'">'+time(b.time)+'</time>':date(b.time),
      '#'+fmt(b.primary),fmt(b.tx_count),
      b.size==null?'—':fmt(b.size)+' B']),'blocks') +
    `<footer><span>${t('共 ','Total ')}${fmt(height+1)}${t(' 个区块',' blocks')}</span>
      ${pager(t('上一页','Previous'),prev)}${pager(t('下一页','Next'),from?'blocks/'+(from-1):null,true)}</footer>`;
}

const txHash=t('交易哈希','Transaction hash'), sender=t('发送方','Sender');
const sysfee=t('系统费','System fee'),netfee=t('网络费','Network fee');
const partial=t('本地仅保留交易索引，无法读取完整交易。','This node retains only the transaction index.');
function block({data:b,height}) {
  const details=pairs([
    [hashLabel,copy(b.hash)],[t('区块高度','Height'),fmt(b.index)],
    [t('出块时间','Time'),date(b.time,true)],[t('确认数','Confirmations'),fmt(height-b.index+1)],
    [t('主节点序号','Primary index'),'#'+fmt(b.primary)],[t('区块大小','Size'),b.size==null?'—':fmt(b.size)+' B'],
    [t('前一区块','Previous block'),b.index?copy(b.previousblockhash,false,true):t('创世区块','Genesis')],
    [t('默克尔根','Merkle root'),copy(b.merkleroot)],
    [t('下一轮共识地址','Next consensus'),copy(b.nextconsensus)],
  ]);
  return details+`<h3>${t('区块交易','Transactions')} · ${fmt(b.tx_count)}</h3>`+
    (b.size==null?`<p class="empty">${partial}</p>`:'')+
    (b.tx.length?table([txHash,sender,sysfee,netfee],b.tx.map(tx=>[
      copy(tx.hash,true,true),esc(tx.sender),gas(tx.sysfee),gas(tx.netfee)])):
      `<p class="empty">${t('此区块没有交易','This block has no transactions.')}</p>`)+
    `<footer>${home()}<span></span>
      ${pager(t('前一区块','Previous'),b.index?'lookup/'+(b.index-1):null)}
      ${pager(t('后一区块','Next'),b.index<height?'lookup/'+(b.index+1):null,true)}</footer>`;
}
const evidenceLabels=new Map([
  ['consistent',t('账本与应用日志一致','Ledger and application log agree')],
  ['ledger_only',t('仅账本','Ledger only')],
  ['log_only',t('仅应用日志','Application log only')],
  ['unknown',t('暂无执行证据','No execution evidence')],
]);
const reviewReasons=new Map([
  ['conflict',t('账本与应用日志不一致','Ledger and application log disagree')],
  ['ambiguous_log',t('应用日志无法确认唯一结果','Application log is inconclusive')],
  ['invalid_ledger',t('账本执行状态无效','Invalid ledger VM state')],
]);
function execution({vmstate,execution_evidence:source}) {
  const reason=reviewReasons.get(source);
  let state=t('暂无结果','Unavailable');
  if(vmstate==='HALT' || vmstate==='FAULT') {
    // A disputed ledger value is useful for review, but is not a success badge.
    state=reason?`<strong>${vmstate}</strong> (${t('账本','ledger')})`:
      `<strong class="${vmstate.toLowerCase()}">${vmstate}</strong>`;
  }
  const rows=[[t('执行结果','VM state'),state]];
  if(source!=null) {
    const note=reason?`<strong class="review">${t('请复核','Review required')} · ${reason}</strong>`:
      evidenceLabels.get(source)??t('未知来源','Unknown source');
    rows.push([t('执行证据','Execution evidence'),note]);
  }
  return rows;
}
function transaction({data:tx,height}) {
  // Older responses only include the tip and confirmations from the same snapshot.
  const index=tx.blockindex??(height+1-tx.confirmations);
  return pairs([[txHash,copy(tx.hash)],
    [t('收录状态','Inclusion'),t('已收录','Included')],
    [hashLabel,copy(tx.blockhash,false,true)],
    ...(Number.isSafeInteger(index) && index>=0 && index<=height ?
      [[t('区块高度','Block height'),tx.blockhash?link(index,fmt(index)):fmt(index)]] : []),
    [t('确认时间','Time'),date(tx.blocktime,true)],
    [t('确认数','Confirmations'),fmt(tx.confirmations)],
    ...execution(tx),
    ...(tx.size==null?[]:[[sender,copy(tx.sender)],[netfee,gas(tx.netfee)],[sysfee,gas(tx.sysfee)],
      [t('大小','Size'),fmt(tx.size)+' B'],['Nonce',fmt(tx.nonce)],
      [t('有效高度','Valid until'),fmt(tx.validuntilblock)]])])+
    (tx.size==null?`<p class="empty">${partial}</p>`:'')+
    `<footer>${home()}${pager(t('查看区块','View block'),tx.blockhash?'lookup/'+tx.blockhash:null,true)}</footer>`;
}
function heading(text) {
  $('h2').textContent=text;
  document.title=text+' · '+title+' · neo-rs';
}
function show(view) {
  const {kind,network:magic,data}=view;
  $('#network').textContent=(magic===0x334f454e?'MainNet':magic===0x3554334e?'TestNet':'PrivateNet')+' · '+magic;
  const main=kind==='blocks' && data[0].index===view.height;
  const names={blocks:main?t('最新区块','Latest blocks'):t('区块列表','Blocks'),
    block:t('区块','Block')+' #'+fmt(data?.index),transaction:t('交易详情','Transaction'),
    missing:t('未找到记录','No matching record')};
  heading(names[kind]);
  $('#stats').hidden=!main;
  if(main) {
    const tip=data[0];
    $('#stats').innerHTML=[['cube',t('最新区块','Latest block'),fmt(tip.index)],
      ['clock',t('最新出块时间','Block time'),time(tip.time)],
      ['layers',t('最新区块交易','Transactions'),fmt(tip.tx_count)]].map(([key,label,text])=>
      `<div>${svg(key)}${label}<b>${text}</b></div>`).join('');
  }
  const area=$('#content'),left=$('.scroll')?.scrollLeft||0;
  area.innerHTML=kind==='transaction'?transaction(view):kind==='block'?block(view):kind==='blocks'?blocks(view):
    `<p class="empty">${t('请核对当前网络。这里只能查询本机已确认的区块与交易。','Check the network. Only confirmed records on this node are searchable.')}</p><footer>${home()}</footer>`;
  if ($('.scroll')) $('.scroll').scrollLeft=left;
}

const route=()=>location.hash.slice(1)||'blocks/latest';
// A restarted listener can serve a different chain at exactly the same height.
// Keep the current search and page, but compare their committed records too.
function changed(view) {
  if (!shown || view.network!==shown.network || view.height!==shown.height || view.kind!==shown.kind) return true;
  const first=v=>v.kind==='blocks'?v.data[0]:v.data;
  const before=first(shown),after=first(view);
  return ['hash','size','blockhash','blockindex','blocktime','confirmations','vmstate','execution_evidence']
    .some(key=>before?.[key]!==after?.[key]);
}
function live() {
  const current=route()==='blocks/latest';
  const ok=!!shown && latest===route() && !paused && !document.hidden && $('#alert').hidden;
  document.documentElement.classList.toggle('online',ok);
  $('#live').textContent=!current?t('返回最新','Latest'):paused?t('已暂停','Paused'):ok?'LIVE':t('连接中','Connecting');
  $('#live').title=!current?t('最新区块','Latest blocks'):paused?t('恢复自动刷新','Resume updates'):t('暂停自动刷新','Pause updates');
}
function warn(message) {
  $('#alert').hidden=!message;
  $('#alert').textContent=message;
}
const validId=/^(?:[0-9]{1,10}|(?:0x)?[0-9a-f]{64})$/i;
const invalidId=t('请输入有效的高度或 64 位十六进制哈希。','Enter a height or a 64-digit hexadecimal hash.');
// A console handoff is pinned to a network, object type and hash. A
// restarted local port can serve another chain between two refreshes.
function handoff(page) {
  const parts=/^(tx|block)\/(0|[1-9][0-9]{0,9})\/(0x[0-9a-f]{64})$/.exec(page);
  if (!parts || Number(parts[2])>0xffffffff) return null;
  return {kind:parts[1]==='tx'?'transaction':'block', network:Number(parts[2]), hash:parts[3]};
}

async function load(navigate=false) {
  clearTimeout(timer);
  active?.abort();
  const task=active=new AbortController();
  const page=route();
  const expected=handoff(page);
  const query=expected?'lookup/'+expected.hash:page;
  const [type,id,extra]=query.split('/');
  let status;
  if(navigate) {
    $('#stats').hidden=true;
    $('#content').replaceChildren();
    $('#updated').textContent='';
    heading(t('正在读取…','Loading…'));
    warn('');
    window.scrollTo(0,0);
    shown=null;
    input.value=type==='lookup' && validId.test(id) ? id : '';
    input.setCustomValidity('');
  }
  live();
  $('#records').setAttribute('aria-busy','true');
  try {
    if (extra!==undefined || !(type==='blocks' && /^(latest|[0-9]{1,10})$/.test(id) ||
        type==='lookup' && validId.test(id)) || (id.length<=10 && Number(id)>4294967295)) {
      location.replace('#blocks/latest');
      return;
    }
    const response=await fetch('/chain/'+query,{
      credentials:'omit',cache:'no-store',redirect:'error',
      signal:AbortSignal.any([task.signal,AbortSignal.timeout(12000)]),
    });
    status=response.status;
    if (!response.ok) throw new Error('Unavailable');
    const data=await response.json();
    if(task!==active || page!==route()) return;
    if(expected && (data?.network!==expected.network ||
        (data.kind!=='missing' && (data.kind!==expected.kind || data.data?.hash!==expected.hash)))) {
      shown=null;
      latest=null;
      $('#network').textContent='';
      $('#updated').textContent='';
      $('#stats').hidden=true;
      $('#content').replaceChildren();
      heading(t('无法核对查询结果','Lookup mismatch'));
      warn(t('本机网络或记录与管理台链接不一致。请核对网络魔数和哈希。',
        'The network or record differs from the console link. Check the network magic and hash.'));
      return;
    }
    if (page!==latest || changed(data)) show(data);
    shown=data;
    latest=page;
    $('#updated').textContent=t('更新于 ','As of ')+time(Date.now());
    warn('');
    if(navigate) $('h2').focus({preventScroll:true});
  } catch {
    if(task!==active || page!==route()) return;
    if(!shown) {
      $('#network').textContent='';
      heading(status===429?t('查询繁忙','Explorer busy'):status===400?
        t('无效查询','Invalid query'):t('暂时无法读取账本','Ledger unavailable'));
    }
    warn(status===429?t('查询繁忙，请稍后重试。','The explorer is busy. Try again shortly.'):status===400?invalidId:
      t('暂时无法读取最新数据，请确认节点正在运行后刷新。','Latest data is unavailable. Check the node and refresh.'));
  } finally {
    if(task===active) {
      $('#records').removeAttribute('aria-busy');
      live();
      if(!paused && !document.hidden) timer=setTimeout(()=>load(),5000);
    }
  }
}
function suspend() {
  clearTimeout(timer);
  active?.abort();
  active=null;
  latest=null;
  $('#records').removeAttribute('aria-busy');
  live();
}
$('#live').onclick=()=>{
  if(route()!=='blocks/latest') { location.hash='blocks/latest';return; }
  paused=!paused;
  if(paused) suspend();
  else load();
};
$('form').onsubmit=event=>{
  event.preventDefault();
  const id=input.value.trim();
  if(!validId.test(id) || id.length<=10 && Number(id)>4294967295) {
    input.setCustomValidity(invalidId);
    input.reportValidity();return;
  }
  const dest='lookup/'+id;
  if(route()===dest || handoff(route())?.hash==='0x'+id.replace(/^0x/i,'').toLowerCase()) load(true);
  else location.hash=dest;
};
input.oninput=()=>input.setCustomValidity('');
$('#refresh').onclick=()=>load();
$('#content').onclick=async event=>{
  const copy=event.target.closest('[data-copy]');
  if(!copy) return;
  const toast=$('#toast');
  try {
    await navigator.clipboard.writeText(copy.dataset.copy);
    toast.textContent=t('已复制','Copied');
  } catch {toast.textContent=t('浏览器不允许复制','Clipboard unavailable');}
  toast.hidden=false;
  clearTimeout(notice);
  notice=setTimeout(()=>toast.hidden=true,2400);
};
document.addEventListener('visibilitychange',()=>{
  if(document.hidden) suspend();
  else if(!paused) load();
});
window.addEventListener('hashchange',()=>load(true));
for(const mq of [compact,narrow]) mq.addEventListener('change',()=>{if(shown)show(shown);});
load(true);
