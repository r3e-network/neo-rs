// Offline UI regression. Run with node --test scripts/test_explorer_refresh.mjs.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import {runInNewContext} from 'node:vm';

const source = readFileSync(new URL('../neo-node/src/ops/explorer/explorer.js', import.meta.url), 'utf8');
const hash = char => '0x' + char.repeat(64);
const block = key => ({hash:hash(key), index:8, time:1700000000000, tx_count:0, tx:[]});
const page = (network, key) => ({network, height:8, kind:'blocks', data:[block(key)]});

// Execute the shipped module with a minimal document and a manual refresh clock.
// No sockets, real timers, DOM packages or installed browser are needed.
async function open(route, initial, lang='zh') {
  const elements = new Map();
  function element(selector) {
    if (!elements.has(selector)) elements.set(selector, {
      dataset:{}, classList:{toggle(){}}, setAttribute(){}, removeAttribute(){},
      replaceChildren(){this.innerHTML='';}, focus(){},
      setCustomValidity(message){this.error=message;}, reportValidity(){},
    });
    return elements.get(selector);
  }
  const location = {
    fragment:'#'+route, get hash(){return this.fragment;},
    set hash(value){this.fragment='#'+value.replace(/^#/,'');},
  };
  let visibility, navigate;
  const document = {
    documentElement:element('html'), hidden:false, querySelector:element,
    querySelectorAll:()=>[],
    addEventListener(name, handler) { if (name==='visibilitychange') visibility=handler; },
  };
  const window = {
    matchMedia:()=>({matches:false,addEventListener(){}}),
    scrollTo(){}, addEventListener(name, handler){ if (name==='hashchange') navigate=handler; },
  };
  const requests = [];
  let response = initial, scheduled;
  await runInNewContext(source, {
    document, window, location, AbortController, AbortSignal,
    localStorage:{getItem:key=>key==='neo.explorer.lang'?lang:null},
    setTimeout(callback) { scheduled = callback; return callback; },
    clearTimeout(callback) { if (scheduled === callback) scheduled = null; },
    fetch:async path => {
      requests.push(path);
      const value = response;
      const status = value?.status ?? (value===null?503:200);
      return {ok:status===200, status, json:async () => value};
    },
  });
  async function refresh(next) {
    assert.equal(typeof scheduled, 'function', 'expected a scheduled refresh');
    response = next;
    const callback = scheduled;
    scheduled = null;
    await callback();
  }
  function visible(show, next) {
    document.hidden = !show;
    response = next;
    visibility();
  }
  const content = ()=>element('#content').innerHTML;
  async function follow(path, next) {
    assert.ok(content().includes(`href="#${path}"`), 'missing link to '+path);
    location.hash=path;
    response=next;
    await navigate();
    assert.equal(requests.at(-1), '/chain/'+path);
  }
  async function search(value, next) {
    const before = location.hash;
    response=next;
    const input = element('form input');
    input.value=value;
    input.oninput();
    element('form').onsubmit({preventDefault(){}});
    if (before!==location.hash) await navigate();
    else await new Promise(setImmediate);
  }
  return {element, refresh, visible, location, content, document, requests, follow, search};
}

test('paging stays contiguous as a new tip appears between clicks', async () => {
  const list = (height,first) => ({network:41,height,kind:'blocks',
    data:Array.from({length:Math.min(first+1,8)}, (_,i)=>({...block('a'), index:first-i}))});
  const ui = await open('blocks/latest', list(16,16));
  await ui.follow('blocks/8',list(16,8));
  // A new block arrives before the previous page request reaches the server.
  await ui.follow('blocks/16',list(17,16));
  assert.ok(ui.content().includes('href="#lookup/9"'));
  await ui.follow('blocks/8',list(17,8));
  await ui.follow('blocks/0',list(17,0));
  assert.ok(ui.content().includes('href="#lookup/0"'));
  assert.ok(!ui.content().includes('blocks/-1'));
});

test('nonempty blocks link by height and hash to transactions and back', async () => {
  const row = {hash:hash('e'), sender:'test-payer', size:236, nonce:0x12345678,
    validuntilblock:256, sysfee:'20000000', netfee:'30000000'};
  const data = {...block('a'), previousblockhash:hash('b'), size:400, tx_count:1, tx:[row]};
  const latest = {network:41,height:8,kind:'blocks',data:[{...data,tx:undefined}]};
  const detail = {...latest,kind:'block',data};
  const tx = {...latest,kind:'transaction',height:9,data:{...row,blockhash:data.hash,
    blocktime:data.time,confirmations:2}};
  const ui = await open('blocks/latest', latest, 'en');
  assert.ok(ui.content().includes('href="#lookup/8"'));
  assert.ok(ui.content().includes('data-copy="'+data.hash+'"'));
  await ui.follow('lookup/'+data.hash,detail);
  assert.match(ui.content(), /Transactions · 1/);
  assert.ok(ui.content().includes('href="#lookup/'+data.previousblockhash+'"'));
  await ui.follow('lookup/'+row.hash,tx);
  for (const expected of ['0.20000000 GAS','0.30000000 GAS','test-payer','305,419,896','236 B','256']) {
    assert.ok(ui.content().includes(expected), expected);
  }
  assert.ok(ui.content().includes('href="#lookup/'+data.hash+'"'));
  await ui.follow('lookup/8',detail);
  await ui.search(row.hash.slice(2).toUpperCase(),tx);
  assert.equal(ui.requests.at(-1),'/chain/lookup/'+row.hash.slice(2).toUpperCase());
  assert.match(ui.content(), /Confirmations<\/dt><dd>2<\/dd>/);
  await ui.follow('lookup/'+data.hash,detail);
  await ui.search(' 8 ',detail);
  assert.equal(ui.requests.at(-1),'/chain/lookup/8');
  ui.element('form input').value='12';
  await ui.element('#refresh').onclick();
  assert.equal(ui.element('form input').value,'12');
  assert.equal(ui.requests.at(-1),'/chain/lookup/8');
});

test('failed searches keep the query and distinguish missing, busy and unavailable', async () => {
  const ui = await open('blocks/latest',page(41,'a'));
  const query = hash('a');
  await ui.search('4294967296');
  assert.ok(ui.element('form input').error);
  assert.deepEqual(ui.requests, ['/chain/blocks/latest']);
  await ui.search(query,null);
  assert.equal(ui.element('form input').value,query);
  assert.equal(ui.element('form input').error,'');
  assert.match(ui.document.title,/暂时无法读取账本/);
  await ui.refresh({status:400});
  assert.match(ui.document.title,/无效查询/);
  assert.match(ui.element('#alert').textContent,/十六进制/);
  await ui.refresh({status:429});
  assert.match(ui.element('#alert').textContent,/繁忙/);
  assert.notEqual(ui.element('#live').textContent,'LIVE');
  await ui.refresh({network:41, height:8, kind:'missing', data:null});
  assert.match(ui.document.title,/未找到记录/);
  assert.equal(ui.element('#alert').hidden,true);
  await ui.refresh({network:41, height:8, kind:'block', data:block('a')});
  assert.ok(ui.content().includes(query));
});

test('same-height replacements cannot leave old blocks marked LIVE', async () => {
  const ui = await open('blocks/latest', page(41,'a'));
  const live = ui.element('#live');
  assert.equal(live.textContent, 'LIVE');
  ui.element('form input').value = '42';
  await ui.refresh(page(42,'b'));
  assert.equal(ui.element('#network').textContent, 'PrivateNet · 42');
  assert.ok(ui.content().includes(hash('b')));
  await ui.refresh(null);
  assert.notEqual(live.textContent, 'LIVE');
  assert.equal(ui.element('#alert').hidden, false);
  await ui.refresh(page(42,'c'));
  assert.equal(live.textContent, 'LIVE');
  assert.ok(ui.content().includes(hash('c')));
  assert.equal(ui.element('form input').value, '42');
});

test('a history page keeps its position and notices a new first block', async () => {
  const history = key => ({...page(41,key), height:20});
  const ui = await open('blocks/8', history('a'));
  await ui.refresh(history('d'));
  assert.equal(ui.location.hash, '#blocks/8');
  assert.ok(ui.content().includes(hash('d')));
  assert.notEqual(ui.element('#live').textContent, 'LIVE');
});

test('block and transaction details follow the current ledger', async () => {
  const detail = {network:41, height:8, kind:'block', data:block('a')};
  const atHeight = await open('lookup/8', detail);
  await atHeight.refresh({...detail, data:block('b')});
  assert.ok(atHeight.content().includes(hash('b')));

  const tx = key => ({...detail, kind:'transaction', data:{hash:hash('e'), blockhash:hash(key)}});
  const byHash = await open('lookup/'+hash('e'), tx('a'));
  await byHash.refresh(tx('b'));
  assert.ok(byHash.content().includes(hash('b')));
  await byHash.refresh({network:42, height:8, kind:'missing', data:null});
  assert.equal(byHash.element('#network').textContent, 'PrivateNet · 42');
  assert.ok(!byHash.content().includes(hash('b')));
});

test('console links pin the requested network, record kind and hash through refresh',async()=>{
  const id = hash('a'), network=0xffffffff;
  const detail = {network, height:8, kind:'transaction',data:{hash:id,confirmations:1,vmstate:'HALT'}};
  const ui = await open('tx/'+network+'/'+id, {network,height:7,kind:'missing',data:null}, 'en');
  assert.deepEqual(ui.requests,['/chain/lookup/'+id]);
  assert.match(ui.content(),/Only confirmed/);
  await ui.refresh(detail);
  assert.match(ui.content(),/HALT/);
  for (const bad of [{...detail,network:0}, {...detail,data:{...detail.data,hash:hash('e')}},
      {...detail,kind:'block',data:block('a')}, {network:412,height:8,kind:'missing',data:null}]) {
    await ui.refresh(bad);
    assert.equal(ui.content(),'');
    assert.equal(ui.element('#updated').textContent,'');
    assert.match(ui.element('#alert').textContent,/network or record differs/);
    await ui.refresh(detail);
    assert.match(ui.content(),/HALT/);
    assert.equal(ui.element('#alert').hidden,true);
  }
  await ui.search(id.toUpperCase(),{...detail,network:0});
  assert.equal(ui.location.hash,'#tx/'+network+'/'+id);
  assert.equal(ui.content(),'');
  const common = await open('block/0/'+id,{network:0,height:8,kind:'block',data:block('a')},'en');
  assert.deepEqual(common.requests,['/chain/lookup/'+id]);
  assert.match(common.content(),/0xaaaa/);
  await common.refresh({...detail,network:0});
  assert.equal(common.content(),'');
});

test('confirmation and execution are separate and a late result repaints the current height', async () => {
  const detail = vmstate => ({network:41, height:8, kind:'transaction', data:{
    hash:hash('e'), blockhash:hash('a'), confirmations:1, vmstate,
  }});
  const ui = await open('lookup/'+hash('e'), detail(null), 'en');
  assert.match(ui.content(), /VM state<\/dt><dd>Unavailable<\/dd>/);
  await ui.refresh(detail('FAULT'));
  assert.match(ui.content(), /FAULT/);
  assert.doesNotMatch(ui.content(), /HALT/);
  await ui.refresh(detail('HALT'));
  assert.match(ui.content(), /HALT/);
  assert.doesNotMatch(ui.content(), /FAULT/);
  await ui.refresh(detail('NONE'));
  assert.match(ui.content(), /VM state<\/dt><dd>Unavailable<\/dd>/);
});

test('execution evidence can change at the same height without changing the ledger VM state', async () => {
  const tx = (execution_evidence, vmstate='HALT') => ({network:41, height:8, kind:'transaction', data:{
    hash:hash('e'), blockhash:hash('a'), blockindex:8, confirmations:1, vmstate, execution_evidence,
  }});
  for (const lang of ['zh','en']) {
    const ui = await open('lookup/'+hash('e'), tx('ledger_only'), lang);
    const check = (zh, en)=>assert.ok(ui.content().includes(lang==='zh'?zh:en), lang==='zh'?zh:en);
    check('执行证据','Execution evidence');
    check('仅账本','Ledger only');
    await ui.refresh(tx('consistent'));
    check('账本与应用日志一致','Ledger and application log agree');
    await ui.refresh(tx('log_only'));
    check('仅应用日志','Application log only');
    for (const [code,zh,en,state] of [
      ['conflict','账本与应用日志不一致','Ledger and application log disagree','HALT'],
      ['ambiguous_log','应用日志无法确认唯一结果','Application log is inconclusive','HALT'],
      ['invalid_ledger','账本执行状态无效','Invalid ledger VM state',null],
    ]) {
      await ui.refresh(tx(code,state));
      check('已收录','Included');
      check(zh,en);
      check('请复核','Review required');
      assert.match(ui.content(), /class="review"/);
      assert.doesNotMatch(ui.content(), /class="halt"/);
      if (state) assert.match(ui.content(), /HALT/);
    }
    await ui.refresh(tx('unknown',null));
    check('暂无执行证据','No execution evidence');
    assert.doesNotMatch(ui.content(), /class="review"|HALT|FAULT/);
    await ui.refresh(tx('consistent'));
    assert.match(ui.content(), /class="halt">HALT/);
  }
});

test('an inclusion index remains visible without a local block or timestamp', async () => {
  const tx = data => ({network:41, height:8, kind:'transaction', data:{
    hash:hash('e'), confirmations:9, blockindex:0, blockhash:null, blocktime:null, ...data,
  }});
  const ui = await open('lookup/'+hash('e'), tx(), 'en');
  assert.match(ui.content(), /Block height<\/dt><dd>0<\/dd>/);
  assert.match(ui.content(), /Time<\/dt><dd>—<\/dd>/);
  assert.match(ui.content(), /disabled>View block/);
  assert.doesNotMatch(ui.content(), /#lookup\/|Invalid Date/);
  await ui.refresh(tx({blockindex:3,confirmations:6}));
  assert.match(ui.content(), /Block height<\/dt><dd>3<\/dd>/);
  assert.match(ui.content(), /Confirmations<\/dt><dd>6<\/dd>/);
  const included = {blockindex:3,confirmations:6,blockhash:hash('a')};
  await ui.refresh(tx(included));
  assert.ok(ui.content().includes('href="#lookup/'+hash('a')+'"'));
  assert.ok(ui.content().includes('href="#lookup/3"'));
  await ui.refresh(tx({...included,blocktime:1700000000000}));
  assert.match(ui.content(), /Time<\/dt><dd>[^<]*2023/);
});

test('a suspended page waits for a fresh response and ignores the old one', async () => {
  const ui = await open('blocks/latest', page(41,'a'));
  const live = ui.element('#live');
  let finish;
  const old = ui.refresh(new Promise(resolve=>{ finish=resolve; }));
  ui.visible(false);
  assert.notEqual(live.textContent, 'LIVE');
  ui.visible(true, page(42,'b'));
  assert.notEqual(live.textContent, 'LIVE');
  await new Promise(setImmediate);
  assert.equal(live.textContent, 'LIVE');
  finish(page(41,'c'));
  await old;
  assert.ok(ui.content().includes(hash('b')));
  live.onclick();
  ui.visible(false);
  ui.visible(true, page(43,'d'));
  await new Promise(setImmediate);
  assert.notEqual(live.textContent, 'LIVE');
  assert.ok(ui.content().includes(hash('b')));
  live.onclick();
  assert.notEqual(live.textContent, 'LIVE');
  await new Promise(setImmediate);
  assert.equal(live.textContent, 'LIVE');
  assert.ok(ui.content().includes(hash('d')));
});
