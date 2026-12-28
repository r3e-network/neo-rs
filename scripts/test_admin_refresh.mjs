// Offline page tests. Run with node --test scripts/test_admin_refresh.mjs.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import {runInNewContext} from 'node:vm';

// The embedded modules use named imports and exports. Evaluate the shipped
// functions in isolation with a small page, no listener and no real clock.
function open(name, language = 'zh', consoleAttribute, fetch, hostname='127.0.0.1') {
  const elements = new Map(), handlers = new Map(), replies = new Map();
  const dialogs = [], forms = [], calls = [], requests = [], changes = [], notices = [], submits = [];
  let now = 10, timer;
  const element = selector => {
    if (!elements.has(selector)) elements.set(selector, {
      value:'', innerHTML:'', dataset:{}, matches:()=>false, classList:{toggle(){}}, firstElementChild:{},
      querySelector:element, contains:()=>false, focus(){}, removeAttribute(){}, setAttribute(){},
      addEventListener(type,listener){ handlers.set(type+' '+selector,listener); },
      replaceChildren(){ this.innerHTML = ''; },
    });
    return elements.get(selector);
  };
  const root = {
    isConnected:true, innerHTML:'', querySelector:element, querySelectorAll:()=>[],
    dispatchEvent(){}, closest:()=>root, classList:{add(){},remove(){}},
  };
  elements.set('#modal',new EventTarget());
  const document = {documentElement:{hasAttribute:key=>key===consoleAttribute,dataset:{}},
    querySelector:element,querySelectorAll:()=>[],addEventListener(){}};
  const window = {confirm:()=>false, dispatchEvent(){}, scrollTo(){},
    addEventListener(type,listener){handlers.set('window '+type,listener);}};
  const modules = new Map();
  function load(file) {
    if (modules.has(file)) return modules.get(file);
    const source = readFileSync(new URL('../neo-rpc-server/src/admin/ui/'+file, import.meta.url), 'utf8');
    const names = [...source.matchAll(/^export (?:async )?(?:function|const) ([\w$]+)/gm)].map(m=>m[1]);
    const script = source.replace(/^import (\{[^}]+\}) from '(\.\/[\w-]+\.js)';/gm, "const $1 = load('$2');")
      .replace(/^export /gm, '');
    // The console entry point awaits its initial session before mounting a page.
    const entry = file==='./app.js' ? '(async()=>{\n'+script+'\n})()' : script+'\n({'+names.join(',')+'})';
    const result = runInNewContext(entry, {
      load, document, window, AbortController, AbortSignal, Event, CustomEvent, TextEncoder, fetch, performance:{now:()=>now},
      location:{hostname,reload:()=>calls.push('reload')}, ResizeObserver:class { observe(){} disconnect(){} },
      URL, URLSearchParams, matchMedia:()=>({matches:false,addEventListener(){}}),
      setTimeout(fn,ms){ timer = {fn,ms}; return fn; },
      clearTimeout(fn){ if (timer?.fn === fn) timer = undefined; },
      localStorage:{getItem:()=>language},
    }, {filename:file});
    modules.set(file,result);
    return result;
  }
  const base = load('./base.js');
  const request = base.api;
  Object.assign(base,{
    on:(_,type,selector,handler)=>handlers.set(type+' '+selector,handler),
    toast:message=>notices.push(message),
    api:async (path,method,body,headers)=>{
      calls.push(path);
      requests.push({path,method,body,headers});
      assert.ok(replies.has(path),path);
      const reply = replies.get(path);
      if (reply instanceof Error) throw reply;
      return reply;
    },
    dialog:async (title,html,submit)=>{
      dialogs.push(title);
      forms.push(html);
      submits.push(submit);
      if (replies.has(title)) return replies.get(title);
      throw new Error('cancelled by test');
    },
    change:async (path,body,options)=>{
      changes.push({path,body,options});
      const reply = replies.get(path);
      if (reply instanceof Error) throw reply;
      return reply ?? {};
    },
  });
  const S = base.S;
  S.overview = {role:'consensus', freshUntil:100, capabilities:{profile:true,sign:true}};
  S.session = {session_id:'current', signing_enabled:false, otp_enabled:false};
  if (name === 'app') {
    S.overview = null;
    replies.set('/session',{...S.session,authenticated:true});
  }
  const module = load('./'+name+'.js');
  const event = (type,selector,target,detail)=>handlers.get(type+' '+selector)(target,detail);
  const tab = tab=>event('click','[data-tab]',{dataset:{tab}});
  function timeout(ms=30000) {
    assert.equal(timer.ms,ms);
    const {fn} = timer;
    timer = undefined;
    now += ms;
    return fn();
  }
  return {root, module, S, replies, event, tab, dialogs, forms, changes, calls, requests, submits, notices, element, window, timeout,
    request, advance:ms=>{now+=ms;}, pendingTimer:()=>timer?.ms};
}

for (const burst of [1,2]) {
  test('overlapping dashboard reads respect burst capacity '+burst,async()=>{
    const next = () => new Promise(setImmediate);
    const arrivals = [];
    let finish;
    const pending = new Promise(resolve=>{finish=resolve;});
    const ui = open('base','en',undefined,async(path)=>{
      arrivals.push(path);
      if (path === '/api/overview') await pending;
      return { ok:true, headers:{get:()=>null}, text:async()=> 'ok' };
    });
    Object.assign(ui.S.session,{burst,requests_per_second:1});
    const first = ui.request('/overview');
    const second = ui.request('/security/access');
    await next();
    assert.deepEqual(arrivals,['/api/overview']);
    if (burst === 1) {
      assert.equal(ui.pendingTimer(),undefined);
      ui.advance(350);
      finish();
      await first;
      await next();
    }
    assert.ok(ui.pendingTimer() >= 1000);
    ui.timeout(ui.pendingTimer());
    await second;
    assert.deepEqual(arrivals,['/api/overview','/api/security/access']);
    finish();
    await first;
  });
}

test('a queued refresh sees the new policy only after the save succeeds',async()=>{
  const arrivals = [];
  let finish;
  const pending = new Promise(resolve=>{finish=resolve;});
  const ui = open('base','en',undefined,async(path,options)=>{
    arrivals.push([path,options.method]);
    if (options.method === 'PUT') await pending;
    return {ok:true,headers:{get:()=>null},text:async()=> 'ok'};
  });
  Object.assign(ui.S.session,{burst:10,requests_per_second:10});
  const policy = {burst:1,requests_per_second:1};
  const save = ui.request('/security/access','PUT',{action:'set',policy});
  const read = ui.request('/overview');
  await new Promise(setImmediate);
  assert.equal(ui.pendingTimer(),undefined);
  assert.equal(ui.S.session.burst,10);
  ui.advance(350);
  finish();
  await save;
  await new Promise(setImmediate);
  assert.equal(ui.S.session.burst,1);
  assert.deepEqual(arrivals,[['/api/security/access','PUT']]);
  assert.ok(ui.pendingTimer() >= 1000);
  ui.timeout(ui.pendingTimer());
  await read;
  assert.deepEqual(arrivals.at(-1),['/api/overview','GET']);
});

test('a restored session starts pacing at receipt of the session response',async()=>{
  const ui = open('base','en',undefined,async path=>{
    if (path === '/api/session') ui.advance(350);
    return {ok:true,headers:{get:()=>'application/json'},json:async()=>({burst:1,requests_per_second:1})};
  });
  ui.S.session = null;
  ui.S.session = await ui.request('/session');
  const read = ui.request('/overview');
  await new Promise(setImmediate);
  assert.ok(ui.pendingTimer() >= 1000);
  ui.timeout(ui.pendingTimer());
  await read;
});

test('a short rate limit retries a read once and never repeats a write',async()=>{
  for (const method of ['GET','POST']) {
    let attempts = 0;
    const ui = open('base','en',undefined,async()=>{
      attempts++;
      return {ok:false,status:429,headers:{get:key=>key==='retry-after'?'1':null},text:async()=>''};
    });
    const failed = assert.rejects(ui.request('/review',method),{status:429,retry:1});
    await new Promise(setImmediate);
    assert.equal(attempts,1);
    if (method === 'GET') {
      assert.ok(ui.pendingTimer() >= 1000);
      ui.timeout(ui.pendingTimer());
    }
    await failed;
    assert.equal(attempts,method==='GET'?2:1);
    assert.equal(ui.pendingTimer(),undefined);
  }
});

test('diagnosis follows the live service while provider removal follows the saved profile', async () => {
  for (const lang of ['zh','en']) {
    const ui = open('assistant',lang);
    ui.S.overview.capabilities.diagnostics = true;
    ui.S.overview.snapshot = {peer_count:0};
    ui.replies.set('/history?hours=1',{samples:[]});
    const page = ui.module.assistant(ui.root);
    for (const live of [false,true]) {
      const local = {kind:'ollama',model:'local',endpoint:'http://127.0.0.1:11434'};
      const info = {status:{enabled:live},revision:'a',config:{enabled:!live,model_provider:local}};
      ui.replies.set('/ai-agent', info);
      await page.refresh();
      const button = ui.root.innerHTML.match(/<button id="diagnose"[^>]*>/)[0];
      assert.equal(button.includes('disabled'), !live);
      assert.match(ui.root.innerHTML,/name="remove_model_provider"/);
      local.credential_env = 'HOST_REFERENCE';
      await page.refresh();
      assert.doesNotMatch(ui.root.innerHTML,/name="remove_model_provider"/);
    }
  }
});

test('model removal preserves a host-configured interval and validates edits only', async () => {
  for (const configured of [20, 86400001]) {
    const ui = open('assistant','en');
    ui.S.overview.capabilities.diagnostics = true;
    ui.S.overview.snapshot = {peer_count:0};
    ui.replies.set('/history?hours=1',{samples:[]});
    const model = {kind:'ollama',model:'local',endpoint:'http://127.0.0.1:11434'};
    ui.replies.set('/ai-agent',{status:{},revision:'rev',config:{sampling_interval_ms:configured,model_provider:model}});
    const page = ui.module.assistant(ui.root);
    await page.refresh();
    const input = ui.root.innerHTML.match(/<input name="sampling"[^>]*>/)[0];
    assert.doesNotMatch(input, /min="100"|max="86400000"/);
    const sampling = {valueAsNumber:configured};
    const elements = {sampling,remove_model_provider:{checked:true},endpoint:{value:model.endpoint},model:{value:model.model}};
    for (const key of ['enabled','observe_only','kill_switch','audit_enabled']) elements[key] = {checked:true};
    const submit = () => ui.event('submit','#ai-form',{elements});
    await submit();
    assert.equal(ui.changes[0].body.remove_model_provider, true);
    assert.ok(!('sampling_interval_ms' in ui.changes[0].body));
    for (const invalid of [NaN,99,100.5,86400002]) {
      sampling.valueAsNumber = invalid;
      await assert.rejects(submit(), /100/);
    }
    assert.equal(ui.changes.length,1);
    for (const valid of [100,86400000]) {
      sampling.valueAsNumber = valid;
      await submit();
      assert.equal(ui.changes.at(-1).body.sampling_interval_ms,valid);
    }
  }
});

for (const [attribute,path] of [[undefined,'/overview'],['data-devnet','/network'],['data-neofs','/neofs']]) {
  test(path+' offers a guarded reload when a different console takes over the port', async () => {
    for (const lang of ['zh','en']) {
      const ui = open('app',lang,attribute);
      ui.replies.set(path,Object.assign(new Error('not found'),{status:404}));
      await ui.module;
      await new Promise(setImmediate);
      const alert = ui.element('#alert');
      assert.deepEqual(ui.calls,['/session',path]);
      assert.equal(ui.element('#app').innerHTML.includes('data-go="integrations"'),path==='/overview');
      assert.equal(alert.hidden,false);
      assert.match(alert.innerHTML,lang==='zh' ? /重新载入控制台/ : /Reload console/);
      assert.match(alert.innerHTML,/data-reload-console/);
      ui.event('input','#app',{target:{closest:()=>true}});
      await ui.event('click','[data-reload-console]');
      assert.deepEqual(ui.calls,['/session',path]);
      ui.window.confirm = ()=>true;
      await ui.event('click','[data-reload-console]');
      assert.deepEqual(ui.calls,['/session',path,'reload']);
    }
  });
}

function syncOverview(lang='en') {
  const ui = open('overview',lang);
  const snapshot = ui.S.overview.snapshot = {
    updated_at_unix:123,block_height:321,header_height:400,peer_count:2,
    header_lag:79,peer_lag:89,mempool_total:0,
  };
  ui.replies.set('/history?hours=6',{samples:[],bucket_seconds:5});
  ui.replies.set('/mempool?limit=5',{items:[]});
  const page = ui.module.overview(ui.root);
  const panel = ui.element('#sync-progress');
  const render = async progress => {
    snapshot.sync_progress = progress;
    await page.tick();
    return panel.innerHTML;
  };
  return {...ui,snapshot,page,panel,render};
}

for (const lang of ['zh','en']) {
  test(lang+' startup only polls overview and hands the same session over to the dashboard',async()=>{
    const ui = open('app',lang);
    const app = ui.element('#app'), view = ui.element('#view');
    view.isConnected = true;
    let release;
    ui.replies.set('/overview',new Promise(resolve=>{release=resolve;}));
    await ui.module;
    const session = ui.S.session;
    assert.equal(app.dataset.bootstrap,'true');
    assert.doesNotMatch(view.innerHTML,/data-go|id="backup"/);
    const snapshot = {updated_at_unix:123,network_name:'privatenet',network_magic:'0x00000029',
      block_height:null,fast_sync:true,is_syncing:true,
      sync_progress:{kind:'ncsp_v4',phase:'checking_references',state:'running'}};
    const boot = {bootstrap:true,snapshot,role:'council',uptime_secs:37,capabilities:{},fresh_for_secs:10};
    release(boot);
    await new Promise(setImmediate);
    const startup = view.innerHTML;
    assert.match(startup,/PrivateNet/);
    assert.match(startup,/0x00000029/);
    assert.match(startup,/Council/);
    assert.match(startup,/NCSP v4/);
    assert.match(startup,lang==='zh' ? /核对参考节点/ : /Checking reference nodes/);
    assert.match(startup,lang==='zh' ? /自动刷新/ : /refreshes automatically/);
    assert.match(startup,lang==='zh' ? /区块哈希和状态根/ : /block hashes and state roots/);
    assert.doesNotMatch(startup,/data-go|id="backup"|id="measure"|undefined|null|NaN/);
    assert.equal(ui.element('nav [data-go="council"]').hidden,true);
    assert.doesNotMatch(ui.element('#node-id').innerHTML,/>v<|undefined/);
    for (const page of ['keys','access','council']) ui.event('window','navigate',{detail:{page}});
    assert.equal(ui.S.page,'overview');
    ui.replies.set('/overview',{...boot,snapshot:{...snapshot,sync_progress:null}});
    await ui.timeout(2000);
    assert.doesNotMatch(view.innerHTML,/NCSP v4/);
    assert.deepEqual(ui.calls,['/session','/overview','/overview']);

    ui.replies.set('/overview',{snapshot:{...snapshot,fast_sync:false,is_syncing:false,
      sync_progress:null,block_height:320,version:'1.0'},role:'council',capabilities:{},fresh_for_secs:10});
    ui.replies.set('/history?hours=6',{samples:[],bucket_seconds:5});
    ui.replies.set('/mempool?limit=5',{items:[]});
    await ui.timeout(2000);
    assert.equal(app.dataset.bootstrap,undefined);
    assert.equal(ui.S.session,session);
    assert.equal(ui.element('nav [data-go="council"]').hidden,false);
    assert.match(view.innerHTML,/id="graph"/);
    assert.match(ui.element('.stats').innerHTML,/320/);
    assert.deepEqual(ui.calls,['/session','/overview','/overview','/overview','/history?hours=6','/mempool?limit=5']);
    assert.equal(ui.changes.length,0);
  });

  test(lang+' overview keeps download bytes separate from the current sync phase', async () => {
    const {render,panel} = syncOverview(lang);
    const download = {done:400000000,total:900000000};
    const task = {kind:'ncsp_v4',state:'running',target_height:15993865,updated_at_unix:123};
    let html = await render({...task,phase:'downloading',unit:'bytes',...download,download,
      percent:44.44,rate_per_second:1234567,eta_seconds:405,elapsed_seconds:65});
    assert.match(html,/NCSP v4/);
    assert.match(html,lang==='zh' ? /下载数据包/ : /Downloading package/);
    assert.match(html,lang==='zh' ? /本阶段/ : /Phase/);
    assert.match(html,/<progress [^>]*aria-label="[^"]+"[^>]*value="44.44"/);
    assert.match(html,/44\.44%/);
    assert.equal(html.match(/381\.47 MiB/g)?.length,1);
    assert.match(html,/858\.31 MiB/);
    assert.match(html,/1\.18 MiB\/s/);
    assert.match(html,/15,993,865/);
    assert.match(html,lang==='zh' ? /6分 45秒/ : /6m 45s/);
    assert.match(html,lang==='zh' ? /1分 5秒/ : /1m 5s/);
    assert.equal(panel.hidden,false);

    html = await render({...task,phase:'verifying_signature',unit:null,done:0,total:null,
      percent:null,rate_per_second:null,eta_seconds:null,download:{done:download.total,total:download.total}});
    assert.match(html,lang==='zh' ? /校验签名/ : /Verifying signature/);
    assert.match(html,lang==='zh' ? /已下载/ : /Downloaded/);
    assert.equal(html.match(/858\.31 MiB/g)?.length,1);
    assert.doesNotMatch(html,/<progress|%|MiB\/s|381\.47|ETA|预计|已处理|Processed|undefined|NaN/);
  });

  test(lang+' reports quiet scans without advancing the committed block height or keeping an ETA',async()=>{
    const {render} = syncOverview(lang);
    const html = await render({kind:'acc',phase:'scanning_prefix',state:'running',unit:'blocks',
      done:1000,total:2000,percent:50,target_height:12000,elapsed_seconds:55,unchanged_seconds:23,
      rate_per_second:99,eta_seconds:100});
    assert.match(html,lang==='zh' ? /扫描已保存的区块/ : /Scanning previously committed blocks/);
    assert.match(html,lang==='zh' ? /计数未变化/ : /Counter unchanged/);
    assert.match(html,/1,000 \/ 2,000/);
    assert.match(html,/12,000/);
    assert.match(html,/23/);
    assert.doesNotMatch(html,/已提交高度|Committed height|剩余|预计|remaining|99 blocks/);
  });

  test(lang+' startup counts checked index rows and ledger blocks separately from committed height',async()=>{
    const {S,snapshot,page,root,calls} = syncOverview(lang);
    S.overview.bootstrap = true;
    snapshot.block_height = null;
    const check = async phase => {
      snapshot.sync_progress = {kind:'ncsp_v4',state:'running',target_height:15993865,...phase};
      await page.tick();
      return root.innerHTML.replace(/<[^>]*>/g,' ').replace(/\s+/g,' ');
    };

    const indexes = await check({phase:'checking_indexes',unit:'rows',done:1024,total:4096,percent:25});
    assert.match(indexes,lang==='zh' ? /校验未启用的索引/ : /Checking unselected indexes/);
    assert.match(indexes,lang==='zh' ? /1,024 \/ 4,096 条/ : /1,024 \/ 4,096 rows/);
    assert.doesNotMatch(indexes,/恢复|写入|Restoring|Writing/);

    // Only genesis and the retained window are scanned, even for a much higher tip.
    const ledger = await check({phase:'checking_ledger',unit:'blocks',done:1056768,total:2113536,percent:50});
    assert.match(ledger,lang==='zh' ? /校验账本/ : /Checking ledger/);
    assert.match(ledger,lang==='zh' ? /1,056,768 \/ 2,113,536 块/ : /1,056,768 \/ 2,113,536 blocks/);
    assert.match(ledger,/50%/);
    assert.match(ledger,lang==='zh' ? /目标高度 15,993,865/ : /Target height 15,993,865/);
    assert.match(ledger,lang==='zh' ? /区块高度 —/ : /Block height —/);
    assert.doesNotMatch(ledger,/已提交高度|Committed height|4,096/);
    assert.deepEqual(calls,[]);
  });

  test(lang+' overview labels P2P height estimates and keeps steady tracking compact', async () => {
    const {render,snapshot,module,S} = syncOverview(lang);
    const task = {kind:'p2p',state:'running',unit:'blocks',done:321,total:410,
      target_height:410,percent:78.29,rate_per_second:2,eta_seconds:45,updated_at_unix:123};
    let html = await render({...task,phase:'catching_up'});
    assert.match(html,lang==='zh' ? /P2P 估计高度/ : /P2P height estimate/);
    assert.match(html,lang==='zh' ? /已提交高度/ : /Committed height/);
    assert.equal(html.match(/410/g)?.length,1);
    assert.match(html,/321/);
    assert.match(html,/78\.29%/);
    Object.assign(snapshot,{header_height:321,header_lag:0,peer_lag:0});
    for (const phase of ['connecting','following']) {
      snapshot.peer_count = phase==='connecting' ? 0 : 2;
      html = await render({...task,phase,total:null,target_height:null});
      assert.match(html,/P2P/);
      assert.match(html,phase==='connecting' ? /连接对等节点|Connecting to peers/ : /跟随新区块|Following new blocks/);
      assert.match(html,lang==='zh' ? /区块头差距/ : /Header lag/);
      assert.match(html,lang==='zh' ? /对等节点差距/ : /Peer lag/);
      assert.doesNotMatch(html,/<progress|%|预计|ETA|410/);
    }
    assert.match(module.syncBadge(S.overview),/已同步|Synced/);
    assert.equal(await render(undefined),'');
    assert.match(module.syncBadge(S.overview),/已同步|Synced/);
  });

  test(lang+' overview reconciles P2P peers and lag before reporting that it is following',async()=>{
    const {render,snapshot,module,S} = syncOverview(lang);
    const task = {kind:'p2p',phase:'following',state:'running',unit:'blocks',done:321,updated_at_unix:123};
    Object.assign(snapshot,{header_height:321,header_lag:0,peer_lag:0,peer_count:0});
    let html = await render(task);
    assert.doesNotMatch(html,/跟随新区块|Following new blocks/);
    assert.match(module.syncBadge(S.overview),lang==='zh' ? /暂无对等节点/ : /No peers/);
    snapshot.peer_count = 2;
    html = await render({...task,phase:'connecting'});
    assert.doesNotMatch(html,/连接对等节点|Connecting to peers/);
    assert.doesNotMatch(module.syncBadge(S.overview),/已同步|Synced/);
    for (const lag of [{peer_lag:3},{peer_lag:0,header_lag:3,header_height:324}]) {
      Object.assign(snapshot,lag);
      html = await render(task);
      assert.doesNotMatch(html,/跟随新区块|Following new blocks/);
      assert.match(html,lang==='zh' ? /差距.*3/ : /lag.*3/);
      assert.match(module.syncBadge(S.overview),lang==='zh' ? /同步中/ : /Syncing/);
    }
  });

  test(lang+' overview keeps buffered P2P catch-up visible without peers only for the local header target',async()=>{
    const {render,snapshot,module,S} = syncOverview(lang);
    Object.assign(snapshot,{peer_count:0,peer_lag:0,is_syncing:true});
    const task = {kind:'p2p',phase:'catching_up',state:'running',unit:'blocks',done:321,total:400,
      target_height:400,percent:80.25,rate_per_second:2,eta_seconds:40,updated_at_unix:123};
    const html = await render(task);
    assert.match(html,lang==='zh' ? /追赶链尖/ : /Catching up/);
    assert.match(html,lang==='zh' ? /本地区块头高度/ : /Local header height/);
    assert.match(html,/80\.25%/);
    assert.match(module.syncBadge(S.overview),lang==='zh' ? /暂无对等节点/ : /No peers/);
    for (const change of [{target_height:401},{total:401},{target_height:null},{phase:'following'}]) {
      assert.doesNotMatch(await render({...task,...change}),/<progress|%|跟随新区块|Following new blocks/);
    }
    snapshot.header_lag = 0;
    assert.doesNotMatch(await render(task),/<progress|%/);
  });

  test(lang+' overview drops estimates from a different P2P height or an expired P2P sample',async()=>{
    const {render,snapshot,module,S,advance} = syncOverview(lang);
    const task = {kind:'p2p',state:'running',phase:'catching_up',unit:'blocks',done:321,total:410,
      target_height:410,percent:78.29,rate_per_second:2,eta_seconds:45,updated_at_unix:123};
    Object.assign(S.overview,{server_time_unix:128,fresh_for_secs:11,freshUntil:11_010});
    Object.assign(snapshot,{updated_at_unix:128,header_height:321,header_lag:0,peer_lag:0});
    assert.match(await render(task),/78\.29%/);
    for (const change of [{done:320},{done:322,updated_at_unix:128},{updated_at_unix:122},{updated_at_unix:129}]) {
      const html = await render({...task,...change});
      assert.match(html,lang==='zh' ? /样本|采样/ : /sample/i);
      assert.doesNotMatch(html,/<progress|%|已提交高度|Committed height|预计|remaining|\/s\b/);
      assert.doesNotMatch(module.syncBadge(S.overview),/已同步|Synced/);
    }
    snapshot.peer_count = 0;
    const offline = await render(task);
    assert.doesNotMatch(offline,/<progress|%|预计|remaining/);
    assert.match(module.syncBadge(S.overview),/暂无对等节点|No peers/);
    snapshot.peer_count = 2;
    const following = {...task,phase:'following',total:null,target_height:null};
    advance(1000);
    assert.match(await render(following),lang==='zh' ? /进度样本已过期/ : /Stale progress sample/);
    assert.doesNotMatch(module.syncBadge(S.overview),/已同步|Synced/);
    assert.match(await render({...following,updated_at_unix:128}),/跟随新区块|Following new blocks/);
    assert.match(module.syncBadge(S.overview),/已同步|Synced/);
  });
}

test('overview clears stale or unavailable sync measurements and never estimates missing work',async()=>{
  const {S,advance,panel,render,page} = syncOverview();
  const task = {kind:'ncsp_v3',state:'running',phase:'restoring_state',unit:'rows',
    done:0,total:9000,percent:0,rate_per_second:null,eta_seconds:null};
  let html = await render(task);
  assert.match(html,/Restoring contract state/);
  assert.match(html,/0 \/ 9,000 rows/);
  assert.match(html,/value="0"/);
  assert.doesNotMatch(html,/ETA|remaining|rows\/s/);
  html = await render({...task,done:2300,total:null,percent:null,rate_per_second:114.5});
  assert.match(html,/2,300 rows/);
  assert.match(html,/114\.5 rows\/s/);
  assert.doesNotMatch(html,/<progress|ETA|remaining|%/);
  html = await render({...task,kind:null,phase:null,unit:'frames',done:4500,percent:50});
  assert.match(html,/4,500 \/ 9,000/);
  assert.doesNotMatch(html,/rows|bytes|blocks|undefined|null/);
  for (const missing of [undefined,null,{}, {kind:null,phase:null,unit:null,done:0}]) {
    await render(missing);
    assert.equal(panel.hidden,true);
    assert.equal(panel.innerHTML,'');
  }
  await render(task);
  advance(90);
  page.expire();
  assert.equal(panel.innerHTML,'');
  S.overview.stale = true;
  assert.equal(await render(task),'');
});

test('overview separates a running phase at 100% from completed sync and invalid totals',async()=>{
  const {render,module,S,snapshot} = syncOverview();
  Object.assign(snapshot,{header_lag:0,peer_lag:0});
  const task = {kind:'neofs',phase:'downloading',state:'running',unit:'blocks',
    done:240,total:240,percent:100,eta_seconds:0};
  const finished = await render(task);
  assert.match(finished,/Downloading blocks/);
  assert.match(finished,/Phase progress/);
  assert.match(finished,/100%/);
  assert.doesNotMatch(finished,/remaining|Completed/);
  assert.match(module.syncBadge(S.overview),/Syncing/);
  for (const change of [{total:0},{total:null},{total:200},{total:1000,eta_seconds:null},
    {total:480,percent:undefined,eta_seconds:-1}]) {
    const html = await render({...task,...change});
    assert.doesNotMatch(html,/<progress|%|remaining|NaN/);
  }
});

test('overview does not show sync success or live estimates for a failed phase',async()=>{
  const {module,S,snapshot,render} = syncOverview();
  Object.assign(snapshot,{header_lag:0,peer_lag:0,fast_sync:false});
  const task = {kind:'ncsp_v4',phase:'verifying_state',state:'failed',
    unit:'rows',done:50,total:100,percent:50,rate_per_second:1,eta_seconds:50};
  const failed = await render(task);
  assert.match(failed,/Verifying state root/);
  assert.match(failed,/Failed/);
  assert.doesNotMatch(failed,/ETA|remaining|rows\/s/);
  assert.match(module.syncBadge(S.overview),/Sync failed/);
  const completed = await render({...task,phase:'completed',state:'completed',elapsed_seconds:0});
  assert.match(completed,/Completed/);
  assert.doesNotMatch(completed,/Failed|elapsed|ETA|remaining|rows\/s|50%/);
  assert.match(module.syncBadge(S.overview),/Synced/);
});

test('startup hides stale estimates during a failed poll and cannot issue management requests',async()=>{
  const ui = open('app','en');
  ui.replies.set('/overview',{bootstrap:true,role:'consensus',fresh_for_secs:10,
    snapshot:{updated_at_unix:123,block_height:0,fast_sync:true,
      sync_progress:{kind:'acc',phase:'replaying',state:'running',unit:'blocks',
        done:0,total:2500,percent:0,eta_seconds:65}}});
  await ui.module;
  await new Promise(setImmediate);
  const view = ui.element('#view');
  assert.match(view.innerHTML,/1m 5s/);
  ui.replies.set('/overview',new Error('unavailable'));
  await ui.timeout(2000);
  assert.match(view.innerHTML,/Stale sample/);
  assert.doesNotMatch(view.innerHTML,/<progress|1m 5s|2,500/);
  ui.event('window','navigate',{detail:{page:'config'}});
  assert.equal(ui.S.page,'overview');
  assert.deepEqual(ui.calls,['/session','/overview','/overview']);
});

function integrationsPage(lang='en') {
  const ui = open('integrations',lang);
  ui.S.overview.snapshot = {network_name:'privatenet',network_magic:'0x00000029',version:'1.2.0'};
  const data = {
    runtime:{os:'linux',manager:'systemd',scope:'system',service_name:'validator-1',
      supervised:true,systemd_notify:true,watchdog:true,autoupgrade:true,autoupgrade_active:false},
    services:[
      {id:'agent',state:'started',port:49342,scope:'loopback',loopback_host:'127.0.0.1'},
      {id:'explorer',state:'disabled',port:49341},
      {id:'health',state:'configured',port:9090,scope:'loopback',loopback_host:'::1'},
      {id:'rpc',state:'started',scope:'all',port:10332,tls:true},
      {id:'webhook',state:'started',target:'private-target'},
    ],
    readiness:{healthy:true,sample_status:'fresh',current_height:0,role_sample_current:true},
    upgrade:{manual_plan:true,apply_at_height:0,rollback_available:true,
      autoupgrade:{result:'staged',current_version:'1.1.1',latest_version:'v1.2.0',checked_at_ms:1700000000000}},
  };
  ui.replies.set('/integrations',data);
  return {...ui, data, page:ui.module.integrations(ui.root)};
}

for (const lang of ['zh','en']) {
  test(lang+' system integration separates launch facts, readiness and upgrade history', async () => {
    const ui = integrationsPage(lang);
    await ui.page.refresh();
    const html = ui.root.innerHTML;
    for (const value of ['systemd','validator-1','0x00000029','Consensus','10332',
      'data-copy="http://127.0.0.1:49342/mcp"','data-copy="http://[::1]:9090/readyz"',
      'data-copy="http://[::1]:9090/metrics"','neo-node service status --name validator-1 --system',
      'neo-node service plan --name validator-1 --system --user neo','--web --admin-token-file',
      'neo-node upgrade status','1.1.1','v1.2.0']) {
      assert.ok(html.includes(value),value);
    }
    assert.match(html,lang==='zh'?/已配置/:/Configured/);
    assert.match(html,lang==='zh'?/已请求，未启用/:/Requested but inactive/);
    assert.match(html,lang==='zh'?/已交接/:/Handed off/);
    assert.match(html,lang==='zh'?/高度 0/:/Height 0/);
    assert.match(html,lang==='zh'?/节点已就绪/:/Node ready/);
    assert.doesNotMatch(html,/private-target|49341|127\.0\.0\.1:10332|--name node/);
    assert.deepEqual(ui.calls,['/integrations']);
    assert.equal(ui.changes.length,0);
    ui.data.readiness = {healthy:false,sample_status:'fresh',readiness_pause_ms:1500};
    ui.data.upgrade = null;
    await ui.page.tick();
    assert.match(ui.root.innerHTML,lang==='zh'?/就绪检查已暂停/:/Readiness paused/);
    assert.doesNotMatch(ui.root.innerHTML,/节点已就绪|Node ready|1\.1\.1/);
  });

  test(lang+' rollback candidate distinguishes a different recorded digest from a retained backup',async()=>{
    const ui = integrationsPage(lang);
    const row = lang==='zh' ? '回滚候选程序' : 'Rollback candidate';
    const found = lang==='zh' ? '已找到文件' : 'File found';
    const absent = lang==='zh' ? '未找到候选' : 'None found';
    const unknown = lang==='zh' ? '未确认' : 'Unknown';
    const check = async (flag,expected)=>{
      ui.data.upgrade.rollback_available = flag;
      await ui.page.refresh();
      const text = ui.root.innerHTML.replace(/<[^>]+>/g,' ').replace(/\s+/g,' ');
      if (flag===false) assert.doesNotMatch(text,/回滚文件 不可用|Rollback file Unavailable/);
      assert.ok(text.includes(row+' '+expected),row+' '+expected);
      if (typeof flag==='boolean') {
        assert.match(text,lang==='zh'?/记录中摘要不同/:/different recorded digest/);
        assert.match(text,lang==='zh'?/剩余空间/:/free space/);
      }
    };
    // After rollback the backup can remain on disk with the active digest.
    ui.data.upgrade.last_rollback_at_ms = 1700000010000;
    await check(false,absent);
    await check(true,found);
    for (const flag of [undefined,null,'false']) await check(flag,unknown);
    ui.data.upgrade = null;
    await ui.page.refresh();
    assert.ok(!ui.root.innerHTML.includes(row));
    assert.match(ui.root.innerHTML,lang==='zh'?/无法读取升级记录/:/Upgrade records unavailable/);
    assert.deepEqual(ui.calls,Array(6).fill('/integrations'));
    assert.equal(ui.changes.length,0);
    ui.page.dispose();
  });
}

for (const lang of ['zh','en']) {
  test(lang+' role checks use one current height and never start remote actions',async()=>{
    const ui=integrationsPage(lang);
    ui.S.overview.freshUntil=20000;
    const health=ui.data.readiness;
    async function show(role,state) {
      ui.S.overview.role=role;
      Object.assign(health,{role,current_height:42,role_sample_current:true,lag:0,sample_age_ms:1000,
        role_status:{role,observed_height:42,ready:true,state:'running',...state}});
      await ui.page.refresh();
      return ui.root.innerHTML;
    }
    let html=await show('oracle',{designation_height:43,designated:true,designated_count:4,
      required_signatures:3,worker_running:true,service_active:false,ready:false,state:'synchronizing',
      oracle:{pending:2,unconfirmed:1,last_rejection:'private-diagnostic'}});
    assert.match(html,/H43/);
    assert.match(html,/3 \/ 4/);
    assert.match(html,lang==='zh'?/后台任务运行中/:/Worker running/);
    assert.match(html,lang==='zh'?/服务未就绪/:/Service not ready/);
    assert.match(html,lang==='zh'?/待处理响应/:/Pending responses/);
    assert.doesNotMatch(html,/private-diagnostic|Service ready|服务已就绪/);
    assert.match(html,/data-go="metrics" data-arg="logs"/);
    ui.timeout(4001);
    assert.doesNotMatch(ui.root.innerHTML,/H43|3 \/ 4|待处理响应|Pending responses/);
    html=await show('state-validator',{designation_height:42,designated:true,designated_count:2,
      required_signatures:2,worker_running:true,service_active:true,
      voting:{pending:1,local_root:42,last_vote:41,last_validated:40}});
    assert.match(html,lang==='zh'?/待验证状态根/:/Pending roots/);
    assert.match(html,/H42/);
    assert.match(html,/2 \/ 2/);
    assert.match(html,lang==='zh'?/服务已就绪/:/Service ready/);
    health.role_status.worker_running=undefined;
    await ui.page.tick();
    assert.match(ui.root.innerHTML,lang==='zh'?/服务状态未确认/:/Service readiness unknown/);
    health.role_status.worker_running=true;
    health.role_status.designation_height=43;
    await ui.page.tick();
    assert.doesNotMatch(ui.root.innerHTML,/2 \/ 2|服务已就绪|Service ready/);
    for(const role of ['consensus','candidate']) {
      html=await show(role,{dbft_running:true,state:'validating',signing_height:43,validator_for_next_block:true});
      assert.match(html,/H43/);
      assert.match(html,lang==='zh'?/核对共识轮次与恢复/:/Inspect round and recovery/);
      for(const change of [{signing_height:42},{dbft_running:false},{validator_for_next_block:false},{ready:false}]) {
        const before={...health.role_status};
        Object.assign(health.role_status,change);
        await ui.page.tick();
        assert.doesNotMatch(ui.root.innerHTML,/H43|参与共识|Validating/);
        health.role_status=before;
      }
      health.lag=1;
      await ui.page.tick();
      assert.doesNotMatch(ui.root.innerHTML,/H43/);
    }
    for(const role of ['exchange','archive']) {
      html=await show(role,{state:'indexing',ready:false,indexes_caught_up:false,
        application_logs_height:41,tokens_tracker_height:40});
      assert.match(html,/H41/);
      assert.match(html,/H40/);
      assert.match(html,/data-go="pool"/);
      assert.match(html,lang==='zh'?/核对交易/:/Check transaction/);
      for(const mismatch of [{role_sample_current:false},{role:'oracle'},{current_height:43}]) {
        const before={...health};
        Object.assign(health,mismatch);
        await ui.page.tick();
        assert.doesNotMatch(ui.root.innerHTML,/H41|H40/);
        Object.assign(health,before);
      }
    }
    assert.ok(ui.calls.every(path=>path==='/integrations'));
    assert.equal(ui.changes.length,0);
    ui.page.dispose();
  });
}

for (const lang of ['zh','en']) {
  test(lang+' initial dBFT peer wait requires current gate evidence on both pages',async()=>{
    const ui = integrationsPage(lang), editor = open('config',lang), page = editor.module.roles(editor.root);
    const status = editor.element('#role-state');
    const hint = lang==='zh' ? /初次同步的对等节点不足/ : /Not enough peers for initial dBFT sync/;
    const show = async (role,changes={},count=1)=>{
      const live = {role,observed_height:42,state:'waiting_for_round',ready:false,signing_height:null,
        dbft_running:true,validator_for_next_block:true,initial_sync_peers:count,min_sync_peers:2,...changes};
      for (const client of [ui,editor]) {
        Object.assign(client.S.overview,{role,freshUntil:60000});
        client.S.overview.snapshot = {block_height:42,header_lag:0,fast_sync:false};
      }
      ui.data.readiness = {healthy:false,role,current_height:42,role_sample_current:true,lag:0,
        sample_status:'fresh',sample_age_ms:5000,peer_count:3,min_peers:1,role_status:live};
      editor.replies.set('/roles',{deployment:{role,rpc:{}},roles:[],live});
      await ui.page.refresh();
      await page.tick();
      return [ui.root.innerHTML,status.innerHTML];
    };
    for (const [role,n] of [['candidate',1],['consensus',0]]) {
      for (const html of await show(role,{},n)) {
        assert.match(html,hint);
        assert.ok(html.includes(n+' / 2'));
        assert.doesNotMatch(html,/H43|参与共识|Validating/);
      }
      ui.timeout(1);
      editor.timeout(5000);
      assert.doesNotMatch(ui.root.innerHTML+status.innerHTML,hint);
    }
    for (const change of [{initial_sync_peers:undefined,min_sync_peers:undefined},
      {initial_sync_peers:2},{initial_sync_peers:false},{initial_sync_peers:-1},{min_sync_peers:2.5},
      {min_sync_peers:null},{min_sync_peers:65536},{signing_height:43},{ready:true},{dbft_running:false},
      {state:'signer_unavailable'},{observed_height:41}]) {
      for (const html of await show('candidate',change)) assert.doesNotMatch(html,hint);
    }
    await show('consensus');
    ui.data.readiness.lag=1;
    editor.S.overview.snapshot.fast_sync=true;
    await ui.page.tick();
    await page.tick();
    assert.doesNotMatch(ui.root.innerHTML+status.innerHTML,hint);
    assert.equal(ui.changes.length+editor.changes.length,0);
    ui.page.dispose();
    page.dispose();
  });
}

test('an unpinned consensus actor shows its sampled signing height without inferring a personal seat',async()=>{
  for (const lang of ['zh','en']) {
    const ui = integrationsPage(lang);
    ui.S.overview.freshUntil = 20000;
    const show = async (role,actor={},health={})=>{
      ui.S.overview.role = role;
      ui.data.readiness = {role,healthy:true,current_height:42,role_sample_current:true,
        sample_status:'fresh',sample_age_ms:5000,lag:0,...health,
        role_status:{role,observed_height:42,state:'validating',ready:true,dbft_running:true,
          signing_height:43,registered:null,votes:null,committee:null,validator_for_next_block:null,...actor}};
      await ui.page.refresh();
      return ui.root.innerHTML;
    };
    const active = /H43|参与共识|Validating/;
    const html = await show('consensus');
    assert.match(html,/H43/);
    assert.match(html,lang==='zh'?/参与共识/:/Validating/);
    assert.doesNotMatch(html,/委员会成员|Committee member|已当选|Elected observer/);
    ui.timeout(1);
    assert.doesNotMatch(ui.root.innerHTML,active);
    assert.doesNotMatch(await show('candidate'),active);
    for (const actor of [{validator_for_next_block:false},{validator_for_next_block:undefined},
      {signing_height:42},{ready:false},{dbft_running:false},{state:'standby'},{observed_height:41}]) {
      assert.doesNotMatch(await show('consensus',actor),active);
    }
    for (const health of [{lag:1},{role_sample_current:false},{sample_status:'stale'},
      {sample_age_ms:5001},{sample_age_ms:null},{sample_age_ms:undefined}]) {
      assert.doesNotMatch(await show('consensus',{},health),active);
    }
    assert.doesNotMatch(await show('consensus',{observed_height:0xffffffff,signing_height:0x100000000},
      {current_height:0xffffffff}),active);
    ui.page.dispose();
  }
});

test('Council readiness and membership expire independently of launch facts, with no extra polls',async()=>{
  const ui=integrationsPage();
  Object.assign(ui.S.overview,{role:'council',freshUntil:20000});
  Object.assign(ui.S.overview.capabilities,{diagnostics:true,council_inspection:true,transaction_advisor:false,sign:false,wallet:true,attach:true,signers:true});
  Object.assign(ui.data.readiness,{
    role:'council',sample_age_ms:4900,
    role_status:{role:'council',observed_height:0,committee:true,state:'committee_member'},
  });
  await ui.page.refresh();
  const html=ui.root.innerHTML;
  for (const text of ['Committee member','Review locally','Model inactive','data-go="assistant" data-arg="model"',
    'data-go="keys" data-arg="wallet"','data-go="keys" data-arg="signers"','Node ready']) assert.ok(html.includes(text),text);
  assert.deepEqual(ui.calls,['/integrations']);
  assert.equal(ui.changes.length,0);
  ui.timeout(101);
  assert.doesNotMatch(ui.root.innerHTML,/Committee member|Node ready/);
  assert.match(ui.root.innerHTML,/Membership unknown/);
  assert.match(ui.root.innerHTML,/validator-1/);
  assert.equal(ui.calls.length,1);
  for (const [age,remaining] of [[4999,2],[5000,1],[5001,undefined],[-1,undefined],[null,undefined]]) {
    ui.data.readiness.sample_age_ms=age;
    await ui.page.refresh();
    assert.equal(ui.pendingTimer(),remaining);
    assert.equal(ui.root.innerHTML.includes('Committee member'),remaining!==undefined);
  }
  ui.data.readiness.sample_age_ms=0;
  let finish;
  ui.replies.set('/integrations',new Promise(resolve=>{finish=resolve;}));
  const delayed=ui.page.refresh();
  ui.advance(4800);
  finish(ui.data);
  await delayed;
  assert.equal(ui.pendingTimer(),201);
  ui.page.dispose();
  assert.equal(ui.pendingTimer(),undefined);
});

test('Council switchboard never treats observation or permission as an active committee seat',()=>{
  const ui=open('council-status','en');
  const render=ui.module.councilStatus;
  assert.equal(render(),'');
  Object.assign(ui.S.overview,{role:'council'});
  Object.assign(ui.S.overview.capabilities,{diagnostics:true,council_inspection:true,transaction_advisor:true});
  const health={role:'council',sample_status:'fresh',role_sample_current:true,current_height:21,
    role_status:{role:'council',observed_height:21,state:'observer',committee:null}};
  assert.match(render(),/data-go="council"/);
  assert.match(render(),/data-go="access" data-arg="otp"/);
  assert.match(render(),/Authenticator required/);
  assert.match(render(health),/No identity set/);
  health.role_status.committee=false;
  assert.match(render(health),/Not a member/);
  Object.assign(ui.S.session,{otp_enabled:true,signing_enabled:true,model_analysis_enabled:true});
  assert.doesNotMatch(render(),/Committee member/);
  const member={role:'council',observed_height:21,state:'committee_member',committee:true};
  health.role_status=member;
  for (const changed of [{role:undefined},{role:'oracle'},{current_height:22},{role_sample_current:false},
    {sample_status:'stale'}, {role_status:{...member,role:undefined}},
    {role_status:{...member,observed_height:22}},{role_status:{...member,committee:false}}]) {
    assert.match(render({...health,...changed}),/Membership unknown/);
  }
  ui.advance(100);
  assert.doesNotMatch(render(health),/Committee member|Authorized|Review locally/);
  assert.deepEqual(ui.calls,[]);
});

test('opening the model settings from a role focuses only the first editable form',async()=>{
  const ui=open('assistant','en');
  ui.S.overview.capabilities.diagnostics=true;
  ui.S.overview.snapshot={peer_count:0};
  ui.replies.set('/history?hours=1',{samples:[]});
  ui.replies.set('/ai-agent',{status:{enabled:false},revision:null});
  const positions=[];
  ui.element('#ai-form').scrollIntoView=({block})=>positions.push(block);
  const page=ui.module.assistant(ui.root,'model');
  await page.refresh();
  assert.deepEqual(positions,[]);
  ui.replies.set('/ai-agent',{status:{enabled:false},revision:'a',config:{enabled:false}});
  await page.refresh();
  await page.refresh();
  assert.deepEqual(positions,['center']);
  assert.equal(ui.changes.length,0);
});

test('service commands use a valid bare service name or the documented fallback',async()=>{
  const ui = integrationsPage();
  for (const service of ['a','a'+'_'.repeat(47),'test-run_42',null,'','2nd','Upper','neo.service',
    'name with spaces','a'.repeat(49),'trailing\n',['name']]) {
    ui.data.runtime.service_name = service;
    await ui.page.tick();
    const expected = ['a','a'+'_'.repeat(47),'test-run_42'].includes(service) ? service : 'node';
    for (const verb of ['status','plan']) {
      assert.ok(ui.root.innerHTML.includes('data-copy="neo-node service '+verb+' --name '+expected+' --system'));
    }
  }
});

test('unknown or expired integration evidence cannot leave a ready badge or a stale command',async()=>{
  const ui = integrationsPage();
  ui.data.runtime = {os:'windows',manager:'windows_service',scope:'system',service_name:'node'};
  ui.data.services = [{id:'agent',state:'failed',port:49342,scope:'loopback',loopback_host:'127.0.0.1'}];
  ui.data.readiness = {healthy:true,sample_status:'stale',current_height:123};
  await ui.page.refresh();
  assert.match(ui.root.innerHTML,/Windows/);
  assert.doesNotMatch(ui.root.innerHTML,/--system|49342\/mcp|Node ready/);
  ui.data.readiness = {healthy:true,sample_status:'fresh',role_sample_current:false};
  await ui.page.tick();
  assert.match(ui.root.innerHTML,/Node ready/);
  assert.match(ui.root.innerHTML,/Height not confirmed/);
  ui.replies.set('/integrations',Object.assign(new Error('missing'),{status:503}));
  await ui.page.tick();
  assert.doesNotMatch(ui.root.innerHTML,/Node ready|service plan/);
  ui.replies.set('/integrations',ui.data);
  await ui.page.tick();
  assert.match(ui.root.innerHTML,/Node ready/);
  ui.advance(100);
  ui.page.expire();
  assert.doesNotMatch(ui.root.innerHTML,/Node ready|service plan/);
});

test('integration reports respect private listeners, readiness gates and inactive upgrades',async()=>{
  const ui = integrationsPage();
  ui.data.runtime = {os:'macos',manager:'launchd',scope:'user',service_name:'lab',
    autoupgrade:false,autoupgrade_active:false,supervised:false};
  ui.data.services = ['rpc','web','explorer','metrics'].map((id,i)=>({id,port:11600+i,state:'started',
    scope:'loopback',loopback_host:'127.0.0.1',tls:i===0}));
  Object.assign(ui.data.readiness,{healthy:false,peer_count:2,min_peers:3});
  await ui.page.refresh();
  const html = ui.root.innerHTML;
  assert.match(html,/launchd/);
  assert.doesNotMatch(html,/--system|--user neo|Requested but inactive|Node ready/);
  for (const url of ['https://127.0.0.1:11600/','http://127.0.0.1:11601/',
    'http://127.0.0.1:11602/','http://127.0.0.1:11603/metrics']) {
    assert.ok(html.includes('data-copy="'+url+'"'),url);
  }
  assert.match(html,/Below the minimum peer count/);
  assert.match(html,/manual plan will not run automatically/);
  ui.replies.set('/integrations',new Error('busy'));
  await assert.rejects(ui.page.tick(),/busy/);
  assert.doesNotMatch(ui.root.innerHTML,/11602|service plan/);
});

test('integration polling keeps keyboard focus on the same copy button only',async()=>{
  const ui = integrationsPage();
  await ui.page.refresh();
  const copy = 'http://127.0.0.1:49342/mcp';
  let focused;
  ui.element('button:focus').dataset = {copy};
  const button = value=>({dataset:{copy:value},focus(){focused=value;}});
  ui.root.querySelectorAll = ()=>[button('other'),button(copy)];
  ui.data.readiness.current_height++;
  await ui.page.tick();
  assert.equal(focused,copy);
  ui.root.querySelectorAll = ()=>[button('other')];
  focused = null;
  ui.data.services = [];
  await ui.page.tick();
  assert.equal(focused,null);
});

function devnetPage(language = 'en', fetch) {
  const ui = open('network',language,undefined,fetch);
  ui.S.overview = {
    magic:42,revision:19,quorum:3,running:4,validating:4,quorum_eligible:4,
    ready:true,requestStartedAt:10,freshUntil:100,block_time_ms:2000,height:14,common_height:14,
    nodes:[1,2,3,4].map(id=>({id,running:true,validating:true,quorum_eligible:true})),
  };
  ui.module.network(ui.root).refresh();
  return ui;
}

const waitingRound = {
  height:15,view:0,seat:2,primary:1,quorum:5,observed_seats:5,preparations:4,commits:1,height_commits:1,
  requested_view:1,waiting_for_view:true,change_view_votes:4,proposal_received:true,
  proposal_rejected:false,missing_transactions:0,block_assembled:false,
};

test('explorer handoffs require the running listener and carry only a network and fixed lookup key',()=>{
  const hash='0x'+'b'.repeat(64);
  const local=open('base','en');
  const build=local.module.explorerLink;
  const view=local.S.overview;
  view.snapshot={network_magic:'0x0000002A'};
  for(const port of [undefined,null,0,65536,1.4,'49341']) {
    view.explorer_port=port;
    assert.equal(build(hash),'');
  }
  view.explorer_port=49341;
  for(const invalid of [null,{},hash+'?secret',hash+'/',hash.slice(0,-1),'0x'+'g'.repeat(64)]) {
    assert.equal(build(invalid),'');
  }
  const link=build(hash);
  assert.ok(link.includes('href="http://127.0.0.1:49341/#tx/42/'+hash+'"'));
  assert.match(link,/target="_blank" rel="noopener noreferrer"/);
  const remote=open('base','en',undefined,undefined,'admin.example');
  remote.S.overview=view;
  assert.doesNotMatch(remote.module.explorerLink(hash),/<a /);
  assert.match(remote.module.explorerLink(hash),/data-copy="http:\/\/127\.0\.0\.1:49341/);
  view.snapshot.network_magic='0x100000000';
  assert.equal(build(hash),'');
  const dev=devnetPage(), page=dev.module.network(dev.root);
  Object.assign(dev.S.overview,{common_hash:hash,explorer_port:65432});
  page.refresh();
  assert.ok(dev.root.innerHTML.includes('href="http://127.0.0.1:65432/#block/42/'+hash+'"'));
  dev.advance(1000);
  page.refresh();
  assert.doesNotMatch(dev.root.innerHTML,/#block\//);
});

test('a network observation describes local split votes without mixing validators or stale data', () => {
  const ui = devnetPage();
  const d = ui.S.overview;
  d.ready = false;
  d.nodes = Array.from({length:7},(_,i) => ({id:i+1,running:i<5,validating:i<5,quorum_eligible:i<5,
    height:14,sample_status:'fresh',peers:4,consensus:{...waitingRound,sample_age_ms:0}}));
  d.quorum = d.validating = d.running = d.quorum_eligible = 5;
  const details = ui.element('#modal [data-diagnostics]');
  details.dataset.diagnostics = '2';
  const page = ui.module.network(ui.root);
  page.refresh();
  assert.match(ui.root.innerHTML,/node-1 requested a view change/);
  assert.match(details.innerHTML,/restore the original offline validators/);
  assert.match(details.innerHTML,/4 \/ 5/);
  assert.match(details.innerHTML,/1 \/ 5/);
  for (const patch of [{height:15},{running:false},{sample_status:'stale'},{sample_status:'unavailable'}]) {
    const original = d.nodes[1];
    d.nodes[1] = {...original,...patch};
    page.refresh();
    assert.doesNotMatch(details.innerHTML,/Prepare \/ quorum|4 \/ 5|restore the original/);
    d.nodes[1] = original;
  }
  d.busy = true;
  page.refresh();
  assert.doesNotMatch(ui.root.innerHTML,/requested a view change/);
  assert.doesNotMatch(details.innerHTML,/Prepare \/ quorum|restore the original/);
});

for (const path of ['/network','/network/control']) {
  test('devnet votes age through '+path+' and expire independently while updates are paused',async()=>{
    const control = path.endsWith('/control');
    const ui = devnetPage('en',async()=>{
      ui.advance(100);
      const data = {...ui.S.overview,ready:false,freshUntil:20000,requestStartedAt:undefined};
      data.nodes = Array.from({length:7},(_,i)=>({id:i+1,running:i<5,height:14,peers:4,
        sample_status:'fresh',dbft_running:true,healthy:false,validating:false,quorum_eligible:false,
        consensus:i<2 ? {...waitingRound,sample_age_ms:i===0 ? 4900 : 4700} : null}));
      Object.assign(data,{running:5,quorum:5,validating:0,quorum_eligible:0});
      return {ok:true,headers:{get:()=>'application/json'},json:async()=>control ? {ok:true,data} : data};
    });
    const reply = await ui.request(path,control?'POST':'GET');
    ui.S.overview = control ? reply.data : reply;
    ui.S.live = false;
    const details = ui.element('#modal [data-diagnostics]');
    details.dataset.diagnostics = '1';
    const page = ui.module.network(ui.root);
    page.refresh();
    assert.match(details.innerHTML,/Commit \/ quorum/);
    assert.match(ui.root.innerHTML,/node-1 requested a view change/);
    assert.equal(ui.pendingTimer(),1);
    ui.timeout(1);
    assert.doesNotMatch(details.innerHTML,/Commit \/ quorum|restore the original/);
    assert.match(details.innerHTML,/Not ready/);
    assert.match(ui.root.innerHTML,/node-2 requested a view change/);
    ui.timeout(200);
    assert.doesNotMatch(ui.root.innerHTML,/requested a view change/);
    assert.equal(ui.pendingTimer(),undefined);
    await assert.rejects(ui.event('click','[data-member]',{dataset:{member:'2'}}),/cancelled/);
    assert.doesNotMatch(ui.forms.at(-1),/Commit \/ quorum|requested a view change/);
  });
}

for (const lang of ['zh','en']) {
  test(lang+' devnet distinguishes initial dBFT sync from a quorum loss for one validator',()=>{
    const ui = devnetPage(lang), d = ui.S.overview, page = ui.module.network(ui.root);
    const hint = lang==='zh' ? /初次同步的对等节点不足/ : /Not enough peers for initial dBFT sync/;
    const label = lang==='zh' ? /等待连接/ : /Waiting for peers/;
    const detail = ui.element('#modal [data-diagnostics]');
    detail.dataset.diagnostics = '4';
    Object.assign(d,{freshUntil:20000,validating:3,quorum_eligible:3});
    const gate = {initial_sync_peers:0,min_sync_peers:2,sample_age_ms:4900};
    const member = {id:4,running:true,healthy:false,validating:false,quorum_eligible:false,dbft_running:true,
      peers:3,sample_status:'fresh',height:14,headers:14,header_lag:0,initial_sync:gate};
    const render = changes=>{
      d.nodes[3]={...member,...changes};
      page.refresh();
    };
    render();
    assert.match(detail.innerHTML,hint);
    assert.match(detail.innerHTML,/0 \/ 2/);
    assert.match(ui.root.innerHTML,label);
    assert.equal(ui.pendingTimer(),101);
    assert.equal(d.ready,true);
    detail.dataset.diagnostics='2';
    page.refresh();
    assert.doesNotMatch(detail.innerHTML,hint);
    detail.dataset.diagnostics='4';
    ui.advance(100);
    page.tick();
    assert.match(detail.innerHTML,hint);
    ui.timeout(1);
    assert.doesNotMatch(detail.innerHTML,hint);
    assert.doesNotMatch(ui.root.innerHTML,label);
    assert.equal(ui.pendingTimer(),undefined);

    Object.assign(d,{running:2,ready:false,requestStartedAt:111});
    render({initial_sync:{...gate,initial_sync_peers:1}});
    assert.match(detail.innerHTML,/1 \/ 2/);
    assert.match(ui.root.innerHTML,lang==='zh'? /请再启动至少 1 个节点/ : /Start at least 1 more/);
    for (const change of [
      {running:false},{validating:true},{healthy:true},{quorum_eligible:true},{dbft_running:false},
      {height:15},{height:0xffffffff,headers:0xffffffff},{header_lag:1},{sample_status:'stale'},
      {consensus:waitingRound},{initial_sync:null},
      ...[{initial_sync_peers:2},{initial_sync_peers:false},{min_sync_peers:1.5},{min_sync_peers:65536},
          {sample_age_ms:5001},{sample_age_ms:null}].map(p=>({initial_sync:{...gate,...p}})),
    ]) {
      render(change);
      assert.doesNotMatch(detail.innerHTML,hint);
      assert.doesNotMatch(ui.root.innerHTML,label);
    }
    d.busy=true;
    render();
    assert.doesNotMatch(detail.innerHTML,hint);
    assert.equal(ui.pendingTimer(),undefined);
  });
}

test('devnet hides votes with no usable clock and cancels the expiry when leaving the page',()=>{
  const ui = devnetPage(), d = ui.S.overview, page = ui.module.network(ui.root);
  const details = ui.element('#modal [data-diagnostics]');
  details.dataset.diagnostics = '1';
  Object.assign(d,{ready:false,freshUntil:20000});
  const member = d.nodes[0];
  Object.assign(member,{height:14,sample_status:'fresh'});
  for (const age of [undefined,null,false,'5',-1,1.5,5001]) {
    member.consensus = {...waitingRound,sample_age_ms:age};
    page.refresh();
    assert.doesNotMatch(details.innerHTML,/Commit \/ quorum/);
    assert.doesNotMatch(ui.root.innerHTML,/requested a view change/);
    assert.equal(ui.pendingTimer(),undefined);
  }
  member.consensus.sample_age_ms = 0;
  page.refresh();
  assert.equal(ui.pendingTimer(),5001);
  page.dispose();
  assert.equal(ui.pendingTimer(),undefined);
});

test('local consensus keeps previous-view records and unknown transaction counts separate', () => {
  const ui = open('consensus','en');
  const render = ui.module.roundProgress;
  assert.equal(render(null,15),'');
  assert.equal(render(waitingRound,16),'');
  const last = render({...waitingRound,view:255,requested_view:null,waiting_for_view:false,
    change_view_votes:null,commits:0,proposal_received:false,missing_transactions:null},15);
  assert.match(last,/V255/);
  assert.match(last,/Awaiting proposal/);
  assert.match(last,/Commit records at height/);
  assert.match(last,/0 \/ 5/);
  assert.doesNotMatch(last,/V256|Change to|restore the original/);
  assert.match(last,/Missing transactions<\/dt><dd>—/);
  const fetching = {...waitingRound,waiting_for_view:false,missing_transactions:3};
  assert.match(render(fetching,15),/transaction sync logs/);
  assert.match(render({...fetching,proposal_rejected:true},15),/rejected the proposal/);
  assert.doesNotMatch(render({...waitingRound,commits:5},15),/restore the original/);
  const zh = open('consensus','zh');
  assert.match(zh.module.roundProgress(waitingRound,15),/已有节点发出提交票/);
});

test('network control rechecks the displayed stop impact without pinning block height', async () => {
  const ui = devnetPage();
  const initial = ui.S.overview;
  await ui.event('click','[data-control]',{dataset:{control:'stop',id:'1'}});
  const [{body,options}] = ui.changes;
  assert.equal(body.confirm_halt,false);
  assert.equal(body.revision,initial.revision);
  assert.equal(options.stillCurrent(),true);
  ui.S.overview = {...initial,height:15,common_height:15};
  assert.equal(options.stillCurrent(),true);
  for (const change of [{revision:20},{magic:43},{quorum:4},{busy:true},
      {freshUntil:10},{stale:true},{validating:3},
      {nodes:initial.nodes.map(n=>({...n,quorum_eligible:n.id!==2}))}]) {
    ui.S.overview = {...initial,...change};
    assert.equal(options.stillCurrent(),false,JSON.stringify(change));
  }
  ui.S.overview = initial;
  ui.root.isConnected=false;
  assert.equal(options.stillCurrent(),false);
});

test('network control explains a quorum warning and never resubmits the stop', async () => {
  for (const language of ['zh','en']) {
    const ui = devnetPage(language);
    ui.replies.set('/network/control',new Error('this operation may halt consensus. Confirm the quorum impact'));
    await ui.event('click','[data-control]',{dataset:{control:'restart',id:'1'}});
    assert.match(ui.notices.at(-1),language==='zh' ? /签名门槛/ : /quorum/);
    assert.equal(ui.changes.length,1);
    assert.equal(ui.changes[0].body.confirm_halt,false);
  }
});

test('a console change during polling retires the previous live status without reloading', async () => {
  const ui = open('app','en','data-devnet');
  ui.replies.set('/network',{network_name:'PrivateNet',magic:42,revision:1,fresh_for_secs:10,
    ready:true,quorum:1,running:1,validating:1,quorum_eligible:1,nodes:[{id:1,running:true}]});
  await ui.module;
  await new Promise(setImmediate);
  const status = ui.element('#page-status');
  assert.match(status.innerHTML,/Producing blocks/);
  ui.event('input','#app',{target:{closest:()=>true}});
  ui.replies.set('/network',Object.assign(new Error('not found'),{status:404}));
  await ui.timeout(5000);
  assert.match(status.innerHTML,/Stale/);
  assert.match(ui.element('#alert').innerHTML,/data-reload-console/);
  await ui.event('click','[data-reload-console]');
  assert.deepEqual(ui.calls,['/session','/network','/network']);
});

test('temporary snapshot errors and a missing chart do not suggest changing consoles', async () => {
  const ui = open('app');
  ui.replies.set('/overview',Object.assign(new Error('unavailable'),{status:503}));
  await ui.module;
  await new Promise(setImmediate);
  const alert = ui.element('#alert');
  assert.equal(alert.textContent,'unavailable');
  ui.replies.set('/overview',{snapshot:{},fresh_for_secs:10});
  ui.replies.set('/history?hours=6',Object.assign(new Error('history unavailable'),{status:404}));
  await ui.event('click','[data-refresh]');
  assert.equal(alert.textContent,'history unavailable');
  assert.doesNotMatch(alert.innerHTML,/data-reload-console/);
});

for (const lang of ['zh','en']) {
  test(lang+' keeps a pending telemetry tab switch across a poll and protects edits', async () => {
    const ui = open('ops',lang), page = ui.module.metrics(ui.root);
    ui.replies.set('/metrics','block_height 1');
    await page.refresh();
    let finish;
    ui.replies.set('/monitoring', new Promise(resolve=>{finish=resolve;}));
    const switching = ui.tab('report');
    await page.tick();
    finish({metrics:{enabled:true,port:9090},revision:'profile-1'});
    await switching;
    assert.match(ui.root.innerHTML,/id="telemetry"/);
    assert.ok(ui.root.innerHTML.includes(lang==='zh'?'启用独立指标端口':'Expose a metrics port'));
    ui.event('input','#telemetry',{});
    await ui.tab('logs');
    assert.match(ui.root.innerHTML,/id="telemetry"/);
    assert.deepEqual(ui.calls,['/metrics','/monitoring']);
    ui.window.confirm = ()=>true;
    await ui.tab('metrics');
    assert.match(ui.root.innerHTML,/id="stream"/);
  });

  test(lang+' never opens a delayed signer dialog after leaving and returning', async () => {
    const ui = open('keys',lang), page = ui.module.keys(ui.root,'signers');
    ui.replies.set('/signers',{required_purposes:[],providers:[],principals:[]});
    await page.refresh();
    let finish;
    ui.replies.set('/config',new Promise(resolve=>{finish=resolve;}));
    const pending = ui.event('click','[data-wallet]',{dataset:{wallet:'signer'}});
    await ui.tab('transfer');
    await ui.tab('signers');
    finish({tree:{}});
    await pending;
    assert.deepEqual(ui.dialogs,[]);
    assert.deepEqual(ui.changes,[]);
    await assert.rejects(ui.event('click','[data-wallet]',{dataset:{wallet:'signer'}}),/cancelled by test/);
    assert.deepEqual(ui.dialogs,[lang==='zh'?'配置签名器':'Configure signer']);
  });
}

function signerWizard(lang = 'en') {
  const ui = open('keys',lang);
  const inspect = lang === 'en' ? 'Inspect wallet' : '检查钱包';
  const signer = lang === 'en' ? 'Configure signer' : '配置签名器';
  const values = {path:'./wallets/node.json',password:'local test password',purpose:'transaction',
    state_path:'./data/journal',max_fee_units:'1000'};
  ui.S.overview.role = 'full';
  ui.replies.set('/signers',{required_purposes:[],providers:[],principals:[]});
  ui.replies.set('/config',{revision:'r1',tree:{}});
  ui.replies.set(inspect,new Map(Object.entries(values)));
  ui.replies.set(signer,new Map(Object.entries(values)));
  ui.module.keys(ui.root,'wallet');
  const start = wallet => ui.event('click','[data-wallet]',{dataset:{wallet}});
  return {...ui,fields:ui.replies.get(signer),values,start,async prepare(accounts,total = accounts.length) {
    ui.replies.set('/wallet/open',{accounts,account_count:total});
    await start('open');
    await ui.tab('signers');
  }};
}

const signingAccount = n => ({address:'Address'+n,script_hash:'0x'+String(n).repeat(40),
  public_key_hex:'02'+String(n).repeat(64),has_key:true,is_locked:false,is_default:false});

test('the signer page shows active account purposes independently of next boot settings',async()=>{
  const ui = open('keys','en');
  const page = ui.module.keys(ui.root,'signers');
  const item = {...signingAccount(2),purpose:'transaction'};
  ui.replies.set('/signers',{enabled:true,required_purposes:[],providers:[{kind:'local-nep6'}],principals:[]});
  ui.replies.set('/roles',{local_signer_bindings:{total:51,items:[item]},next_boot:{account:'other-wallet'}});
  await page.refresh();
  assert.match(ui.root.innerHTML,/Address2/);
  assert.match(ui.root.innerHTML,/Transactions/);
  assert.match(ui.root.innerHTML,/51/);
  assert.ok(ui.root.innerHTML.includes(item.script_hash));
  assert.ok(!ui.root.innerHTML.includes(item.public_key_hex));
  assert.doesNotMatch(ui.root.innerHTML,/other-wallet/);
  ui.replies.set('/signers',{enabled:false,required_purposes:[],providers:[],principals:[]});
  await page.refresh();
  assert.doesNotMatch(ui.root.innerHTML,/Address2/);
});

for (const lang of ['zh','en']) {
  test(lang+' binds confirmation and save to the selected NEP-6 account',async()=>{
    const ui = signerWizard(lang);
    const chosen = signingAccount(2);
    await ui.prepare([{...signingAccount(1),is_default:true},chosen,
      {...signingAccount(3),is_locked:true},{...signingAccount(4),has_key:false},
      {...signingAccount(5),public_key_hex:null}]);
    ui.fields.set('account',chosen.script_hash);
    await ui.start('signer');
    const menu = ui.forms.at(-2);
    assert.match(menu,/<select name="account" required>/);
    assert.match(menu,/Address1/);
    assert.match(menu,/Address2/);
    assert.doesNotMatch(menu,/Address[345]|0x[12]{40}" selected/);
    const {path,body,options} = ui.changes.at(-1);
    assert.equal(path,'/signers/configure');
    assert.equal(body.account,chosen.script_hash);
    assert.equal(body.revision,'r1');
    assert.ok(options.confirm.includes(chosen.address));
    assert.ok(options.confirm.includes(chosen.script_hash));
    assert.ok(options.confirm.includes(chosen.public_key_hex));
    assert.ok(!options.confirm.includes(ui.values.password));
    assert.ok(!options.confirm.includes('Address1'));
    assert.equal(ui.changes.length,2);
  });
}

for (const lang of ['zh','en']) {
  test(lang+' Council wallet stays locked on boot and the wizard confirms a single transaction key',async()=>{
    const ui = signerWizard(lang), chosen = signingAccount(2);
    ui.S.overview.role = 'council';
    ui.replies.set('/roles',{deployment:{role:'council'}});
    ui.replies.set('/wallet/open',{accounts:[chosen,{...signingAccount(1),is_locked:true}],account_count:2});
    ui.replies.set(lang === 'zh' ? '绑定到节点' : 'Attach to node',new Map(Object.entries(ui.values)));
    await ui.start('open');
    await ui.start('attach');
    const attach = ui.forms.at(-2);
    assert.match(attach,lang==='zh' ? /保持锁定/ : /locked at startup/);
    assert.doesNotMatch(attach,/启动时解锁|enables unlock at startup/);
    assert.equal(ui.changes[1].path,'/wallet/attach');
    assert.ok(!('candidate_standby' in ui.changes[1].body));
    await ui.tab('signers');
    ui.fields.set('account',chosen.script_hash);
    await ui.start('signer');
    const menu = ui.forms.at(-2);
    assert.match(menu,/Address2/);
    assert.doesNotMatch(menu,/Address1|value="(consensus|oracle_response|state_root)"/);
    const {path,body,options} = ui.changes.at(-1);
    assert.equal(path,'/signers/configure');
    assert.equal(body.account,chosen.script_hash);
    assert.deepEqual([...body.purposes],['transaction']);
    assert.ok(options.confirm.includes(chosen.public_key_hex));
    assert.match(options.confirm,lang==='zh' ? /委员会身份/ : /Council identity/);
    assert.match(options.confirm,lang==='zh' ? /委员会交易/ : /Council transactions/);
    assert.ok(!options.confirm.includes(ui.values.password));
  });
}

test('Council selection respects the next role key, even when another wallet account is the default',async()=>{
  const ui = signerWizard(), chosen = signingAccount(2);
  ui.S.overview.role = 'council';
  ui.replies.set('/roles',{deployment:{role:'council'},next_boot:{role:'council',role_public_key:chosen.public_key_hex}});
  await ui.prepare([{...signingAccount(1),is_default:true},chosen]);
  ui.fields.set('account',signingAccount(1).script_hash);
  await assert.rejects(ui.start('signer'),/Council identity/);
  assert.equal(ui.changes.length,1);
  ui.fields.set('account',chosen.script_hash);
  await ui.start('signer');
  assert.doesNotMatch(ui.forms.at(-2),/Address1/);
  assert.ok(ui.forms.at(-2).includes(chosen.public_key_hex));
  assert.equal(ui.changes.at(-1).body.account,chosen.script_hash);
});

test('manual signer input requires an exact account and never falls back to the inspected file',async()=>{
  const ui = signerWizard();
  await ui.prepare([signingAccount(1)],51);
  for (const invalid of [null,'', '0x12', '0x'+'X'.repeat(40)]) {
    ui.fields.set('account',invalid);
    await assert.rejects(ui.start('signer'),/script hash/i);
    assert.equal(ui.changes.length,1);
  }
  const chosen = signingAccount(8).script_hash;
  ui.fields.set('account',chosen);
  await ui.start('signer');
  assert.match(ui.forms.at(-2),/<input name="account"/);
  assert.match(ui.forms.at(-2),/51/);
  assert.ok(ui.changes.at(-1).options.confirm.includes(chosen));
  assert.equal(ui.changes.at(-1).body.account,chosen);
  assert.ok(!ui.changes.at(-1).options.confirm.includes('Address1'));
});

test('a changed path or a locked account cannot reuse a wallet selection',async()=>{
  const ui = signerWizard();
  await ui.prepare([signingAccount(1),{...signingAccount(2),is_locked:true}]);
  ui.fields.set('account',signingAccount(2).script_hash);
  await assert.rejects(ui.start('signer'),/inspect/i);
  ui.fields.set('account',signingAccount(1).script_hash);
  ui.fields.set('path','./wallets/other.json');
  await assert.rejects(ui.start('signer'),/inspect/i);
  assert.equal(ui.changes.length,1);
});

test('a pending candidate lookup does not reopen the wallet form on another page', async () => {
  const ui = open('keys');
  ui.S.overview.role = 'candidate';
  ui.module.keys(ui.root);
  ui.replies.set('/config',{tree:{}});
  let finish;
  ui.replies.set('/roles',new Promise(resolve=>{finish=resolve;}));
  const pending = ui.event('click','[data-wallet]',{dataset:{wallet:'attach'}});
  await new Promise(setImmediate);
  assert.deepEqual(ui.calls,['/config','/roles']);
  ui.root.isConnected = false;
  finish({deployment:{role:'candidate'}});
  await pending;
  assert.deepEqual(ui.dialogs,[]);
});

test('a one-time result waits for the open dialog only within its original session', async () => {
  for (const end of ['close','sign-out','new-login','timeout']) {
    const ui = open('keys','en'), modal = ui.element('#modal');
    ui.module.keys(ui.root);
    ui.replies.set('/config',{revision:'profile-1'});
    let finish;
    ui.replies.set('/security/rotate-rpc-credentials',new Promise(resolve=>{finish=resolve;}));
    const pending = ui.event('click','[data-wallet]',{dataset:{wallet:'rotate'}})
      .catch(error=>assert.equal(error.message,'cancelled by test'));
    await new Promise(setImmediate);
    assert.equal(ui.changes.length,1);
    modal.open = true;
    finish({});
    await new Promise(setImmediate);
    assert.deepEqual(ui.dialogs,[]);
    if (end === 'close') ui.S.session = {...ui.S.session};
    if (end === 'sign-out') ui.S.session = null;
    if (end === 'new-login') ui.S.session = {session_id:'other'};
    if (end === 'timeout') ui.timeout();
    modal.open = false;
    modal.dispatchEvent(new Event('close'));
    await pending;
    assert.deepEqual(ui.dialogs,end === 'close' ? ['Rotate RPC credentials'] : []);
    if (end === 'timeout') assert.match(ui.notices.at(-1),/Check the host profile/);
    assert.equal(ui.changes.length,1);
  }
});

test('only an active Council deployment offers governance and hides the transfer form',async()=>{
  for (const role of ['council','full',null]) {
    const ui = open('app','en');
    ui.replies.set('/overview',{role,snapshot:{},capabilities:{sign:true,council:true},fresh_for_secs:30});
    await ui.module;
    await new Promise(setImmediate);
    assert.equal(ui.element('nav [data-go="council"]').hidden,role !== 'council');
  }
  const keys = open('keys','en');
  keys.S.overview.role = 'council';
  keys.S.session.signing_enabled = true;
  keys.replies.set('/keys',{key_security:{notes:[]}});
  await keys.module.keys(keys.root,'transfer').refresh();
  assert.doesNotMatch(keys.root.innerHTML,/Approve transfer|id="transfer"/);
  assert.deepEqual(keys.calls,['/keys']);
  const roles = open('config','en');
  roles.S.overview.role = 'council';
  const state = {deployment:{role:'council',rpc:{}},live:{state:'committee_member',ready:true},roles:[]};
  roles.replies.set('/roles',state);
  const page = roles.module.roles(roles.root);
  await page.refresh();
  assert.match(roles.root.innerHTML,/Committee member/);
  assert.match(roles.root.innerHTML,/data-go="council"/);
  state.live.state = 'observer';
  await page.tick();
  assert.match(roles.element('#role-state').innerHTML,/Observing/);
});

function governance(language='en',id=null) {
  const ui = open('council',language), zh = language === 'zh';
  Object.assign(ui.S.overview,{role:'council',snapshot:{network_magic:'0x0000007b'}});
  ui.S.overview.capabilities.council = true;
  Object.assign(ui.S.session,{signing_enabled:true,otp_enabled:true});
  const page = ui.module.council(ui.root);
  const tx = {kind:'council',hash:'0xaaaa',network_magic:123,block_height:150,valid_until_block:203,
    system_fee:'12000000',network_fee:'13000000',min_network_fee:'1000000',committee_address:'address',
    block_hash:'0x222',committee_hash:'0x333',scope:'CalledByEntry',nonce:1,signer_address:'operator',
    total_fees:'25000000',max_fees:'50000000',source:id == null ? 'manual' : 'neo3scan',
    threshold:2,members:['pk-1','pk-2'],signature_count:0,public_key:'pk-1',
    calls:[{contract:'0xbbb',method:'setFeePerByte',flags:15,arguments:['<fee>','9007199254740993']}],
    simulation:{vmstate:'HALT',gasconsumed:'12345678'},commitment:'0xccc',unsigned_tx:'ff00',script:'c0de',request_id:id};
  const preview = {transaction:tx,challenge:'reviewed',review_id:'analysis-only',expires_at:1000};
  const signed = {transaction:{...tx,signature_count:1},signature:'signature-1',public_key:tx.public_key,
    signer_address:'operator',context:{signature:'signature-1'},partial_transaction:'partial-b64',
    invocation_script:'invocation',verification_script:'verification',complete:false,submission_ticket:'server-ticket',relayed:false};
  const proof = new Map([['wallet_password','form-only'],['otp','step-code']]);
  ui.replies.set('/signing/preview',preview);
  ui.replies.set(zh ? '核对委员会交易' : 'Review Council transaction',proof);
  ui.replies.set('/signing/approve',signed);
  const receipt = zh ? '已签名，未提交，未广播' : 'Signed locally · Not submitted or broadcast';
  ui.replies.set(receipt,null);
  const form = {elements:{payload:{value:''}},reset(){this.elements.payload.value = '';}};
  const manual = () => ui.event('submit','#council-local',form);
  const click = (selector,dataset={}) => ui.event('click',selector,{dataset});
  return {...ui,page,form,manual,preview,signed,receipt,click};
}

for (const [lang,kind,draft] of [['zh','hex','aa55'],['en','Base64',' YWJj '],['en','context','{"items":{"a":"signed"} }']]) {
  test(lang+' reviews manual Council '+kind+' without contacting a proposal service',async()=>{
    const ui = governance(lang);
    ui.S.overview.capabilities.council = false;
    ui.page.refresh();
    ui.page.tick();
    assert.equal(ui.element('#council-manual').hidden,false);
    assert.equal(ui.element('#council-site').hidden,true);
    assert.deepEqual(ui.calls,[]);
    ui.form.elements.payload.value = draft;
    await ui.manual();
    assert.deepEqual(ui.calls,['/signing/preview','/signing/approve']);
    assert.deepEqual({...ui.requests[0].body},{kind:'council',payload:draft});
    assert.deepEqual({...ui.requests[1].body},{challenge:'reviewed',wallet_password:'form-only'});
    assert.equal(ui.requests[1].headers['x-neo-otp'],'step-code');
    const [review,result] = ui.forms;
    for (const field of ['0xaaaa','0xccc','pk-1','pk-2','setFeePerByte','&lt;fee&gt;','9007199254740993','ff00','c0de','HALT','0.12345678','0.01000000']) {
      assert.ok(review.includes(field),field);
    }
    assert.match(result,/data-copy="signature-1"/);
    assert.match(review,lang==='zh' ? /小端网络魔数/ : /little-endian network magic/);
    assert.match(result,/data-copy="pk-1"/);
    assert.match(result,/data-copy="\{&quot;signature&quot;/);
    assert.match(result,/data-copy="partial-b64"/);
    assert.match(result,lang==='zh' ? /不可广播/ : /Do not broadcast/);
    assert.equal(ui.dialogs.at(-1),ui.receipt);
    assert.equal(ui.submits.at(-1),'');
    assert.doesNotMatch(ui.forms.join('')+ui.root.innerHTML,/server-ticket|form-only|step-code/);
  });
}

test('Council presentation distinguishes attribute types, exact unit fees and timing limits',async()=>{
  const ui=governance('en');
  const call=(method,current,...args)=>({contract:'native',method,current,flags:3,arguments:args});
  ui.preview.transaction.calls=[
    call('setAttributeFee','100000000','33','200000000'),
    call('setAttributeFee','25000000','34','0'),
    call('setMinimumDeploymentFee','0','9223372036854775807'),
    call('setMaxValidUntilBlockIncrement','5760','8640'),
    call('setMaxTraceableBlocks','2102400','1200000'),
    call('setMaxNotValidBeforeDelta',null,'120'),
    call('setTemporaryStorageMaxTTL','31536000000','60000'),
  ];
  await ui.manual();
  const html=ui.forms[0];
  for(const text of ['Conflicts','2.00000000 GAS × signer count','Current 1.00000000 GAS · +100%',
      'NotaryAssisted','0.00000000 GAS × (NKeys + 1)','92233720368.54775807 GAS',
      '8,640 blocks','Current 5,760 blocks · +50%','1,200,000 blocks','120 blocks',
      'No comparable current value','60000 ms','Current 31536000000 ms','notary requests',
      'deployment budget','earliest queryable block']) assert.ok(html.includes(text),text);
  assert.doesNotMatch(html,/0\.00000033 GAS|0\.00000034 GAS|0\.00000120 GAS/);
});

test('Council review leads with exact locally decoded changes and labels only verified keys',async()=>{
  const ui = governance();
  ui.page.refresh();
  const tx = ui.preview.transaction;
  const call = (method,...args) => ({contract:'0x123',method,flags:15,arguments:args});
  tx.calls = [
    call('setGasPerBlock','100000000'),call('setFeePerByte','9007199254740993'),
    call('setMillisecondsPerBlock','3000'),call('designateAsRole','8',['a','b']),
    call('unblockAccount','<address>'),
  ];
  tx.signature_count = 1;
  tx.verified_signers = ['pk-2'];
  ui.signed.transaction.verified_signers = ['pk-1','pk-2'];
  await ui.manual();
  const [review,result] = ui.forms;
  assert.ok(review.indexOf('setGasPerBlock') < review.indexOf('0xaaaa'));
  for (const field of ['1.00000000 GAS','90071992.54740993 GAS','3000 ms','Oracle · 2 keys','&lt;address&gt;']) {
    assert.ok(review.includes(field),field);
  }
  assert.doesNotMatch(review,/<address>/);
  assert.equal(review.match(/Signature verified/g)?.length,1);
  assert.equal(result.match(/Signature verified/g)?.length,2);
});

test('Council analysis uses only the open preview and a separate code, with local combined effects',async()=>{
  const ui = governance();
  Object.assign(ui.S.overview.capabilities,{transaction_advisor:true,council:false});
  Object.assign(ui.S.session,{model_analysis_enabled:true,otp_for_all_changes:true});
  ui.page.refresh();
  const tx = ui.preview.transaction;
  tx.calls = [
    {contract:'neo',method:'setGasPerBlock',current:'500000000',arguments:['100000000']},
    {contract:'policy',method:'setMillisecondsPerBlock',current:'15000',arguments:['3000']},
  ];
  tx.issuance={target_ms:15000,proposed_target_ms:3000,direction:'unchanged',
    daily_datoshi:'2880000000000',proposed_daily_datoshi:'2880000000000'};
  let approve;
  const proof = ui.replies.get('Review Council transaction');
  ui.replies.set('Review Council transaction',new Promise(resolve=>{approve=()=>resolve(proof);}));
  ui.form.elements.payload.value = 'private-body';
  const pending = ui.manual();
  await new Promise(resolve=>setImmediate(resolve));
  const html = ui.forms[0];
  assert.match(html,/AI governance review/);
  assert.match(html,/Current 5\.00000000 GAS/);
  assert.match(html,/Current 15000 ms/);
  assert.match(html,/unchanged at the target intervals/);
  assert.match(html,/id="council-ai-code"/);
  assert.deepEqual(ui.calls,['/signing/preview']);
  const panel = ui.element('#council-findings'), button = ui.element('#council-advise');
  const code = ui.element('#council-ai-code');
  panel.isConnected=button.isConnected=true;
  const ask = async()=>{
    code.value='123456';
    await ui.event('click','#council-advise',button);
  };
  await ui.event('click','#council-advise',button);
  assert.match(panel.innerHTML,/six-digit code/);
  assert.equal(ui.calls.length,1);
  const report = {hash:tx.hash,block_hash:tx.block_hash,network_magic:tx.network_magic,block_height:tx.block_height,
    advisory_only:true, observations_changed:true,advice:{checks:['timing','issuance']}};
  ui.replies.set('/council/advise',report);
  await ask();
  assert.deepEqual(ui.calls,['/signing/preview','/council/advise']);
  assert.deepEqual({...ui.requests[1].body},{review_id:'analysis-only'});
  assert.deepEqual({...ui.requests[1].headers},{'x-neo-otp':'123456'});
  assert.equal(code.value,'');
  assert.match(panel.innerHTML,/AI review priorities/);
  assert.match(panel.innerHTML,/Height changed/);
  assert.ok(panel.innerHTML.indexOf('#2')<panel.innerHTML.indexOf('#1'));
  for (const invalid of [{network_magic:128},{hash:'replaced'},{block_hash:'different'},{block_height:0},
    {advisory_only:false},{advice:{checks:['<script>','fees']}},{advice:{checks:['designation']}},
    {advice:{checks:['issuance','issuance']}},{advice:{checks:['fees']}}]) {
    ui.replies.set('/council/advise',{...report,...invalid});
    await ask();
    assert.match(panel.innerHTML,/Advice unavailable/);
    assert.doesNotMatch(panel.innerHTML,/priorities|script|designation/);
  }
  ui.replies.set('/council/advise',new Error('private provider output'));
  await ask();
  assert.doesNotMatch(panel.innerHTML,/private provider/);
  approve();
  await pending;
  assert.equal(ui.requests.at(-1).path,'/signing/approve');
  assert.equal(ui.requests.at(-1).headers['x-neo-otp'],'step-code');
  assert.deepEqual({...ui.requests.at(-1).body},{challenge:'reviewed',wallet_password:'form-only'});
  assert.ok(!ui.calls.includes('/council'));
});

for (const phase of ['before a request','during a successful request','during a failed request']) {
  test('Council advice expires visibly when node status goes stale '+phase,async()=>{
    const ui = governance();
    Object.assign(ui.S.overview.capabilities,{sign:false,council_inspection:true,transaction_advisor:true});
    Object.assign(ui.S.session,{signing_enabled:false,model_analysis_enabled:true,otp_for_all_changes:true});
    ui.S.live = false;
    ui.page.refresh();
    ui.form.reportValidity = ()=>true;
    ui.form.elements.payload.value = 'draft';
    const tx = ui.preview.transaction;
    delete tx.public_key;
    ui.replies.set('/council/inspect',{transaction:tx,read_only:true,review_id:'unarmed'});
    let close, resolve, reject;
    ui.replies.set('Inspect only',new Promise(done=>{close=done;}));
    ui.replies.set('/council/advise',new Promise((ok,fail)=>{resolve=ok;reject=fail;}));
    const pending = ui.event('click','#inspect-local',{form:ui.form});
    await new Promise(done=>setImmediate(done));
    const panel = ui.element('#council-findings'), button = ui.element('#council-advise');
    const code = ui.element('#council-ai-code');
    panel.isConnected = button.isConnected = true;
    code.value = '123456';
    const expire = ()=>{ ui.advance(100); ui.page.expire(); };
    const before = phase.startsWith('before');
    if (before) expire();
    const request = ui.event('click','#council-advise',button);
    if (!before) {
      assert.match(panel.textContent,/Analyzing/);
      expire();
    }
    if (phase.includes('failed')) reject(new Error('private failure'));
    else resolve({hash:tx.hash,network_magic:tx.network_magic,block_hash:tx.block_hash,
      block_height:tx.block_height,advisory_only:true,advice:{checks:['fee_schedule','fees']}});
    await request;
    assert.match(panel.innerHTML,/stale.*[Cc]lose.*refresh.*review/);
    assert.doesNotMatch(panel.innerHTML,/AI review priorities|private failure|123456/);
    assert.equal(button.disabled,true);
    assert.equal(code.disabled,true);
    assert.equal(code.value,'');
    close(null);
    await pending;
    assert.deepEqual(ui.calls,before ? ['/council/inspect'] : ['/council/inspect','/council/advise']);
    assert.equal(ui.form.elements.payload.value,'draft');
  });
}

test('closed or replaced reviews discard late Council model answers',async()=>{
  for (const changed of ['close','session','permission','input']) {
    const ui = governance('zh');
    Object.assign(ui.S.overview.capabilities,{transaction_advisor:true});
    ui.S.session.model_analysis_enabled=true;
    ui.page.refresh();
    let resolve;
    const review = new Promise(done=>{resolve=done;});
    const tx = ui.preview.transaction;
    ui.replies.set('/council/advise',review);
    let done;
    ui.replies.set('核对委员会交易',new Promise(ok=>{done=ok;}));
    ui.form.elements.payload.value='private';
    const pending=ui.manual();
    await new Promise(ok=>setImmediate(ok));
    const panel=ui.element('#council-findings'), button=ui.element('#council-advise');
    panel.isConnected=button.isConnected=true;
    const request=ui.event('click','#council-advise',button);
    assert.match(ui.forms[0],/AI 治理解读/);
    assert.doesNotMatch(ui.forms[0],/id="council-ai-code"/);
    assert.deepEqual({...ui.requests.at(-1).headers},{});
    if (changed==='close') panel.isConnected=false;
    if (changed==='session') { ui.S.session.session_id='other'; ui.advance(100); }
    if (changed==='permission') ui.S.session.model_analysis_enabled=false;
    if (changed==='input') ui.form.elements.payload.value='replacement';
    resolve({hash:tx.hash,network_magic:tx.network_magic,block_hash:tx.block_hash,block_height:tx.block_height,
      advisory_only:true,advice:{checks:['fee_schedule']}});
    await request;
    assert.doesNotMatch(panel.innerHTML,/AI 建议优先核对/);
    if (changed==='close' || changed==='session') assert.equal(panel.innerHTML,'');
    ui.S.session.session_id='ended';
    done(new Map());
    await assert.rejects(pending,/签名权限、会话或交易已变更/);
    assert.deepEqual(ui.calls,['/signing/preview','/council/advise']);
  }
});

test('Council estimates keep exact large amounts and show equal-size key rotations',async()=>{
  const ui=governance('en');
  ui.preview.transaction.calls=[
    {contract:'neo',method:'setGasPerBlock',current:'500000000',arguments:['100000000']},
    {contract:'role',method:'designateAsRole',current:2,arguments:['8',['old','incoming']],active_keys:['old','outgoing'],scheduled_keys:['scheduled','alternate']},
    {contract:'policy',method:'setExecFeeFactor',current:'9007199254740993',arguments:['9007199254740994']},
    {contract:'policy',method:'setFeePerByte',current:'0',arguments:['100']},
  ];
  ui.preview.transaction.issuance={target_ms:15000,proposed_target_ms:15000,direction:'decrease',
    scheduled_gas_per_block:'400000000',daily_datoshi:'2880000000000',proposed_daily_datoshi:'576000000000'};
  await ui.manual();
  const html=ui.forms[0];
  for (const text of ['−80%','28,800 → 5,760 GAS','4.00000000 GAS per block','Current 9007199254740993',
    'Up less than 0.01%', 'Added 1','Removed 1','Compare rotated keys','data-copy="incoming"','data-copy="outgoing"',
    'replacement is scheduled','data-copy="scheduled"','Byte fee change per KiB +0.00102400 GAS',
    'Network margin 0.12000000 GAS','Signer headroom 0.25000000 GAS']) {
    assert.ok(html.includes(text),text);
  }
  assert.doesNotMatch(html,/Infinity|NaN|data-copy="old"/);
  assert.deepEqual(ui.calls,['/signing/preview','/signing/approve']);
});

const handoverKeys = (...ids) => ids.map(id=>'02'+id.toString(16).padStart(64,'0'));
function serviceDesignation() {
  return {
    contract:'0x49cf4e5378ffcd4dec034fd98a174c5491e395e2',method:'designateAsRole',flags:11,
    current:3,active_keys:handoverKeys(1,2,3),scheduled_keys:handoverKeys(2,3,4,5),
    arguments:['8',handoverKeys(1,4,5,6,7,8,9)],
    handover:{baseline:'scheduled',baseline_nodes:4,baseline_required:3,proposed_nodes:7,
      proposed_required:5,retained:2,minimum_new_signers:3,earliest_height:152},
  };
}

for (const language of ['en','zh']) {
  test(language+' Council service handover keeps active key changes separate from the scheduled signing baseline',async()=>{
    const zh=language==='zh', ui=governance(language);
    const tx=ui.preview.transaction;
    tx.calls=[serviceDesignation(),{
      ...serviceDesignation(),current:4,active_keys:handoverKeys(1,2,3,4),scheduled_keys:null,
      arguments:['4',handoverKeys(1,2,3,5)],
      handover:{baseline:'active',baseline_nodes:4,baseline_required:3,proposed_nodes:4,
        proposed_required:3,retained:3,minimum_new_signers:0,earliest_height:152},
    },{method:'setStoragePrice',arguments:['100'],current:'80',flags:3}];
    ui.S.overview.capabilities.transaction_advisor=true;
    ui.S.session.model_analysis_enabled=true;
    ui.page.refresh();
    const title=zh?'核对委员会交易':'Review Council transaction';
    const proof=ui.replies.get(title);
    let confirm;
    ui.replies.set(title,new Promise(done=>{confirm=()=>done(proof);}));
    const request=ui.manual();
    await new Promise(setImmediate);
    const review=ui.forms[0];
    assert.match(review,zh?/新增 6.*移除 2/:/Added 6.*Removed 2/);
    assert.match(review,zh?/下一块角色公钥/:/Keys for the next block/);
    assert.deepEqual(ui.calls,['/signing/preview']);
    const panel=ui.element('#council-findings'),button=ui.element('#council-advise');
    panel.isConnected=button.isConnected=true;
    const answer={hash:tx.hash,network_magic:tx.network_magic,block_height:tx.block_height,
      block_hash:tx.block_hash,advisory_only:true,advice:{checks:['designation','fees']}};
    ui.replies.set('/council/advise',answer);
    await ui.event('click','#council-advise',button);
    for (const html of [review,panel.innerHTML]) {
      assert.equal(html.match(/class="service-handover"/g)?.length,2);
      for (const text of ['Oracle','StateValidator','3/4 → 5/7','3/4 → 3/4',
        ...(zh ? ['服务签名门槛','H151 已安排名单','H150 当前名单','留任 2 名','至少需 3 名新成员签名',
          '无需新成员签名','若在 H151 入块','最早可在 H152 生效','另行核实']
          : ['service signature threshold','Scheduled H151 roster','Current H150 roster','2 retained',
            'At least 3 new signers','no new signer','If included at H151','no earlier than H152','separately'])]) {
        assert.ok(html.includes(text),text);
      }
    }
    assert.match(panel.innerHTML,/#1 · Oracle/);
    assert.match(panel.innerHTML,/#2 · StateValidator/);
    assert.doesNotMatch(panel.innerHTML,/02[0-9a-f]{64}/);
    assert.deepEqual({...ui.requests.at(-1).body},{review_id:'analysis-only'});
    answer.advice.checks=['fee_schedule','designation'];
    await ui.event('click','#council-advise',button);
    assert.equal(panel.innerHTML.match(/class="service-handover"/g)?.length,2);
    answer.advice.checks=['fee_schedule','expiry'];
    await ui.event('click','#council-advise',button);
    assert.match(panel.innerHTML,/governance-priorities/);
    assert.doesNotMatch(panel.innerHTML,/service-handover/);
    confirm();
    await request;
    assert.deepEqual({...ui.requests.at(-1).body},{challenge:'reviewed',wallet_password:'form-only'});
  });
}

test('Council service handover handles a first designation and omits unsupported or inconsistent evidence',async()=>{
  const ui=governance(),tx=ui.preview.transaction;
  const render=async (call,height=150)=>{
    tx.block_height=height;
    tx.calls=[call];
    const index=ui.forms.length;
    await ui.manual();
    return ui.forms[index];
  };
  const first={...serviceDesignation(),current:0,active_keys:[],scheduled_keys:null,arguments:['8',handoverKeys(1)],
    handover:{baseline:'active',baseline_nodes:0,baseline_required:0,proposed_nodes:1,
      proposed_required:1,retained:0,minimum_new_signers:1,earliest_height:152}};
  const firstHtml=await render(first);
  assert.match(firstHtml,/None designated → 1\/1/);
  assert.match(firstHtml,/At least 1 new signer/);
  const largest={...first,arguments:['8',handoverKeys(...Array.from({length:32},(_,i)=>i+1))],
    handover:{...first.handover,proposed_nodes:32,proposed_required:22,minimum_new_signers:22,earliest_height:2**32-1}};
  const lastHtml=await render(largest,2**32-3);
  assert.match(lastHtml,/None designated → 22\/32/);
  assert.match(lastHtml,/no earlier than H4,294,967,295/);
  const call=serviceDesignation();
  for (const invalid of [
    {handover:null},{handover:undefined},{current:null},{active_keys:null},{scheduled_keys:null},
    {scheduled_keys:handoverKeys(2,3,4,4)}, {arguments:['8',handoverKeys(1,4,5,6,7,8,8)]},
    {active_keys:['bad',...call.active_keys.slice(1)]},{arguments:[8,call.arguments[1]]},
    {arguments:['16',call.arguments[1]]},{arguments:['32',call.arguments[1]]},
    {method:'setFeePerByte',arguments:['100']},
    ...[{baseline:'active'},{baseline_nodes:3},{baseline_required:2},{proposed_nodes:6},
      {proposed_required:4},{retained:1,minimum_new_signers:4},{minimum_new_signers:'3'},
      {earliest_height:151},{extra:'unexpected'}].map(change=>({handover:{...call.handover,...change}})),
  ]) assert.doesNotMatch(await render({...call,...invalid}),/service-handover/);
  assert.doesNotMatch(await render(call,151),/service-handover/);
  const overflow={...call,handover:{...call.handover,earliest_height:2**32}};
  assert.doesNotMatch(await render(overflow,2**32-2),/service-handover/);
});

test('Council fee margins keep integer precision and skip ambiguous byte charges',async()=>{
  const make = async count=>{
    const ui=governance('en');
    const tx=ui.preview.transaction;
    tx.network_fee='9007199254740993';
    tx.min_network_fee='9007199254740992';
    tx.system_fee='12345678';
    tx.total_fees=tx.max_fees='9007199267086671';
    tx.calls=Array(count).fill({contract:'policy',method:'setFeePerByte',current:'200',arguments:['100']});
    await ui.manual();
    return ui.forms[0];
  };
  const one=await make(1);
  assert.match(one,/Byte fee change per KiB −0.00102400 GAS/);
  assert.match(one,/Network margin 0\.00000001 GAS · System margin 0\.00000000 GAS · Signer headroom 0\.00000000 GAS/);
  assert.doesNotMatch(await make(2),/per KiB/);
});

test('disabled local VM takes priority over Council signing and wallet prompts',()=>{
  const ui=governance('en');
  Object.assign(ui.S.overview.capabilities,{sign:true,vm_simulation:false,council_inspection:false});
  ui.page.refresh();
  assert.match(ui.element('#council-policy').innerHTML,/max_gas_invoke/);
  assert.equal(ui.element('#council-policy').hidden,false);
});

test('model setup differentiates the binary, attached profile and active provider',()=>{
  const ui=governance('en');
  const hint=()=>{ui.page.refresh();return ui.element('#council-analysis').innerHTML;};
  Object.assign(ui.S.overview.capabilities,{diagnostics:false,profile:false});
  assert.match(hint(),/ai-diagnostics/);
  assert.doesNotMatch(hint(),/data-go/);
  ui.S.overview.capabilities.diagnostics=true;
  assert.match(hint(),/--config/);
  ui.S.overview.capabilities.profile=true;
  assert.match(hint(),/data-arg="model"/);
  ui.S.overview.capabilities.transaction_advisor=true;
  assert.match(hint(),/data-arg="otp"/);
  ui.S.session.model_analysis_enabled=true;
  assert.equal(hint(),'');
  assert.deepEqual(ui.calls,[]);
});

test('manual review without a model remains local and links to the missing setting',async()=>{
  const ui=governance();
  ui.page.refresh();
  assert.match(ui.element('#council-analysis').innerHTML,/data-go="assistant"/);
  ui.S.overview.capabilities.transaction_advisor=true;
  ui.page.tick();
  assert.match(ui.element('#council-analysis').innerHTML,/data-go="access"/);
  ui.preview.transaction.calls=[{contract:'policy',method:'blockAccount',current:false,arguments:['acct']},
    {contract:'role',method:'designateAsRole',current:4,arguments:['8',['k1','k2']]}];
  await ui.manual();
  assert.match(ui.forms[0],/Currently allowed/);
  assert.match(ui.forms[0],/Current key count 4/);
  assert.match(ui.forms[0],/Local review checklist/);
  assert.doesNotMatch(ui.forms[0],/council-advise/);
  assert.deepEqual(ui.calls,['/signing/preview','/signing/approve']);
});

for (const lang of ['zh','en']) {
  const zh = lang === 'zh';
  const tokenPath = zh ? /--admin-token-file[^。]*路径/ : /--admin-token-file[^.]*path/i;
  const checkStartup = html => {
    assert.match(html,tokenPath);
    assert.match(html,zh ? /工作目录/ : /working directory/i);
    for (const flag of ['--config','--network','--admin-policy-file','--check-config']) assert.ok(html.includes(flag),flag);
    assert.doesNotMatch(html,/--network (mainnet|testnet)\b|--wallet-password/);
  };
  test(lang+' Council signing setup preserves the network and policy from inspection through wallet binding',async()=>{
    const ui = governance(lang);
    const cap = ui.S.overview.capabilities;
    Object.assign(cap,{sign:false,profile:false,council_inspection:true});
    ui.S.session.signing_enabled = false;
    ui.page.refresh();
    const hint = ui.element('#council-policy');
    checkStartup(hint.innerHTML);
    assert.match(hint.innerHTML,/init --role council/);
    assert.doesNotMatch(hint.innerHTML,/--admin-signing/);

    Object.assign(cap,{profile:true,attach:true,signers:true});
    ui.page.tick();
    const wizard = signerWizard(lang), account = signingAccount(2);
    wizard.S.overview.role = 'council';
    wizard.replies.set('/roles',{deployment:{role:'council'}});
    await wizard.prepare([account]);
    wizard.fields.set('account',account.script_hash);
    await wizard.start('signer');
    for (const html of [hint.innerHTML,wizard.changes.at(-1).options.confirm]) {
      checkStartup(html);
      assert.doesNotMatch(html,/init --role council/);
      assert.match(html,/--web --admin-signing/);
      assert.match(html,zh ? /不[要用].*启动密码|无需.*启动密码/ : /no (?:wallet )?(?:boot|startup) password/i);
      assert.match(html,/TOTP/);
    }
    cap.sign = true;
    ui.page.tick();
    assert.match(hint.innerHTML,/TOTP/);
    assert.match(hint.innerHTML,/data-go="access"/);
    assert.doesNotMatch(hint.innerHTML,/--admin-token-file|--check-config/);
    assert.deepEqual(ui.calls,[]);
  });

  test(lang+' transfer signing setup and access security explain the fixed token file path',async()=>{
    const ui = open('keys',lang);
    ui.S.overview.role = 'full';
    ui.S.overview.capabilities.sign = false;
    const page = ui.module.keys(ui.root,'transfer');
    await page.refresh();
    assert.match(ui.root.innerHTML,tokenPath);
    assert.match(ui.root.innerHTML,/--web --admin-signing/);
    assert.match(ui.root.innerHTML,/TOTP/);
    const access = open('access',lang);
    access.replies.set('/security/access',{...access.S.session,persistent:true,signing_available:false,policy:{}});
    await access.module.access(access.root,'otp').refresh();
    assert.match(access.root.innerHTML,tokenPath);
    assert.match(access.root.innerHTML,/name="allow_signing"[^>]*disabled/);
    ui.S.overview.capabilities.sign = true;
    await page.refresh();
    assert.match(ui.root.innerHTML,/TOTP/);
    assert.doesNotMatch(ui.root.innerHTML,/--admin-token-file/);
  });
}

test('Council setup explains which startup option prevents wallet binding',()=>{
  const ui = governance();
  Object.assign(ui.S.overview.capabilities,{sign:false,profile:false,attach:false,signers:false});
  ui.page.refresh();
  const hint = ui.element('#council-policy');
  assert.match(hint.innerHTML,/--config/);
  assert.doesNotMatch(hint.innerHTML,/data-go="access"/);
  ui.S.overview.capabilities.profile = true;
  ui.page.tick();
  assert.match(hint.innerHTML,/wallet.*startup|startup.*wallet/i);
  assert.doesNotMatch(hint.innerHTML,/data-go="keys"/);
  assert.deepEqual(ui.calls,[]);
});

test('Council signing checks live permissions, draft identity, source and network before approval',async()=>{
  const ui = governance();
  ui.S.session.signing_enabled = false;
  ui.page.refresh();
  assert.match(ui.element('#council-policy').innerHTML,/--admin-signing/);
  assert.match(ui.element('#council-policy').innerHTML,/data-go="access"/);
  Object.assign(ui.S.overview.capabilities,{sign:false,attach:true,signers:true});
  ui.page.tick();
  assert.match(ui.element('#council-policy').innerHTML,/data-go="keys"/);
  ui.S.overview.capabilities.sign = true;
  await assert.rejects(ui.manual(),/permissions/);
  ui.S.session.signing_enabled = true;
  ui.S.overview.stale = true;
  ui.page.expire();
  await assert.rejects(ui.manual(),/permissions/);
  assert.deepEqual(ui.calls,[]);
  ui.S.overview.stale = false;
  ui.page.tick();
  const pending = ui.manual();
  ui.form.elements.payload.value = 'changed';
  await pending;
  assert.match(ui.notices.at(-1),/changed/);
  ui.preview.transaction.request_id = 42;
  await assert.rejects(ui.manual(),/Cannot verify/);
  ui.preview.transaction.request_id = null;
  ui.preview.transaction.network_magic++;
  await assert.rejects(ui.manual(),/Cannot verify/);
  assert.ok(ui.calls.every(p=>p==='/signing/preview'));
  assert.deepEqual(ui.dialogs,[]);
});

async function withProposal(extra={}) {
  const ui = governance('en',42);
  ui.page.refresh();
  await ui.tab('neo3scan');
  ui.page.tick();
  ui.page.refresh();
  assert.deepEqual(ui.calls,[]);
  ui.replies.set('/council',{network:'mainnet',proposals:[],next_offset:10});
  await ui.click('[data-load-proposals]');
  assert.match(ui.element('#council-list').innerHTML,/No Council proposals/);
  assert.match(ui.element('#council-list').innerHTML,/data-next-page/);
  const row = {id:42,title:'Test <motion>',status:'PENDING',hash:'0xaaaa',
    signers_required:extra.signers_required ?? 2,signatures_collected:extra.signatures?.length ?? 0};
  ui.replies.set('/council',{network:'mainnet',proposals:[row],next_offset:null});
  await ui.click('[data-next-page]');
  assert.match(ui.element('#council-list').innerHTML,/Test &lt;motion&gt;/);
  const detail = {...row,params:{hash:row.hash,unsigned_tx:'ff00'},signatures:[],...extra};
  ui.replies.set('/council',detail);
  await ui.click('[data-proposal]',{proposal:'42'});
  assert.deepEqual(ui.requests.map(r=>({...r.body})),[
    {action:'list',offset:0},{action:'list',offset:10},{action:'detail',id:42},
  ]);
  return {...ui,detail};
}

test('unarmed Council observers can inspect both sources and cannot turn a review into approval',async()=>{
  for (const fromSite of [false,true]) {
    const ui = fromSite ? await withProposal() : governance();
    Object.assign(ui.S.overview.capabilities,{sign:false,council_inspection:true,transaction_advisor:true});
    Object.assign(ui.S.session,{signing_enabled:false,model_analysis_enabled:true,otp_enabled:false,otp_for_all_changes:true});
    ui.page.refresh();
    ui.form.reportValidity=()=>true;
    ui.form.elements.payload.value='private-body';
    const {transaction:tx}=ui.preview;
    delete tx.public_key;
    delete tx.signer_address;
    tx.max_fees=null;
    tx.valid_until_block=tx.block_height+2;
    const doc = {transaction:tx,read_only:true,review_id:'unarmed',signals:{tight_system_fee:true}};
    ui.replies.set('/council/inspect',doc);
    let close;
    ui.replies.set('Inspect only',new Promise(resolve=>{close=resolve;}));
    const open = ()=>fromSite ? ui.click('[data-inspect-proposal]') :
      ui.event('click','#inspect-local',{form:ui.form});
    const pending=open();
    await new Promise(resolve=>setImmediate(resolve));
    assert.equal(ui.requests.at(-1).path,'/council/inspect');
    const rendering=ui.forms[0];
    assert.match(rendering,/Read-only inspection/);
    assert.match(rendering,/near expiry/);
    assert.match(rendering,/at least 90% of the system fee/);
    assert.doesNotMatch(rendering,/wallet_password|name="otp"|Sign only|id="council-ai-code"|Total fees \/ limit/);
    assert.equal(ui.submits[0],'');
    const panel=ui.element('#council-findings'),button=ui.element('#council-advise');
    panel.isConnected=button.isConnected=true;
    ui.replies.set('/council/advise',{hash:tx.hash,block_height:tx.block_height,block_hash:tx.block_hash,
      network_magic:tx.network_magic,advisory_only:true,advice:{checks:['fee_schedule','expiry']}});
    await ui.event('click','#council-advise',button);
    assert.deepEqual({...ui.requests.at(-1).body},{review_id:'unarmed'});
    assert.match(panel.innerHTML,/AI review priorities/);
    close(null);
    await pending;
    assert.equal(ui.form.elements.payload.value,'private-body');
    assert.ok(ui.calls.every(path=>!path.startsWith('/signing')));
    assert.equal(ui.calls.filter(path=>path==='/council').length,fromSite ? 3 : 0);
    doc.challenge='unexpected';
    await assert.rejects(open(),/Cannot verify/);
  }
});

test('proposal ID and transaction hash must remain consistent through the local preview',async()=>{
  await assert.rejects(withProposal({params:{hash:'0xabba',unsigned_tx:'ff00'}}),/changed.*[Rr]eload/);
  const ui = await withProposal({params:{hash:'AAAA',unsigned_tx:'ff00'}});
  ui.preview.transaction.hash = '0xabcd';
  await assert.rejects(ui.click('[data-sign-proposal]'),/Cannot verify/);
  assert.deepEqual(ui.dialogs,[]);
  assert.deepEqual(ui.calls.slice(3),['/signing/preview']);
});

test('only an open proposal with transaction bytes can request a local review',async()=>{
  for (const field of [{status:'LOCKED'},{status:'EXECUTED'},{locked:true},{executed:true},{broadcast_at:'done'},
    {signatures:[{},{}]},
    {metadata:{offchain_packet_only:true}},{params:{unsigned_tx:'ff00',broadcast_witness:{}}},{params:{}}]) {
    const ui = await withProposal(field);
    assert.doesNotMatch(ui.element('#council-detail').innerHTML,/data-sign-proposal/);
    await ui.click('[data-sign-proposal]');
    assert.deepEqual(ui.calls,['/council','/council','/council']);
  }
});

test('Neo3Scan review passes the selected object, a complete signature is not automatically submitted',async()=>{
  const ui = await withProposal();
  Object.assign(ui.signed,{complete:true,raw_transaction:'signed-b64'});
  ui.signed.transaction.signature_count = 2;
  await ui.click('[data-sign-proposal]');
  assert.equal(ui.requests[3].body.proposal,ui.detail);
  assert.equal(ui.requests[3].body.source,'neo3scan');
  assert.equal(ui.requests[3].body.kind,'council');
  assert.match(ui.forms[0],/Neo3Scan · #42/);
  assert.match(ui.forms[1],/data-copy="signed-b64"/);
  assert.doesNotMatch(ui.forms[1],/partial-b64|server-ticket/);
  assert.equal(ui.submits[1],'Submit signature to Neo3Scan');
  assert.deepEqual(ui.calls.slice(3),['/signing/preview','/signing/approve']);
});

test('Council receipts allow manual selection of context and transaction bytes without clipboard access',async()=>{
  for (const [site,complete] of [[false,false],[false,true],[true,false],[true,true]]) {
    const ui = site ? await withProposal() : governance('zh');
    const bytes = (complete ? 'complete' : 'partial')+'A'.repeat(4096);
    Object.assign(ui.signed,{complete,raw_transaction:complete ? bytes : null,partial_transaction:complete ? null : bytes});
    if (site) {
      if (complete) {
        ui.replies.set(ui.receipt,new Map());
        ui.replies.set('/council',{request_id:42,status:'manual'});
        ui.replies.set('Submit signature to Neo3Scan',null);
      }
      await ui.click('[data-sign-proposal]');
    } else {
      ui.page.refresh();
      ui.form.elements.payload.value = 'unsigned';
      await ui.manual();
    }
    const sent = ui.requests.length;
    assert.equal(ui.requests.filter(r=>r.body.action==='submit').length,Number(site && complete));
    for (const html of ui.forms.slice(1)) {
      assert.match(html,site ? /This member’s invocation script · Hex/ : /本次签名成员的调用脚本 · Hex/);
      assert.match(html,site ? /This member’s verification script · Hex/ : /本次签名成员的验证脚本 · Hex/);
      assert.match(html,site ? /copy the merged context or transaction/ : /多签交接请复制合并后的上下文或交易/);
      assert.equal((html.match(/data-council-select/g) || []).length,2);
      assert.equal(html.split(bytes).length,2); // One copy source, no second plaintext until selected.
      const fields = html.match(/<textarea [^>]*><\/textarea>/g);
      assert.equal(fields.length,2);
      assert.match(fields[0],site ? /aria-label="Merged context · JSON"/ : /aria-label="合并后的上下文 · JSON"/);
      assert.match(fields[1],/aria-label="[^"]+ · Base64"/);
      for (const field of fields) {
        for (const attr of ['readonly','hidden','wrap="soft"','spellcheck="false"']) assert.ok(field.includes(attr));
        assert.doesNotMatch(field,/ name=/);
      }
    }
    const group=ui.element('.council-handoff'), field=group.querySelector('textarea');
    const toggle={closest:()=>group,setAttribute(key,value){this[key]=value;}};
    const click=()=>ui.event('click','[data-council-select]',toggle);
    for (const body of [JSON.stringify(ui.signed.context),bytes]) {
      group.querySelector('[data-copy]').dataset.copy = body;
      let selected;
      field.hidden = true;
      field.select = ()=>{selected=field.value;};
      await click();
      assert.equal(field.hidden,false);
      assert.equal(toggle['aria-expanded'],'true');
      assert.equal(selected,body);
      await click();
      assert.equal(field.hidden,true);
      assert.equal(toggle['aria-expanded'],'false');
      assert.equal(field.value,'');
    }
    assert.equal(ui.requests.length,sent);
  }
});

test('a changed session or mismatched Council receipt never grants a submit action',async()=>{
  for (const cause of ['session','commitment','relayed']) {
    const ui = await withProposal();
    let finish;
    ui.replies.set('/signing/approve',new Promise(resolve=>{finish=resolve;}));
    const task = ui.click('[data-sign-proposal]');
    await new Promise(setImmediate);
    if (cause === 'session') ui.S.session.session_id = 'other';
    if (cause === 'commitment') ui.signed.transaction.commitment = 'changed';
    if (cause === 'relayed') ui.signed.relayed = true;
    finish(ui.signed);
    if (cause === 'session') await task;
    else await assert.rejects(task,/Cannot verify/);
    assert.deepEqual(ui.dialogs,['Review Council transaction']);
    assert.deepEqual(ui.calls.slice(3),['/signing/preview','/signing/approve']);
  }
});

test('Neo3Scan submission requires a ticket and a separate choice, failed delivery is never retried',async()=>{
  for (const [status,expected] of [
    ['submitted',/acknowledged/],['duplicate',/already exists/],['manual',/original proposal page/],
    ['rejected',/rejected/],['unknown',/uncertain/],['lost',/uncertain/],['wrong id',/uncertain/],
  ]) {
    const ui = await withProposal();
    ui.S.session.otp_for_all_changes = true;
    ui.replies.set(ui.receipt,new Map([['otp','next-step']]));
    ui.replies.set('Submit signature to Neo3Scan',null);
    const response = {request_id:42,status,message:'unfiltered site message'};
    ui.replies.set('/council',status==='lost' ? new Error('lost response') :
      status==='wrong id' ? {...response,request_id:100,status:'submitted'} : response);
    await ui.click('[data-sign-proposal]');
    await ui.click('[data-sign-proposal]');
    ui.page.tick();
    assert.deepEqual(ui.calls.slice(3),['/signing/preview','/signing/approve','/council']);
    assert.equal(ui.requests.at(-1).headers['x-neo-otp'],'next-step');
    assert.deepEqual({...ui.requests.at(-1).body},{action:'submit',ticket:'server-ticket'});
    assert.match(ui.forms[2],expected);
    assert.match(ui.forms[2],/data-copy="signature-1"/);
    assert.doesNotMatch(ui.forms[2],/unfiltered site message|lost response|server-ticket/);
    assert.equal(ui.forms[2].includes('acknowledged'),status==='submitted');
    assert.equal(ui.submits[2],'');
  }
  const ui = await withProposal();
  ui.signed.submission_ticket = null;
  await ui.click('[data-sign-proposal]');
  assert.equal(ui.submits[1],'');
  assert.match(ui.forms[1],/No ticket/);
  assert.equal(ui.requests.at(-1).path,'/signing/approve');
  ui.replies.set('/council',{...ui.detail,network_mode:'mainnet',signatures:[{}]});
  await ui.click('[data-check-proposal]');
  assert.deepEqual({...ui.requests.at(-1).body},{action:'detail',id:42});
  assert.match(ui.element('#council-detail').innerHTML,/Site-reported.*1 \/ 2/s);
  assert.ok(ui.requests.every(r=>r.body.action!=='submit'));
});

test('a signed Neo3Scan copy stays separate from progress fetched on demand',async()=>{
  const ui = await withProposal({network:'mainnet',signers_required:3,signatures:[{}]});
  for (const [tx,n] of [[ui.preview.transaction,1],[ui.signed.transaction,2]]) {
    Object.assign(tx,{threshold:3,signature_count:n,members:['pk-1','pk-2','pk-3','pk-4']});
  }
  ui.replies.set(ui.receipt,new Map());
  ui.replies.set('Submit signature to Neo3Scan',null);
  ui.replies.set('/council',{request_id:42,status:'submitted'});
  await ui.click('[data-sign-proposal]');
  ui.page.tick();
  ui.page.refresh();
  assert.equal(ui.requests.length,6);
  assert.match(ui.forms[2],/Local copy.*2 \/ 3/s);
  assert.match(ui.forms[2],/data-copy="partial-b64"/);
  assert.doesNotMatch(ui.forms[2],/Share the merged context/);
  const panel = () => ui.element('#council-detail').innerHTML;
  assert.match(panel(),/Neo3Scan · #42/);
  assert.match(panel(),/0xaaaa/);
  assert.match(panel(),/data-check-proposal/);
  assert.match(ui.element('#council-list').innerHTML,/Signed locally/);
  assert.doesNotMatch(panel(),/signature-1|partial-b64|server-ticket|data-sign-proposal/);
  const latest = {...ui.detail,status:'EXECUTED',signatures:[{},{},{}],params:{hash:'AAAA',network_magic:123}};
  ui.replies.set('/council',latest);
  await ui.click('[data-check-proposal]');
  assert.deepEqual({...ui.requests.at(-1).body},{action:'detail',id:42});
  assert.match(panel(),/Site-reported.*EXECUTED.*3 \/ 3/s);
  assert.match(panel(),/not proof of on-chain execution/);
  assert.doesNotMatch(panel(),/data-sign-proposal|data-inspect-proposal/);
  assert.doesNotMatch(ui.element('#council-list').innerHTML,/1 \/ 3/);
  for (const bad of [{id:43},{network:'testnet'},{params:{hash:'bbbb'}},{params:{hash:'aaaa',network_magic:42}},
    {signers_required:4},{signatures:null},{status:''},new Error('site unavailable')]) {
    ui.replies.set('/council',bad instanceof Error ? bad : {...latest,...bad});
    await ui.click('[data-check-proposal]');
    assert.doesNotMatch(panel(),/EXECUTED|3 \/ 3|site unavailable/);
    assert.match(panel(),/Could not confirm/);
  }
  assert.ok(ui.requests.slice(6).every(r=>r.path==='/council' && r.body.action==='detail'));
  assert.equal(ui.requests.filter(r=>r.body.action==='submit').length,1);
});

test('an uncertain delivery can be checked without resubmission, stale replies are discarded',async()=>{
  const ui = await withProposal({network:'mainnet'});
  ui.replies.set(ui.receipt,new Map());
  ui.replies.set('Submit signature to Neo3Scan',null);
  ui.replies.set('/council',new Error('lost response'));
  await ui.click('[data-sign-proposal]');
  assert.match(ui.forms[2],/uncertain/);
  const panel = () => ui.element('#council-detail').innerHTML;
  let finish;
  ui.replies.set('/council',new Promise(resolve=>{finish=resolve;}));
  const checking = ui.click('[data-check-proposal]');
  await ui.click('[data-check-proposal]');
  ui.S.overview.snapshot.network_magic = 456;
  finish({...ui.detail,status:'EXECUTED'});
  await checking;
  await ui.click('[data-check-proposal]');
  assert.doesNotMatch(panel(),/EXECUTED/);
  assert.deepEqual(ui.requests.slice(5).map(r=>r.body.action),['submit','detail']);
});

test('approval display timeout refers to the original hash and never resubmits', async () => {
  const ui = open('keys','en'), transaction = {asset:'NEO',amount:'1',hash:'example'};
  ui.S.session.signing_enabled = true;
  await ui.module.keys(ui.root,'transfer').refresh();
  ui.replies.set('/signing/preview',{transaction});
  ui.replies.set('Verify transfer details',new Map());
  let finish;
  ui.replies.set('/signing/approve',new Promise(resolve=>{finish=resolve;}));
  const form = {elements:{context:{value:'{}'}},isConnected:true,reset(){}};
  const pending = ui.event('submit','#transfer',form);
  await new Promise(setImmediate);
  ui.element('#modal').open = true;
  finish({transaction,relayed:false,context:{}});
  await new Promise(setImmediate);
  ui.timeout();
  await pending;
  assert.deepEqual(ui.calls,['/signing/preview','/signing/approve']);
  assert.match(ui.notices.at(-1),/Check the original transaction hash/);
});

test('an edited transaction draft invalidates an outstanding preview', async () => {
  const ui = open('keys');
  const page = ui.module.keys(ui.root,'transfer');
  await page.refresh();
  assert.doesNotMatch(ui.root.innerHTML,/id="transfer"/);
  ui.S.session.signing_enabled = true;
  page.signingChanged();
  assert.match(ui.root.innerHTML,/id="transfer"/);
  ui.replies.set('/signing/preview',{transaction:{asset:'NEO',amount:'1'}});
  const context = {value:'{"amount":1}'};
  const pending = ui.event('submit','#transfer',{elements:{context},isConnected:true});
  context.value = '{"amount":2}';
  await pending;
  assert.deepEqual(ui.dialogs,[]);
  assert.deepEqual(ui.calls,['/signing/preview']);
  await assert.rejects(ui.event('submit','#transfer',{elements:{context},isConnected:true}),/cancelled by test/);
  assert.deepEqual(ui.dialogs,['逐项核对转账']);
  assert.deepEqual(ui.calls,['/signing/preview','/signing/preview']);
});

test('editing a profile during preview cancels only the old review', async () => {
  const ui = open('config');
  ui.replies.set('/config',{configured:true,revision:'profile-1',
    tree:{mempool:{max_transactions:{type:'integer',editable:true,value:10}}}});
  ui.replies.set('/config/preview',{});
  await ui.module.config(ui.root).refresh();
  function edit(value) {
    const field = {value:String(value),valueAsNumber:value};
    Object.assign(ui.element('[name=value]'),field);
    Object.assign(ui.element('[data-id="0"] [name=value]'),field);
    ui.event('input','[data-id]',{dataset:{id:0},querySelector:ui.element,classList:{toggle(){}}});
  }
  edit(20);
  const pending = ui.event('submit','#editor',ui.root);
  edit(30);
  await pending;
  assert.deepEqual(ui.changes,[]);
  await ui.event('submit','#editor',ui.root);
  assert.equal(ui.changes.length,1);
  assert.equal(ui.changes[0].body.changes[0].value,30);
});

test('a policy save updates the active session even after navigation', async () => {
  const ui = open('access');
  const report = {...ui.S.session,persistent:true,policy:{allowed_ips:[],denied_ips:[],allow_signing:false}};
  ui.replies.set('/security/access',report);
  await ui.module.access(ui.root).refresh();
  const events = [];
  ui.window.dispatchEvent = event=>events.push([event.type,event.detail.signing]);
  ui.replies.set('/security/access',{...report,signing_enabled:true,otp_enabled:true});
  const pending = ui.event('submit','#policy',{elements:[{type:'checkbox',name:'allow_signing',checked:true}]});
  ui.root.isConnected = false;
  await pending;
  assert.equal(ui.S.session.signing_enabled,true);
  assert.equal(ui.S.session.otp_enabled,true);
  assert.deepEqual(events,[['sessionupdate',true]]);
});

for (const lang of ['zh','en']) {
  test(lang+' discloses removal of an unavailable signing grant when saving either access tab', async () => {
    for (const available of [true,false]) {
      for (const tab of ['policy','otp']) {
        const ui = open('access',lang);
        const policy = {allowed_ips:[],denied_ips:[],idle_minutes:15,lifetime_minutes:60,
          allow_signing:true,allow_model_analysis:false};
        const report = {...ui.S.session,persistent:true,otp_enabled:true,policy,
          signing_available:available,signing_enabled:available};
        ui.replies.set('/security/access',report);
        await ui.module.access(ui.root,tab).refresh();
        const warning = lang==='zh' ? '撤销已保存的手动签名许可' : 'revoke the saved manual signing permission';
        assert.equal(ui.root.innerHTML.includes(warning),!available);
        const elements = tab==='policy' ? [{type:'number',name:'idle_minutes',valueAsNumber:20}] :
          [{type:'checkbox',name:'allow_signing',checked:available},
            {type:'checkbox',name:'allow_model_analysis',checked:true}];
        await ui.event('submit','#policy',{elements});
        const [{body,options}] = ui.changes;
        assert.equal(body.policy.allow_signing,available);
        assert.equal(body.policy.idle_minutes,tab==='policy' ? 20 : 15);
        assert.equal(body.policy.allow_model_analysis,tab==='otp');
        assert.equal(options.confirm.includes(warning),!available);
        assert.equal(options.confirm.includes('allow_signing'),!available);
        assert.equal(policy.allow_signing,true);
      }
    }
  });
}

for (const lang of ['zh','en']) {
  test(lang+' keeps Agent restrictions separate from the Web bearer grant', async () => {
    const ui = open('access',lang);
    const policy = {allowed_ips:[],denied_ips:[],allow_bearer:true,agent_access:'read_only'};
    ui.replies.set('/security/access',{...ui.S.session,persistent:true,policy,
      agent_configured:true,agent_control_configured:true});
    await ui.module.access(ui.root,'otp').refresh();
    assert.match(ui.root.innerHTML,/name="agent_access"/);
    assert.match(ui.root.innerHTML,/value="read_only" selected/);
    assert.doesNotMatch(ui.root.innerHTML,/value="mfa_read_only"/);
    assert.ok(ui.root.innerHTML.includes(lang==='zh' ? '已配置控制令牌' : 'Control token configured'));
    await ui.event('submit','#policy',{elements:[{type:'select-one',name:'agent_access',value:'off'}]});
    const [{body,options}] = ui.changes;
    assert.equal(body.policy.agent_access,'off');
    assert.equal(body.policy.allow_bearer,true);
    assert.equal(policy.agent_access,'read_only');
    assert.ok(options.confirm.includes('agent_access'));
  });
  test(lang+' requires enrollment and a running Agent for a new monitoring grant', async () => {
    const ui = open('access',lang);
    const policy = {allowed_ips:[],denied_ips:[],allow_bearer:false,agent_access:'configured'};
    const report = {...ui.S.session,persistent:true,policy,otp_enabled:true,agent_configured:false};
    ui.replies.set('/security/access',report);
    const page = ui.module.access(ui.root,'otp');
    await page.refresh();
    assert.doesNotMatch(ui.root.innerHTML,/value="mfa_read_only"/);
    report.agent_configured = true;
    await page.refresh();
    assert.match(ui.root.innerHTML,/value="configured" selected/);
    assert.ok(ui.root.innerHTML.includes(lang==='zh' ? '授权只读监控' : 'Allow read-only monitoring'));
    assert.match(ui.root.innerHTML,/value="mfa_read_only">/);
    await ui.event('submit','#policy',{elements:[{type:'select-one',name:'agent_access',value:'mfa_read_only'}]});
    const [{body,options}] = ui.changes;
    assert.equal(body.policy.agent_access,'mfa_read_only');
    assert.equal(body.policy.allow_bearer,false);
    assert.ok(options.confirm.includes('mfa_read_only'));
    // Even after starting Web alone, the previous grant stays visible for revocation.
    report.agent_configured = false;
    policy.agent_access = 'mfa_read_only';
    await page.refresh();
    assert.match(ui.root.innerHTML,/value="mfa_read_only" selected/);
    assert.match(ui.root.innerHTML,/value="off">/);
  });
}

test('a late policy response cannot update a replacement session', async () => {
  const ui = open('access');
  ui.replies.set('/security/access',{...ui.S.session,persistent:true,signing_enabled:true,
    policy:{allowed_ips:[],denied_ips:[]}});
  const pending = ui.module.access(ui.root).refresh();
  ui.S.session = {session_id:'other',signing_enabled:false};
  await pending;
  assert.deepEqual(ui.S.session,{session_id:'other',signing_enabled:false});
});

test('a slow session list cannot replace new input on the policy tab', async () => {
  const ui = open('access');
  const report = {...ui.S.session,persistent:true,policy:{allowed_ips:[],denied_ips:[]}};
  ui.replies.set('/security/access',report);
  await ui.module.access(ui.root).refresh();
  let finish;
  ui.replies.set('/security/access',new Promise(resolve=>{finish=resolve;}));
  const pending = ui.tab('sessions');
  await ui.tab('policy');
  ui.event('input','#policy',{});
  ui.root.innerHTML = 'local draft';
  finish(report);
  await pending;
  assert.equal(ui.root.innerHTML,'local draft');
});

for (const lang of ['en','zh']) {
  test(lang+' NCSP checkpoint checks distinguish pinned roots, validator witnesses and contract-only proofs', async () => {
    const ui = open('config',lang), page = ui.module.roles(ui.root);
    const proof = {scope:'contract_state_only',mode:'shards',proven_rows:8193,verified_shards:2,rows_per_shard:8192,
      vkey:'0x'+'ab'.repeat(32),verifier_sha256:'cd'.repeat(32)};
    const check = {root_authority:'pinned_checkpoint',state_validator_witness:false,rpc_origins:2,
      matched_indexes:['application_logs'],proof};
    const source = {contract_state_rows:8193,assurance:check,
      indexes:{application_logs:{rows:7,sha256:'01'.repeat(32)}}};
    const history = {version:4,height:1250,ledger_from:1,full_state:false,source};
    ui.replies.set('/roles',{deployment:{role:'full',rpc:{}},editable:true,roles:[],snapshot_history:history});
    const heading = lang==='zh' ? /导入时的校验/ : /Checks at import/;
    await page.refresh();
    const html = ui.root.innerHTML;
    assert.match(html,heading);
    assert.match(html,lang==='zh' ? /固定检查点/ : /Pinned checkpoint/);
    assert.match(html,lang==='zh' ? /状态验证人见证.*未提供/ : /State validator witness.*Absent/);
    assert.match(html,lang==='zh' ? /RPC 来源数.*>2</ : /RPC origins.*>2</);
    assert.match(html,lang==='zh' ? /已比对索引.*应用日志/ : /Matched indexes.*Application logs/);
    assert.match(html,lang==='zh' ? /仅合约状态.*8,193 行.*2 个分片/ : /Contract state only.*8,193 rows.*2 shards/);
    assert.match(html,lang==='zh' ? /不证明.*交易回执/ : /does not prove.*receipts/i);
    for (const pin of [proof.vkey,proof.verifier_sha256]) assert.ok(html.includes('data-copy="'+pin+'"'));
    assert.doesNotMatch(html,/does not confirm a ZK proof|不代表已验证零知识证明/);

    Object.assign(check,{root_authority:'state_validator',state_validator_witness:true,rpc_origins:1,
      matched_indexes:[],proof:null});
    await page.refresh();
    assert.match(ui.root.innerHTML,lang==='zh' ? /状态验证人见证.*已提供/ : /State validator witness.*Present/);
    assert.match(ui.root.innerHTML,lang==='zh' ? /未记录合约状态证明/ : /No contract-state proof recorded/);
    assert.ok(!ui.root.innerHTML.includes(proof.vkey));
    const single = {mode:'single',scope:proof.scope,proven_rows:8192,vkey:proof.vkey,verifier_sha256:proof.verifier_sha256};
    source.contract_state_rows = single.proven_rows;
    check.proof = single;
    await page.refresh();
    assert.match(ui.root.innerHTML,lang==='zh' ? /单帧.*8,192 行/ : /Single frame.*8,192 rows/);
    for (const invalid of [null,{...check,state_validator_witness:false},{...check,matched_indexes:['state_reads']},
      {...check,root_authority:'pinned_checkpoint'},{...check,rpc_origins:true},{...check,extra:'unexpected'},
      {...check,proof},{...check,proof:{...single,scope:'execution'}},{...check,proof:{...single,vkey:'not-a-key'}},
      {...check,proof:{...single,extra:'unexpected'}},{...check,proof:{...single,verified_shards:1}},
      {...check,proof:{...proof,proven_rows:8192,rows_per_shard:4095}}]) {
      source.assurance = invalid;
      await page.refresh();
      assert.doesNotMatch(ui.root.innerHTML,heading);
      assert.ok(!ui.root.innerHTML.includes(proof.verifier_sha256));
    }
    assert.ok(ui.calls.every(path=>path==='/roles'));
  });

  test(lang+' NCSP source index rows and inspect values stay separate from mounted indexes', async () => {
    const ui = open('config',lang), page = ui.module.roles(ui.root);
    const source = {snapshot_id:'11'.repeat(32),package_sha256:'22'.repeat(32)};
    const history = {version:4,height:1250,ledger_from:1,full_state:false,source};
    ui.replies.set('/roles',{deployment:{role:'full',rpc:{}},editable:true,roles:[],snapshot_history:history});
    await page.refresh();
    assert.doesNotMatch(ui.root.innerHTML,/--expect-index/);

    const indexes = source.indexes = {
      application_logs:{rows:1501,sha256:'a1'.repeat(32)},
      tokens_tracker:{rows:2502,sha256:'b2'.repeat(32)},
      state_reads:{rows:1,sha256:'c3'.repeat(32)},
      unknown:{rows:4,sha256:'d4'.repeat(32)},
    };
    await page.refresh();
    const html = ui.root.innerHTML;
    assert.ok(html.includes('neo-node ncsp inspect --expect-index'));
    assert.match(html,lang==='zh' ? /原包索引.*本机/ : /Source package indexes.*local/i);
    assert.match(html,lang==='zh' ? /应用日志 · 1,501 行/ : /Application logs · 1,501 rows/);
    assert.match(html,lang==='zh' ? /代币索引 · 2,502 行/ : /Token tracker · 2,502 rows/);
    assert.match(html,lang==='zh' ? /状态读取记录 · 1 行/ : /State reads · 1 row</);
    assert.match(html,lang==='zh' ? /已核对的应用日志.*未包含/ : /Verified application logs.*Not included/);
    for (const name of ['application_logs','tokens_tracker','state_reads']) {
      assert.ok(html.includes('data-copy="'+name+'='+indexes[name].sha256+'"'));
    }
    assert.ok(!html.includes(indexes.unknown.sha256));

    source.indexes = {application_logs:null,state_reads:indexes.state_reads};
    await page.refresh();
    assert.match(ui.root.innerHTML,/data-copy="state_reads=/);
    assert.doesNotMatch(ui.root.innerHTML,/data-copy="(?:application_logs|tokens_tracker)=/);
    const digest = indexes.application_logs.sha256;
    for (const rows of [0,-1,1.5,true,'1',Number.MAX_SAFE_INTEGER+1]) {
      source.indexes = {application_logs:{rows,sha256:digest},
        tokens_tracker:{rows:1,sha256:digest.toUpperCase()},state_reads:{rows:2,sha256:digest.slice(1)}};
      await page.refresh();
      assert.doesNotMatch(ui.root.innerHTML,/--expect-index|data-copy="(?:application_logs|tokens_tracker|state_reads)=/);
    }
    assert.ok(ui.calls.every(path=>path==='/roles'));
  });

  test(lang+' role report separates NCSP import coverage from live indexes and enabled tracking', async () => {
    const ui = open('config',lang), page = ui.module.roles(ui.root);
    const report = {deployment:{role:'exchange',rpc:{},application_logs:true},editable:true,roles:[]};
    ui.replies.set('/roles',report);
    const heading = lang==='zh' ? /NCSP 导入时的历史范围/ : /History at NCSP import/;
    await page.refresh();
    assert.doesNotMatch(ui.root.innerHTML,heading);

    const history = report.snapshot_history = {version:3,height:1250,ledger_from:23,compact_through:1200,
      full_state:false,application_logs:{verified_from:1201,block_logs:null,transaction_logs:null},
      tokens_tracker:{nep17:true,nep11:false,transfers:true,retention_blocks:60,max_transfers_per_account:500,
        seed:{height:1200,holder_hints:1576,nep17_verified:125,nep11_verified:0}},
      state_reads:{persistent:true,retention_blocks:96}};
    await page.refresh();
    const html = ui.root.innerHTML;
    assert.match(html,heading);
    assert.match(html,/NEP-17.*NEP-11.*(?:已启用|Enabled).*(?:已关闭|Off)/);
    assert.match(html,lang==='zh' ? /余额核对高度.*1,200/ : /Balance check height.*1,200/);
    assert.match(html,/1,576/);
    assert.match(html,/125 \/ 0/);
    assert.match(html,lang==='zh' ? /读取记录保留块数.*96/ : /Read-set retention in blocks.*96/);
    assert.doesNotMatch(html,/SHA-256|NaN/);
    assert.match(html,lang==='zh' ? /精简历史截止.*1,200/ : /Compact history through.*1,200/);
    assert.match(html,/1,201 – 1,250/);
    assert.match(html,lang==='zh' ? /每账户上限.*500/ : /Limit per account.*500/);
    assert.match(html,lang==='zh' ? /不保证转账历史完整/ : /does not guarantee complete transfer history/);
    assert.match(html,lang==='zh' ? /当前可查询范围/ : /current query coverage/);
    assert.doesNotMatch(html,/Pending restart|等待重启/);

    history.application_logs.verified_from = null;
    history.tokens_tracker = null;
    history.state_reads = null;
    await page.refresh();
    assert.doesNotMatch(ui.root.innerHTML,/1,576|125 \/ 0|Read-set retention|读取记录保留块数/);
    assert.match(ui.root.innerHTML,lang==='zh' ? /未核实区间/ : /No verified range/);
    assert.doesNotMatch(ui.root.innerHTML,/1,201 – 1,250|每账户上限|Limit per account/);
    history.version = 4;
    history.compact_through = null;
    history.application_logs = {verified_from:1,block_logs:1251,transaction_logs:0};
    history.state_reads = {persistent:true,retention_blocks:null,
      coverage:{continuous_from:810,covered_blocks:1046,ranges:3}};
    history.source = {snapshot_id:'11'.repeat(32),package_sha256:'22'.repeat(32),
      operator_key_sha256:'ab'.repeat(32),contract_state_sha256:'cd'.repeat(32),contract_state_rows:10250,
      extra:'never-print-this'};
    history.state_root = '0x' + '34'.repeat(32);
    history.block_hash = '0x' + '56'.repeat(32);
    await page.refresh();
    assert.match(ui.root.innerHTML,/1 – 1,250/);
    assert.match(ui.root.innerHTML,/810 – 1,250/);
    assert.match(ui.root.innerHTML,/1,046 \/ 3/);
    assert.match(ui.root.innerHTML,lang==='zh' ? /较早的读取记录存在缺口/ : /Earlier read sets have gaps/);
    assert.match(ui.root.innerHTML,/1,251 \/ 0/);
    assert.doesNotMatch(ui.root.innerHTML,/精简历史截止|Compact history through/);
    for (const key of ['11','22','ab','cd','34','56']) assert.ok(ui.root.innerHTML.includes(key.repeat(32)));
    assert.match(ui.root.innerHTML,/10,250/);
    assert.doesNotMatch(ui.root.innerHTML,/never-print-this|undefined|NaN/);
    assert.match(ui.root.innerHTML,lang==='zh' ? /不代表已验证零知识证明/ : /does not confirm a ZK proof/);
    report.snapshot_history = null;
    await page.refresh();
    assert.doesNotMatch(ui.root.innerHTML,heading);
    assert.deepEqual(ui.calls,Array(5).fill('/roles'));
  });
}

test('pending service and wallet changes survive refresh with identical role summaries', async () => {
  const ui = open('config','en'), page = ui.module.roles(ui.root);
  const deployment = {role:'dev',rpc:{}};
  const service = {id:'p2p',config:{max_connections:64},startup_config:{max_connections:31}};
  const report = {deployment,next_boot:deployment,editable:true,roles:[service]};
  ui.replies.set('/roles',report);
  await page.refresh();
  assert.match(ui.root.innerHTML,/Pending restart/);
  assert.match(ui.root.innerHTML,/Maximum connections/);
  assert.match(ui.root.innerHTML,/This boot/);
  assert.match(ui.root.innerHTML,/Next boot/);
  assert.match(ui.root.innerHTML,/>31</);
  assert.match(ui.root.innerHTML,/>64</);
  service.startup_config = service.config;
  report.profile_changed = true;
  await page.refresh();
  assert.doesNotMatch(ui.root.innerHTML,/Pending restart/);
  assert.match(ui.root.innerHTML,/The profile file changed/);
  report.wallet_changed = true;
  await page.refresh();
  assert.match(ui.root.innerHTML,/Pending restart/);
  assert.match(ui.root.innerHTML,/Wallet binding/);
  report.wallet_changed = false;
  report.signer_changed = true;
  await page.refresh();
  assert.match(ui.root.innerHTML,/Pending restart/);
  assert.match(ui.root.innerHTML,/Local signing policy/);
});

test('pinned service fields stay read only and cannot be posted as defaults', async () => {
  const ui = open('config','en'), page = ui.module.roles(ui.root);
  const deployment = {role:'dev',rpc:{}};
  const service = {id:'p2p',config:{max_connections:64},overrides:['max_connections']};
  ui.replies.set('/roles',{deployment,next_boot:deployment,editable:true,roles:[service]});
  await page.refresh();
  assert.doesNotMatch(ui.root.innerHTML,/Pending restart/);
  const edit = () => ui.event('click','[data-edit-role]',{dataset:{editRole:'p2p'}});
  await assert.rejects(edit(),/cancelled by test/);
  assert.match(ui.forms[0],/Maximum connections/);
  assert.match(ui.forms[0],/Set at startup/);
  assert.doesNotMatch(ui.forms[0],/name="max_connections"/);
  const form = new FormData();
  form.set('listen_port','10333');
  form.set('max_connections','33');
  ui.replies.set(ui.dialogs[0],form);
  await edit();
  assert.equal(ui.changes.length,1);
  assert.equal(ui.changes[0].body.listen_port,10333);
  assert.equal(ui.changes[0].body.max_connections,undefined);
});

for (const lang of ['en','zh']) {
  test(lang+' consensus recovery distinguishes connectivity, block progress and worker failures without actions',async()=>{
    const ui = open('config',lang), page = ui.module.roles(ui.root);
    Object.assign(ui.S.overview,{snapshot:{block_height:14},freshUntil:20000});
    const report = {deployment:{role:'consensus',rpc:{}},roles:[],
      live:{state:'waiting_for_round',ready:false,observed_height:14,signing_height:null}};
    ui.replies.set('/roles',report);
    const heading = lang==='zh' ? /共识恢复/ : /Consensus recovery/;
    const show = async () => {
      await page.tick();
      return ui.element('#role-state').innerHTML;
    };
    assert.doesNotMatch(await show(),heading);
    const recovery = report.consensus_recovery = {enabled:false,state:'starting',height:null,
      heartbeat_age_ms:null,height_age_ms:null,restarts:2,recovery_requests:3,peer_retries:4,
      last_action:null,retry_in_ms:null,diagnostic:'private-error'};
    const first = await show();
    assert.match(first,heading);
    assert.match(first,lang==='zh' ? /仅监控/ : /Monitor only/);
    assert.match(first,lang==='zh' ? /重启次数不能证明/ : /Restarts do not prove/);
    Object.assign(recovery,{enabled:true,height:14,heartbeat_age_ms:100,height_age_ms:7000});
    for(const [state,action,zh,en] of [
      ['disconnected','retry_peers',/对等连接中断/,/Peers disconnected/],
      ['stalled','request_recovery',/高度停滞/,/Height stalled/],
      ['unresponsive','stop_unresponsive',/共识任务无响应/,/Consensus worker unresponsive/],
      ['backoff','restart_actor',/等待重试/,/Waiting to retry/],
      ['restarting','restart_actor',/重启中/,/Restarting/],
      ['exhausted',null,/重试已耗尽/,/Retries exhausted/],
      ['stopped',null,/已停止/,/Stopped/],
    ]) {
      Object.assign(recovery,{state,last_action:action,retry_in_ms:state==='backoff'?800:null,
        heartbeat_age_ms:state==='unresponsive'?6000:100});
      const html=await show();
      assert.match(html,lang==='zh'?zh:en);
      assert.match(html,/H14/);
      if (state==='backoff') assert.match(html,/800 ms/);
      assert.doesNotMatch(html,/private-error|<button/);
    }
    assert.deepEqual([...new Set(ui.calls)],['/roles']);
    assert.deepEqual(ui.changes,[]);
    assert.deepEqual(ui.dialogs,[]);
  });
}

test('consensus recovery and votes expire independently without replacing the service editor',async()=>{
  const ui = open('config','en'), page = ui.module.roles(ui.root);
  Object.assign(ui.S.overview,{snapshot:{block_height:14},freshUntil:20000});
  const recovery = {enabled:true,state:'healthy',height:14,heartbeat_age_ms:4800,
    height_age_ms:4900,restarts:0,recovery_requests:0,peer_retries:0,last_action:null,retry_in_ms:null};
  const report = {deployment:{role:'consensus',rpc:{}},roles:[],consensus_recovery:recovery,
    live:{state:'validating',ready:true,observed_height:14,signing_height:15},
    consensus:{...waitingRound,sample_age_ms:4500}};
  ui.replies.set('/roles',report);
  const state = ui.element('#role-state'), pending=page.tick();
  ui.advance(200);
  await pending;
  assert.match(state.innerHTML,/Heartbeat current/);
  ui.root.innerHTML = 'unsaved changes';
  ui.timeout(1);
  assert.doesNotMatch(state.innerHTML,/Consensus recovery/);
  assert.match(state.innerHTML,/Local consensus progress/);
  ui.timeout(300);
  assert.doesNotMatch(state.innerHTML,/Local consensus progress/);
  assert.equal(ui.root.innerHTML,'unsaved changes');
  recovery.heartbeat_age_ms=0;
  await page.tick();
  ui.timeout(501);
  assert.match(state.innerHTML,/Heartbeat current/);
  assert.doesNotMatch(state.innerHTML,/Local consensus progress/);
  page.expire();
  assert.doesNotMatch(state.innerHTML,/Consensus recovery/);
  assert.equal(ui.pendingTimer(),undefined);
  for (const invalid of [{state:'private-error'},{heartbeat_age_ms:null},{restarts:true},{height:-1}]) {
    report.consensus_recovery={...recovery,...invalid};
    await page.tick();
    assert.doesNotMatch(state.innerHTML,/Consensus recovery|private-error/);
  }
});

test('a stale or unavailable role sample stops reporting an active signing height', async () => {
  const ui = open('config','en'), page = ui.module.roles(ui.root);
  const service = {dataset:{running:'consensus'}};
  ui.root.querySelectorAll = name => name==='[data-running]' ? [service] : [];
  const report = {deployment:{role:'consensus',rpc:{}},live:{state:'validating',ready:true,signing_height:43},
    consensus:{...waitingRound,height:43},
    roles:[{id:'consensus',running:true,config:{dbft:{present:true,enabled:true}}}]};
  ui.replies.set('/roles',report);
  await page.refresh();
  const status = ui.element('#role-state');
  await page.tick();
  assert.match(status.innerHTML,/Validating/);
  assert.match(status.innerHTML,/Local consensus progress/);
  assert.match(status.innerHTML,/4 \/ 5/);
  report.consensus.height++;
  await page.tick();
  assert.doesNotMatch(status.innerHTML,/Local consensus progress/);
  report.consensus.height--;
  assert.match(service.innerHTML,/Running/);
  ui.replies.set('/roles',{error:'Unavailable'});
  await assert.rejects(page.tick(),/Unavailable/);
  assert.doesNotMatch(status.innerHTML,/Validating|>43<|Local consensus progress|4 \/ 5/);
  assert.doesNotMatch(service.innerHTML,/Running/);
  ui.replies.set('/roles',report);
  await page.tick();
  assert.match(status.innerHTML,/Validating/);
  page.expire();
  assert.doesNotMatch(status.innerHTML,/Validating|>43</);
  ui.S.overview.freshUntil = 10;
  await page.tick();
  assert.doesNotMatch(status.innerHTML,/Validating|>43</);
  ui.S.overview.freshUntil = 11;
  await page.tick();
  assert.match(status.innerHTML,/Validating/);
});

for (const [lang,revision] of [['zh','changed'],['en',null]]) {
  test(lang+' watches a filtered transaction across pages and rejects stale polls', async () => {
    const ui = open('pool',lang), panel = ui.element('#inspection');
    // Replacing the drawer creates new controls. Updating its warning alone
    // should preserve the same input node, including its unsaved reason.
    let generation = 0, markup;
    Object.defineProperty(panel,'innerHTML',{set(value){markup=value; generation++;}});
    panel.querySelector = selector => ui.element(generation+selector);
    const field = panel.querySelector;
    const hash = '0x'+'a'.repeat(64), detail = '/mempool/transaction/'+hash;
    const tx = {hash,flags:[],attributes:[],signers:[],signals:{},status:'verified',verified:true};
    const list = {items:[],counts:{total:30},limit:15,filtered:30,offset:0};
    const watch = (offset,active=true) => '/mempool?status=all&q=abc&offset='+offset+'&limit=15'+(active?'&watch='+hash:'');
    const select = () => ui.event('click','[data-tx]',{dataset:{tx:hash}});
    const page = ui.module.pool(ui.root);
    ui.replies.set(detail,{...tx,review_revision:'initial'});
    await select();
    assert.match(markup,/name="reason"/);
    const reason = field('[name=reason]');
    reason.value = 'manual review';
    ui.element('input').value = 'abc';
    ui.replies.set(watch(0),{...list,watched_revision:'initial'});
    await ui.event('submit','#query',ui.root);
    assert.equal(field('[name=reason]'),reason);
    assert.ok(!field('#review fieldset').disabled);
    ui.replies.set(watch(15),{...list,offset:15,watched_revision:revision});
    await ui.event('click','[data-index]',{dataset:{index:1}});
    assert.equal(field('[name=reason]').value,'manual review');
    assert.equal(field('#review fieldset').disabled,true);
    assert.equal(field('#analysis').disabled,true);
    assert.match(field('#review-update').innerHTML,/data-reread/);
    ui.replies.set(watch(15,false),{...list,offset:15});
    await page.tick();
    assert.equal(field('#review fieldset').disabled,true);
    assert.equal(field('[name=reason]').value,'manual review');
    ui.replies.set(detail,{...tx,review_revision:'fresh'});
    await ui.event('click','[data-reread]');
    assert.match(markup,/name="reason"/);
    assert.equal(field('[name=reason]').value,'');
    assert.ok(!field('#review fieldset').disabled);
    let finish, finishDetail;
    ui.replies.set(watch(15),new Promise(resolve=>{finish=resolve;}));
    const previous = page.tick();
    ui.replies.set(detail,new Promise(resolve=>{finishDetail=resolve;}));
    const loading = select();
    ui.event('click','[data-dismiss]');
    ui.replies.set(detail,{...tx,review_revision:'new'});
    await select();
    field('[name=reason]').value = 'second review';
    finish({...list,offset:15,watched_revision:null});
    finishDetail({...tx,review_revision:'older'});
    await Promise.all([previous,loading]);
    assert.equal(field('[name=reason]').value,'second review');
    assert.ok(!field('#review fieldset').disabled);
    assert.ok(!field('#analysis').disabled);
  });
}

test('diagnosis separates the validator verdict from local sync evidence',async()=>{
  for (const lang of ['zh','en']) {
    const ui = open('assistant',lang);
    ui.S.overview.capabilities.diagnostics = true;
    ui.S.overview.snapshot = {peer_count:1};
    ui.replies.set('/history?hours=1',{samples:[]});
    ui.replies.set('/ai-agent',{status:{enabled:true}});
    await ui.module.assistant(ui.root).refresh();
    const report = async (detection,sync) => {
      ui.replies.set('/ai-agent/diagnose',{detection,sync});
      await ui.event('click','#diagnose');
      return ui.element('#diagnosis').innerHTML.split('<details>')[0];
    };
    const exchange = await report({status:'unknown',reason:'missing_validator_set'},
      {peer_gap_blocks:0,reason:'at_or_above_peer_tip',next_check:'observe_next_block'});
    assert.match(exchange,/missing_validator_set/);
    assert.match(exchange,/at_or_above_peer_tip/);
    assert.match(exchange,/<dd>0<\/dd>/);
    const stalled = await report({status:'stalled',level:'level2'},
      {peer_gap_blocks:17,reason:'no_progress_behind_peers',no_progress_ms:91000});
    assert.match(stalled,/level2/);
    assert.match(stalled,/<dd>17<\/dd>/);
    assert.match(stalled,/no_progress_behind_peers/);
    assert.doesNotMatch(stalled,/missing_validator_set/);
  }
});

test('exchange and consensus operators review complete local Council entries without a signing grant',async()=>{
  for (const role of ['exchange','consensus']) {
    const ui=open('pool','en'), hash='0x'+'a'.repeat(64);
    Object.assign(ui.S.overview,{role,snapshot:{network_magic:'0x0000007b'}});
    Object.assign(ui.S.overview.capabilities,{transaction_advisor:true,sign:false});
    ui.S.session.model_analysis_enabled=true;
    const entry={hash,flags:[],attributes:[],signers:[],signals:{},status:'verified',
      verified:true,council_candidate:true,review_revision:'r1'};
    const tx={...governance().preview.transaction,hash,source:'mempool',signature_count:2,
      verified_signers:['pk-1','pk-2'],review_revision:'r1',max_fees:null};
    delete tx.public_key;
    delete tx.signer_address;
    ui.module.pool(ui.root);
    const show=async extra=>{
      ui.replies.set('/mempool/transaction/'+hash,{...entry,...extra});
      await ui.event('click','[data-tx]',{dataset:{tx:hash}});
      return ui.element('#inspection').innerHTML;
    };
    const inspect=()=>ui.event('click','#inspect-council');
    for (const block of [{hold:{}},{quarantine:{}},{flags:['expired']},{status:'unverified'},
        {council_candidate:false},{review_revision:''}]) {
      assert.doesNotMatch(await show(block),/id="inspect-council"/);
      await inspect();
    }
    assert.ok(ui.calls.every(path=>path.startsWith('/mempool/transaction/')));
    ui.S.overview.capabilities.vm_simulation=false;
    const disabled=await show({});
    assert.doesNotMatch(disabled,/id="inspect-council"/);
    assert.match(disabled,/max_gas_invoke/);
    assert.match(disabled,/id="simulate" disabled/);
    await inspect();
    await ui.event('click','#simulate');
    assert.ok(ui.calls.every(path=>path.startsWith('/mempool/transaction/')));
    ui.S.overview.capabilities.vm_simulation=true;
    assert.match(await show({}),/id="inspect-council"/);
    assert.doesNotMatch(ui.element('#inspection').innerHTML,/#tx\//);
    ui.S.overview.explorer_port=49341;
    assert.ok((await show({})).includes('#tx/123/'+hash));
    const path='/council/inspect-pending';
    const preview={read_only:true,transaction:tx,review_id:'review'};
    for (const patch of [{source:'manual'},{hash:'other'},{network_magic:456},{review_revision:'r2'},{signature_count:1}]) {
      ui.replies.set(path,{...preview,transaction:{...tx,...patch}});
      await assert.rejects(inspect,/Cannot verify/);
    }
    ui.replies.set(path,{...preview,challenge:'never'});
    await assert.rejects(inspect,/Cannot verify/);
    assert.equal(ui.dialogs.length,0);
    let finish;
    ui.replies.set(path,preview);
    ui.replies.set('Inspect only',new Promise(resolve=>{finish=resolve;}));
    const pending=inspect();
    await new Promise(resolve=>setImmediate(resolve));
    assert.equal(ui.requests.at(-1).path,path);
    assert.deepEqual({...ui.requests.at(-1).body},{hash,review_revision:'r1'});
    assert.match(ui.forms[0],/Local mempool/);
    assert.doesNotMatch(ui.forms[0],/wallet_password|name="otp"|Sign only|Still needed|Coordinate with remaining/);
    assert.equal(ui.submits[0],'');
    const panel=ui.element('#council-findings'), button=ui.element('#council-advise');
    panel.isConnected=button.isConnected=true;
    const advise=async second=>{
      ui.replies.set('/council/advise',{hash,block_height:tx.block_height,block_hash:tx.block_hash,
        network_magic:tx.network_magic,advisory_only:true,advice:{checks:['fee_schedule',second]}});
      await ui.event('click','#council-advise',button);
    };
    await advise('cosigners');
    assert.doesNotMatch(panel.innerHTML,/AI review priorities/);
    await advise('fees');
    assert.match(panel.innerHTML,/AI review priorities/);
    assert.deepEqual({...ui.requests.at(-1).body},{review_id:'review'});
    await show({review_revision:'r3'});
    assert.equal(button.disabled,true);
    assert.doesNotMatch(panel.innerHTML,/AI review priorities/);
    assert.match(panel.innerHTML,/transaction changed/i);
    const before=ui.requests.length;
    await advise('expiry');
    assert.equal(ui.requests.length,before);
    finish(null);
    await pending;
    assert.ok(ui.calls.every(path=>!path.startsWith('/signing') && path!=='/council'));
  }
});

test('a typed local simulation timeout is inconclusive even when capped',async()=>{
  for (const lang of ['zh','en']) {
    const ui = open('pool',lang);
    const hash = '0x'+'b'.repeat(64);
    ui.replies.set('/mempool/transaction/'+hash,
      {hash,flags:[],attributes:[],signers:[],signals:{},status:'verified',verified:true,review_revision:'a'});
    ui.module.pool(ui.root);
    await ui.event('click','[data-tx]',{dataset:{tx:hash}});
    const run = async simulation => {
      ui.replies.set('/mempool/simulate',{hash,read_only:true,timeout_ms:200,simulation});
      await ui.event('click','#simulate');
      return ui.element('#trial').innerHTML;
    };
    const warning = lang === 'zh' ? /不要据此拒绝交易/ : /Do not reject the transaction/;
    for (const rpc_gas_capped of [false,true]) {
      const result = await run({vmstate:'FAULT',timed_out:true,rpc_gas_capped});
      assert.match(result,warning);
      assert.doesNotMatch(result,/FAULT|badge err/);
    }
    for (const timed_out of [false,undefined]) {
      const fault = await run({vmstate:'FAULT',timed_out,exception:'execution timeout'});
      assert.match(fault,/badge err.*FAULT/);
      assert.doesNotMatch(fault,warning);
    }
    assert.match(await run({vmstate:'HALT',timed_out:false}),/badge ok.*HALT/);
  }
});

test('exact hash lookup expires its displayed result with the watched entry and never auto-queries the ledger',async()=>{
  const ui=open('pool','en');
  const hash='0x'+'fe'.repeat(32);
  ui.S.overview.snapshot={network_magic:123};
  const page=ui.module.pool(ui.root);
  ui.element('input').value=hash;
  const query='/mempool?status=all&q='+hash+'&offset=0&limit=15&watch='+hash;
  const pageFor=revision=>ui.replies.set(query,{
    items:[],counts:{total:1},limit:15,filtered:0,offset:0,watched_revision:revision,
  });
  pageFor('verified');
  await ui.event('submit','#query',ui.root);
  const box=ui.element('#queue-outcome');
  assert.match(box.innerHTML,/data-outcome/);
  for (const revision of ['held','restored',null]) {
    box.innerHTML='previous result';
    await page.tick();
    assert.equal(box.innerHTML,'previous result');
    pageFor(revision);
    await page.tick();
    assert.match(box.innerHTML,/data-outcome/);
    assert.doesNotMatch(box.innerHTML,/previous result/);
  }
  assert.ok(ui.calls.every(path=>path===query));
});

for (const lang of ['zh','en']) {
  test(lang+' process witness load follows the pool sample independently of local isolations',async()=>{
    const ui=open('pool',lang), page=ui.module.pool(ui.root);
    const sample=async witness_workers=>{
      ui.replies.set('/mempool?status=all&q=&offset=0&limit=15',
        {items:[],counts:{total:0,witness_bans:1},filtered:0,limit:15,offset:0,witness_workers});
      await page.tick();
      return ui.element('#pool-info').textContent;
    };
    const idle={capacity:4,in_flight:0,overdue:0,oldest_overdue_ms:0,deferred_total:15};
    const busy=await sample({...idle,in_flight:3,overdue:2,oldest_overdue_ms:27});
    assert.match(busy,lang==='zh'?/本进程见证线程占用 3 \/ 4/:/Process witness workers in use 3 \/ 4/);
    assert.match(busy,lang==='zh'?/超期未完成 2（最长 27 ms）/:/Overdue 2 \(longest delay 27 ms\)/);
    assert.match(ui.element('#filters').innerHTML,lang==='zh'?/见证超时 1/:/Witness timeouts 1/);
    assert.match(await sample({...idle,in_flight:4,overdue:1}),/<1 ms/);
    const recovered=await sample(idle);
    assert.match(recovered,/0 \/ 4/);
    assert.match(recovered,lang==='zh'?/累计暂缓验证 15 次/:/Checks deferred since start 15/);
    assert.doesNotMatch(recovered,/27 ms|超期未完成|Overdue/);
    const empty=await sample({...idle,capacity:0,deferred_total:0});
    assert.match(empty,lang==='zh'?/本进程暂无见证线程/:/No witness workers in this process/);
    assert.doesNotMatch(empty,/0 \/ 0|暂缓验证|Checks deferred/);
    for (const absent of [undefined,{...idle,overdue:1},{...idle,in_flight:5},{...idle,capacity:false}]) {
      assert.doesNotMatch(await sample(absent),/见证线程|witness workers|暂缓验证|Checks deferred/);
    }
  });

  test(lang+' simulation workers have an independent summary only after use',async()=>{
    const ui=open('pool',lang), page=ui.module.pool(ui.root);
    const idle={capacity:0,in_flight:0,overdue:0,oldest_overdue_ms:0,deferred_total:0};
    const witness_workers={...idle,capacity:4,in_flight:1,deferred_total:3};
    const trial=ui.element('#trial-info');
    const sample=async trial_workers=>{
      ui.replies.set('/mempool?status=all&q=&offset=0&limit=15',
        {items:[],counts:{total:0},filtered:0,limit:15,offset:0,witness_workers,trial_workers});
      await page.tick();
      const summary=ui.element('#pool-info').textContent;
      assert.match(summary,lang==='zh'?/本进程见证线程占用 1 \/ 4/:/Process witness workers in use 1 \/ 4/);
      assert.doesNotMatch(summary,/37 ms|应用模拟|simulation workers/);
    };
    await sample({...idle,capacity:2,in_flight:2,overdue:1,oldest_overdue_ms:37,deferred_total:9});
    assert.equal(trial.hidden,false);
    assert.match(trial.textContent,lang==='zh'?/应用模拟线程占用 2 \/ 2/:/simulation workers in use 2 \/ 2/);
    assert.match(trial.textContent,/37 ms/);
    assert.match(trial.textContent,lang==='zh'?/累计暂缓模拟 9 次/:/Simulations deferred since start 9/);
    await sample({...idle,capacity:2});
    assert.match(trial.textContent,/0 \/ 2/);
    assert.doesNotMatch(trial.textContent,/37 ms|暂缓|deferred/);
    await sample({...idle,deferred_total:1});
    assert.equal(trial.hidden,false);
    assert.match(trial.textContent,lang==='zh'?/暂无应用模拟线程/:/No simulation workers/);
    for (const absent of [idle,undefined,{...idle,in_flight:1}]) {
      await sample(absent);
      assert.equal(trial.hidden,true);
      assert.equal(trial.textContent,'');
    }
  });

  test(lang+' slow block VM activity is a read-only observation distinct from queue actions',async()=>{
    const ui=open('pool',lang), page=ui.module.pool(ui.root);
    const url='/mempool?status=all&q=&offset=0&limit=15', box=ui.element('#block-vm-info');
    const id='0x'+'ab'.repeat(32);
    const active={tracked:3,oldest_ms:30000,oldest_block:42001,oldest_txid:id,slow_total:7,untracked_total:2};
    assert.match(ui.root.innerHTML,/id="block-vm-info"[^>]*hidden/);
    const sample=async block_vm_activity=>{
      ui.replies.set(url,{items:[],counts:{total:0,witness_bans:1},filtered:0,limit:15,offset:0,block_vm_activity});
      await page.tick();
    };
    await sample(active);
    assert.equal(box.hidden,false);
    assert.ok(box.innerHTML.includes(id));
    assert.match(box.innerHTML,lang==='zh'?/区块应用 VM.*42,001.*30 秒/:/Block application VM.*42,001.*30 s/);
    assert.match(box.innerHTML,lang==='zh'?/观测中 3.*已结束.*7.*容量不足.*2/:/Tracking 3.*[Cc]ompleted.*7.*capacity.*2/);
    assert.match(box.innerHTML,lang==='zh'?/推测.*重算.*重放/:/speculative.*recomputed.*replayed/);
    assert.match(box.innerHTML,lang==='zh'?/预检.*见证验证.*模拟.*原生调用.*隔离/:/preflight.*witness checks.*simulations.*native calls.*isolation/);
    assert.match(box.innerHTML,lang==='zh'?/确认或拒绝.*跳过区块.*拉黑.*重签.*重启/:/confirmation or rejection.*skip a block.*blacklist.*sign again.*restart/);
    assert.doesNotMatch(box.innerHTML,/<button|<a\b|data-(?:outcome|tx|copy|ban)/i);
    assert.doesNotMatch(ui.element('#pool-info').textContent,/42,001/);
    assert.match(ui.element('#filters').innerHTML,lang==='zh'?/见证超时 1/:/Witness timeouts 1/);
    for (const sampleValue of [
      undefined,null,{...active,oldest_ms:29999},{...active,tracked:0},
      {...active,oldest_block:null},{...active,oldest_block:0x100000000},{...active,oldest_txid:null},
      {...active,oldest_txid:'0x'+id.slice(2).toUpperCase()},{...active,oldest_txid:id.slice(1)},
      {...active,untracked_total:true},{...active,slow_total:-1},{...active,oldest_ms:'30000'},
      {tracked:0,oldest_ms:0,oldest_block:null,oldest_txid:null,slow_total:7,untracked_total:2},
    ]) {
      await sample(active);
      await sample(sampleValue);
      assert.equal(box.hidden,true);
      assert.equal(box.innerHTML,'');
    }
    await sample({...active,oldest_block:0,untracked_total:0,slow_total:0});
    assert.equal(box.hidden,false);
    assert.doesNotMatch(box.innerHTML,/已结束|容量不足|[Cc]ompleted|capacity/);
    assert.ok(ui.calls.every(path=>path===url));
    assert.deepEqual(ui.changes,[]);
  });

  test(lang+' block VM observation expires and cannot resurface from a failed or older read',async()=>{
    const ui=open('pool',lang), page=ui.module.pool(ui.root);
    const url='/mempool?status=all&q=&offset=0&limit=15', box=ui.element('#block-vm-info');
    const data={items:[],counts:{total:0},filtered:0,limit:15,offset:0,block_vm_activity:{
      tracked:1,oldest_ms:42001,oldest_block:1,oldest_txid:'0x'+'a'.repeat(64),slow_total:0,untracked_total:0}};
    const active=async()=>{
      ui.replies.set(url,data);
      await page.tick();
      assert.equal(box.hidden,false);
    };
    await active();
    ui.timeout(10000);
    assert.equal(box.innerHTML,'');
    await active();
    ui.replies.set(url,new Error('list unavailable'));
    await assert.rejects(page.tick(),/list unavailable/);
    assert.equal(box.hidden,true);
    assert.equal(box.innerHTML,'');
    await active();
    let finish;
    const pending=()=>{ ui.replies.set(url,new Promise(resolve=>{finish=resolve;})); return page.tick(); };
    const expired=pending();
    page.expire();
    finish(data);
    await expired;
    assert.equal(box.innerHTML,'');
    const late=pending();
    ui.advance(10000);
    finish(data);
    await late;
    assert.equal(box.innerHTML,'');
    const older=pending();
    ui.replies.set(url,{...data,block_vm_activity:null});
    await page.tick();
    finish(data);
    await older;
    assert.equal(box.hidden,true);
    assert.equal(box.innerHTML,'');
    await active();
  });

  test(lang+' witness timeouts stay separate from the pool and release only the selected record',async()=>{
    const ui=open('pool',lang), page=ui.module.pool(ui.root);
    const id='18446744073709551611', hash='0x'+'b'.repeat(64), digest='c'.repeat(64);
    const ban={id,tx_hash:hash,witness_digest:digest,stage:'proposal',hits:3,
      created_at_ms:100000,expires_at_ms:200000};
    const url='/mempool?status=witness_bans&q=&offset=0&limit=15';
    const list={items:[ban],counts:{total:0,quarantined:0,held:0,witness_bans:2},
      limit:15,offset:0,filtered:2,sampled_at_ms:120000,attention:0};
    ui.replies.set(url,list);
    await ui.tab('witness_bans');
    assert.match(ui.element('#filters').innerHTML,lang==='zh'?/见证超时 2/:/Witness timeouts 2/);
    assert.match(ui.element('#page-status').innerHTML,/>0</);
    const area=ui.element('#queue-items');
    assert.ok(area.innerHTML.includes('data-ban="'+id+'"'));
    assert.doesNotMatch(area.innerHTML,/data-tx=/);
    assert.match(area.innerHTML,lang==='zh'?/提案验证/:/Block proposal/);
    await ui.event('click','[data-ban]',{dataset:{ban:id}});
    const panel=ui.element('#inspection');
    assert.ok(panel.innerHTML.includes(hash) && panel.innerHTML.includes(digest));
    assert.match(panel.innerHTML,lang==='zh'?/不代表恶意/:/does not establish malicious intent/);
    assert.doesNotMatch(panel.innerHTML,/id="(?:simulate|advise|inspect-council)"|value="(?:hold|recheck|release)"/);
    const form={elements:{reason:{value:'reviewed locally'}}};
    await ui.event('submit','#review',form,{});
    assert.equal(ui.changes.length,0);
    ui.replies.set('/mempool/review',{outcome:'witness_ban_released',hash,id,local_only:true});
    ui.replies.set(url,{...list,items:[],filtered:0});
    await ui.event('submit','#review',form,{submitter:{value:'release_witness_ban'}});
    assert.equal(ui.changes.length,1);
    const change=ui.changes[0];
    assert.equal(change.path,'/mempool/review');
    assert.deepEqual(JSON.parse(JSON.stringify(change.body)),{hash,reason:'reviewed locally',
      decision:{action:'release_witness_ban',id}});
    assert.equal(change.options.sensitive,true);
    assert.ok(change.options.confirm.includes(hash) && change.options.confirm.includes(digest));
    assert.match(change.options.confirm,lang==='zh'?/不会重新入池/:/will not resubmit/);
    assert.equal(panel.hidden,true);
    assert.deepEqual(ui.calls,[url,url]);
  });
}

async function witnessExtension(lang='en') {
  const ui=open('pool',lang), page=ui.module.pool(ui.root);
  const ban={id:'18446744073709551611',tx_hash:'0x'+'d'.repeat(64),witness_digest:'e'.repeat(64),
    stage:'reverification',hits:3,created_at_ms:1000,expires_at_ms:61000};
  const url='/mempool?status=witness_bans&q=&offset=0&limit=15';
  const list={counts:{total:0,witness_bans:1},items:[ban],offset:0,filtered:1,limit:15,sampled_at_ms:2000};
  const record={...ban,id:'18446744073709551612',expires_at_ms:905000,hits:4};
  const result={action:'extend_witness_ban',outcome:'witness_ban_extended',local_only:true,
    id:ban.id,hash:ban.tx_hash,record};
  const choose=id=>ui.event('click','[data-ban]',{dataset:{ban:id}});
  const submit=(value=' reviewed locally ')=>ui.event('submit','#review',{elements:{reason:{value}}},
    {submitter:{value:'extend_witness_ban'}});
  ui.replies.set(url,list);
  await ui.tab('witness_bans');
  await choose(ban.id);
  return {ui,page,ban,url,list,result,choose,submit,panel:ui.element('#inspection')};
}

for (const lang of ['zh','en']) {
  test(lang+' witness extension confirms one signed version for 15 local minutes only once',async()=>{
    const {ui,ban,url,list,result,choose,submit,panel}=await witnessExtension(lang);
    const label=lang==='zh'?/延长本机隔离至 15 分钟/:/Extend local isolation to 15 minutes/;
    assert.match(panel.innerHTML,/value="extend_witness_ban"/);
    assert.match(panel.innerHTML,label);
    await assert.rejects(submit('  '),/256/);
    assert.equal(ui.changes.length,0);
    ui.replies.set('/mempool/review',result);
    ui.replies.set(url,{...list,items:[result.record],sampled_at_ms:5000});
    await submit();
    assert.equal(ui.changes.length,1);
    const {path,body,options}=ui.changes[0];
    assert.equal(path,'/mempool/review');
    assert.deepEqual(JSON.parse(JSON.stringify(body)),{hash:ban.tx_hash,reason:'reviewed locally',
      decision:{action:'extend_witness_ban',id:ban.id,seconds:900}});
    assert.equal(options.sensitive,true);
    assert.equal(options.danger,true);
    assert.match(options.label,label);
    for (const text of [ban.tx_hash,ban.witness_digest,ban.id,'reviewed locally']) {
      assert.ok(options.confirm.includes(text));
    }
    assert.match(options.confirm,lang==='zh'?/重启即清/:/restart clears/i);
    assert.match(options.confirm,lang==='zh'?/不代表交易无效/:/does not mean the transaction is invalid/);
    assert.equal(panel.hidden,true);
    assert.deepEqual(ui.calls,[url,url]);
    assert.match(ui.notices[0],/15/);
    await choose(result.record.id);
    assert.match(panel.innerHTML,lang==='zh'?/已人工延长/:/Manually extended/);
    assert.match(panel.innerHTML,/value="release_witness_ban"/);
    assert.doesNotMatch(panel.innerHTML,/value="extend_witness_ban"/);
    await submit();
    assert.equal(ui.changes.length,1);
  });
}

for (const lang of ['zh','en']) {
  test(lang+' witness extension limit preserves the draft and permits explicit release',async()=>{
    const {ui,ban,panel,url,list}=await witnessExtension(lang);
    const form={elements:{reason:{value:'operator review'}}};
    const act=value=>ui.event('submit','#review',form,{submitter:{value}});
    const transport=open('base',lang,undefined,async()=>({
      ok:false,status:409,headers:{get:key=>key==='content-type'?'application/json':null},
      json:async()=>({error:'quota',reason:'witness_extension_limit'}),
    }));
    const path='/mempool/review';
    ui.replies.set(path,transport.request(path,'POST',{}));
    await act('extend_witness_ban');
    assert.equal(ui.changes.length,1);
    assert.equal(ui.notices.length,0);
    assert.equal(panel.hidden,false);
    assert.notEqual(ui.element('#review fieldset').disabled,true);
    assert.match(ui.element('#review-update').innerHTML,lang==='zh'?/延长名额已满/:/extension limit/i);
    assert.equal(form.elements.reason.value,'operator review');
    ui.replies.set(path,{outcome:'witness_ban_released',hash:ban.tx_hash,id:ban.id,local_only:true});
    ui.replies.set(url,{...list,items:[],filtered:0});
    await act('release_witness_ban');
    assert.equal(ui.changes.length,2);
    assert.equal(ui.changes[1].body.reason,'operator review');
    assert.equal(ui.changes[1].body.decision.id,ban.id);
    assert.equal(ui.changes[1].options.sensitive,true);
    assert.equal(panel.hidden,true);
  });
}

test('a late witness extension limit cannot revive an expired decision',async()=>{
  const {ui,submit}=await witnessExtension();
  let reject;
  ui.replies.set('/mempool/review',new Promise((_,fail)=>{reject=fail;}));
  const pending=submit();
  ui.advance(59000);
  reject(Object.assign(new Error('quota'),{status:409,reason:'witness_extension_limit'}));
  await pending;
  assert.match(ui.element('#review-update').innerHTML,/changed or expired/);
  assert.equal(ui.element('#review fieldset').disabled,true);
  await submit();
  assert.equal(ui.changes.length,1);
});

test('witness extension confirmation expires or stops on record replacement',async()=>{
  for (const replaced of [true,false]) {
    const {ui,page,ban,url,list,result,submit}=await witnessExtension();
    let conflict;
    ui.replies.set('/mempool/review',new Promise((_,reject)=>{conflict=reject;}));
    const pending=submit();
    const {stillCurrent}=ui.changes[0].options;
    ui.advance(58999);
    assert.equal(stillCurrent(),true);
    if (replaced) {
      ui.replies.set(url+'&watch_ban='+ban.id,{...list,items:[result.record],watched_ban:null});
      await page.tick();
    } else ui.advance(1);
    assert.equal(stillCurrent(),false);
    conflict(Object.assign(new Error('expired'),{status:409}));
    await assert.rejects(pending,/expired/);
    assert.equal(ui.element('#review fieldset').disabled,true);
    await submit();
    assert.equal(ui.changes.length,1);
    assert.equal(ui.notices.length,0);
  }
});

test('witness extension does not report success for a mismatched renewal',async()=>{
  const invalid=[{action:'release_witness_ban'},{hash:'other'},{id:'5'},{local_only:false},
    {record:null},...['id','tx_hash','witness_digest','stage','created_at_ms','expires_at_ms','hits']
      .map(key=>({record:{[key]:null}})),{record:{id:'18446744073709551611'}},
    {record:{id:6}},{record:{expires_at_ms:900999}},{record:{expires_at_ms:961000}},
    {record:{hits:2}}];
  for (const patch of invalid) {
    const {ui,result,submit,panel}=await witnessExtension();
    if (patch.record) patch.record={...result.record,...patch.record};
    ui.replies.set('/mempool/review',{...result,...patch});
    await assert.rejects(submit(),/unknown/i);
    assert.equal(panel.hidden,false);
    assert.equal(ui.element('#review fieldset').disabled,true);
    assert.equal(ui.notices.length,0);
  }
});

test('witness review follows the record across filters and stops on replacement or expiry',async()=>{
  const ui=open('pool','en'), page=ui.module.pool(ui.root);
  const hash='0x'+'a'.repeat(64), digest='c'.repeat(64);
  const ban={id:'9',tx_hash:hash,witness_digest:digest,stage:'admission',hits:2,
    created_at_ms:1000,expires_at_ms:7000};
  const url=(offset,q='',extra='')=>'/mempool?status=witness_bans&q='+q+'&offset='+offset+'&limit=15'+extra;
  const data={counts:{total:2,witness_bans:18},limit:15,offset:0,filtered:18,items:[ban],sampled_at_ms:2000};
  ui.replies.set(url(0),data);
  await ui.tab('witness_bans');
  const choose=()=>ui.event('click','[data-ban]',{dataset:{ban:'9'}});
  await choose();
  const form={elements:{reason:{value:'reviewed'}}};
  const submit=()=>ui.event('submit','#review',form,{submitter:{value:'release_witness_ban'}});
  const watch='&watch_ban=9';
  ui.replies.set(url(15,'',watch),{...data,offset:15,items:[],watched_ban:{...ban,hits:4}});
  await ui.event('click','[data-index]',{dataset:{index:1}});
  assert.equal(ui.element('#ban-hits').textContent,'4');
  ui.element('input').value=digest;
  ui.replies.set(url(0,digest,watch),{...data,watched_ban:ban});
  await ui.event('submit','#query',ui.root);
  assert.equal(ui.element('#queue-outcome').innerHTML,'');
  ui.replies.set(url(0,digest,'&stage=admission'+watch),{...data,watched_ban:ban});
  await ui.event('change','[name=witness_stage]',{value:'admission'});
  assert.ok(!ui.element('#review fieldset').disabled);
  ui.replies.set(url(0,digest,'&stage=admission'+watch),{...data,
    items:[{...ban,id:'10'}],watched_ban:null});
  await page.tick();
  assert.equal(ui.element('#review fieldset').disabled,true);
  await submit();
  assert.equal(ui.changes.length,0);
  ui.replies.set(url(0,digest,'&stage=admission'),data);
  await page.tick();
  await choose();
  ui.advance(5000);
  await submit();
  assert.equal(ui.changes.length,0);
  assert.match(ui.element('#review-update').innerHTML,/expired/);
});

test('witness confirmation expires while open and a late result cannot close another signed version',async()=>{
  const ui=open('pool','en'), page=ui.module.pool(ui.root), hash='0x'+'a'.repeat(64);
  const first={id:'7',tx_hash:hash,witness_digest:'b'.repeat(64),stage:'admission',
    created_at_ms:1000,expires_at_ms:61000,hits:0};
  const second={...first,id:'8',witness_digest:'c'.repeat(64),stage:'reverification',
    created_at_ms:1900,expires_at_ms:61900};
  const url='/mempool?status=witness_bans&q=&offset=0&limit=15';
  const data={counts:{total:0,witness_bans:2},items:[second,first],sampled_at_ms:2000,
    offset:0,filtered:2,limit:15};
  ui.replies.set(url,data);
  await ui.tab('witness_bans');
  const choose=record=>ui.event('click','[data-ban]',{dataset:{ban:record.id}});
  const submit=()=>ui.event('submit','#review',{elements:{reason:{value:'checked'}}},
    {submitter:{value:'release_witness_ban'}});
  await choose(first);
  let done;
  ui.replies.set('/mempool/review',new Promise(resolve=>{ done=resolve; }));
  const request=submit();
  const change=ui.changes[0];
  assert.equal(change.body.decision.id,'7');
  assert.equal(change.options.stillCurrent(),true);
  ui.advance(58999);
  assert.equal(change.options.stillCurrent(),true);
  ui.advance(1);
  assert.equal(change.options.stillCurrent(),false);
  const next={...data,counts:{total:0,witness_bans:1},filtered:1,sampled_at_ms:61000,items:[second]};
  ui.replies.set(url,next);
  await page.tick();
  await choose(second);
  assert.equal(change.options.stillCurrent(),false);
  ui.replies.set(url+'&watch_ban=8',{...next,watched_ban:{...second,hits:5}});
  done({outcome:'witness_ban_released',hash,id:first.id,local_only:true});
  await request;
  const panel=ui.element('#inspection');
  assert.equal(panel.hidden,false);
  assert.ok(panel.innerHTML.includes(second.witness_digest));
  assert.equal(ui.element('#ban-hits').textContent,'5');
  assert.equal(ui.changes.length,1);
});

test('a server-side witness conflict disables that decision and never retries',async()=>{
  const ui=open('pool','en'), page=ui.module.pool(ui.root);
  const ban={id:'9',tx_hash:'0x'+'b'.repeat(64),witness_digest:'c'.repeat(64),
    stage:'admission',created_at_ms:1000,expires_at_ms:61000,hits:0};
  const url='/mempool?status=witness_bans&q=&offset=0&limit=15';
  const list={counts:{total:0,witness_bans:1},items:[ban],offset:0,filtered:1,limit:15,sampled_at_ms:2000};
  ui.replies.set(url,list);
  await ui.tab('witness_bans');
  await ui.event('click','[data-ban]',{dataset:{ban:'9'}});
  const submit=()=>ui.event('submit','#review',{elements:{reason:{value:'reviewed'}}},
    {submitter:{value:'release_witness_ban'}});
  ui.replies.set('/mempool/review',Object.assign(new Error('changed or expired'),{status:409}));
  await assert.rejects(submit(),/expired/);
  assert.equal(ui.element('#review fieldset').disabled,true);
  ui.replies.set(url,{...list,items:[],filtered:0});
  await page.tick();
  await submit();
  assert.equal(ui.changes.length,1);
  assert.equal(ui.notices.length,0);
});

test('a local pool refresh updates the navigation count even for an empty filter',async()=>{
  const ui=open('pool','en');
  ui.S.page='pool';
  const page=ui.module.pool(ui.root);
  for (const total of [12,0,1]) {
    ui.replies.set('/mempool?status=all&q=&offset=0&limit=15',
      {items:[],counts:{total},limit:15,filtered:0,offset:0});
    await page.tick();
    assert.equal(ui.element('#pool-count').textContent,String(total));
    assert.equal(ui.element('#pool-count').hidden,false);
    assert.ok(ui.element('#page-status').innerHTML.includes('>'+total+'<'));
  }
  ui.S.page='overview';
  ui.element('#pool-count').textContent='8';
  await page.tick();
  assert.equal(ui.element('#pool-count').textContent,'8');
});

test('the sender limit distinguishes no cap from an unavailable sample',async()=>{
  const ui = open('pool','en');
  const page = ui.module.pool(ui.root);
  for (const [sender_limit,label] of [[32,'32'],[null,'Unlimited'],[undefined,'—']]) {
    ui.replies.set('/mempool?status=all&q=&offset=0&limit=15',
      {items:[],counts:{total:0},limit:15,filtered:0,offset:0,sender_limit});
    await page.tick();
    assert.ok(ui.element('#pool-info').textContent.includes('Sender limit '+label));
  }
});

test('validator votes expire on their own clock without replacing the service editor',async()=>{
  const ui = open('config','en'), page = ui.module.roles(ui.root);
  Object.assign(ui.S.overview,{snapshot:{block_height:14},freshUntil:20000});
  const report = {deployment:{role:'consensus',rpc:{}},roles:[],
    live:{state:'validating',ready:true,observed_height:14,signing_height:15},
    consensus:{...waitingRound,sample_age_ms:4800}};
  ui.replies.set('/roles',report);
  await page.refresh();
  assert.match(ui.root.innerHTML,/Local consensus progress/);
  assert.equal(ui.pendingTimer(),201);
  const state = ui.element('#role-state');
  const delayed = page.tick();
  ui.advance(200);
  await delayed;
  assert.match(state.innerHTML,/4 \/ 5/);
  ui.S.live = false;
  ui.root.innerHTML = 'unsaved service settings';
  ui.timeout(1);
  assert.doesNotMatch(state.innerHTML,/Local consensus progress|4 \/ 5|requested a view change/);
  assert.match(state.innerHTML,/Validating/);
  assert.equal(ui.root.innerHTML,'unsaved service settings');

  const tooLate = page.tick();
  ui.advance(201);
  await tooLate;
  assert.doesNotMatch(state.innerHTML,/Local consensus progress/);
  for (const age of [-1,5001,1.5,'1']) {
    report.consensus.sample_age_ms = age;
    await page.tick();
    assert.doesNotMatch(state.innerHTML,/Local consensus progress/);
    assert.equal(ui.pendingTimer(),undefined);
  }
  report.consensus.sample_age_ms = 0;
  await page.tick();
  assert.match(state.innerHTML,/Local consensus progress/);
  report.live.observed_height++;
  await page.tick();
  assert.doesNotMatch(state.innerHTML,/Local consensus progress/);
  assert.equal(ui.pendingTimer(),undefined);
  report.live.observed_height--;
  ui.S.overview.snapshot.block_height++;
  await page.tick();
  assert.doesNotMatch(state.innerHTML,/Local consensus progress/);
  ui.S.overview.snapshot.block_height--;
  report.consensus.sample_age_ms = null;
  await page.tick();
  assert.match(state.innerHTML,/Local consensus progress/);
  page.dispose();
  assert.equal(ui.pendingTimer(),undefined);
});

test('an unnamed dBFT controller shows only its aligned live round and no inferred identity',async()=>{
  const ui = open('config','zh'), page = ui.module.roles(ui.root);
  Object.assign(ui.S.overview,{role:null,snapshot:{block_height:14},freshUntil:20000});
  const report = {deployment:{role:null,rpc:{}},roles:[],live:null,
    legacy_height:14,legacy_round:{...waitingRound,sample_age_ms:5000}};
  ui.replies.set('/roles',report);
  await page.refresh();
  assert.match(ui.root.innerHTML,/本机共识进度/);
  assert.doesNotMatch(ui.root.innerHTML,/参与共识|已注册|下一块验证人|签名高度/);
  const state = ui.element('#role-state');
  await page.tick();
  assert.match(state.innerHTML,/4 \/ 5/);
  ui.timeout(1);
  assert.doesNotMatch(state.innerHTML,/本机共识进度/);
  for (const patch of [
    {legacy_height:null},{legacy_height:13},{legacy_round:null},
    {legacy_round:{...waitingRound,height:16}},
    {legacy_height:15,legacy_round:{...waitingRound,height:16}},
    {deployment:{role:'consensus',rpc:{}}},{live:{state:'running',ready:true}},
  ]) {
    ui.replies.set('/roles',{...report,...patch});
    await page.tick();
    assert.doesNotMatch(state.innerHTML,/本机共识进度/);
    assert.equal(ui.pendingTimer(),undefined);
  }
  ui.replies.set('/roles',report);
  ui.S.overview.role = 'candidate';
  await page.tick();
  assert.doesNotMatch(state.innerHTML,/本机共识进度/);
});

test('an independent dBFT round on dev never replaces a named validator observation',async()=>{
  const ui = open('config','en'), page = ui.module.roles(ui.root);
  Object.assign(ui.S.overview,{role:'dev',snapshot:{block_height:14},freshUntil:20000});
  const report = {deployment:{role:'dev',rpc:{}},roles:[],
    live:{role:'dev',state:'running',ready:true,observed_height:14},
    legacy_height:14,legacy_round:{...waitingRound,sample_age_ms:4900}};
  ui.replies.set('/roles',report);
  await page.refresh();
  assert.match(ui.root.innerHTML,/Local consensus progress/);
  assert.doesNotMatch(ui.root.innerHTML,/Validating|Next validator|Signing height|Registered/);
  const state = ui.element('#role-state');
  await page.tick();
  ui.timeout(101);
  assert.doesNotMatch(state.innerHTML,/Local consensus progress/);
  assert.match(state.innerHTML,/Running/);
  for (const [summary,profile] of [
    ['full','dev'],['dev','candidate'],['consensus','full'],
    ['candidate','candidate'],['consensus','consensus'],
  ]) {
    ui.S.overview.role = summary;
    report.deployment.role = profile;
    report.live = null;
    await page.tick();
    assert.doesNotMatch(state.innerHTML,/Local consensus progress/);
  }
});

function outcomeFixture(lang='en') {
  const ui = open('outcome',lang);
  const txid = '0x'+'a2'.repeat(32);
  ui.S.overview.snapshot = {network_magic:'0x0000007b'};
  const path = '/transactions/'+txid, output = ui.element('[role="status"]');
  const button = {isConnected:true,dataset:{outcome:txid,network:'123'},parentElement:ui.root};
  output.isConnected=true;
  const result = {txid,network_magic:123,status:'confirmed',blockindex:140,current_height:141,confirmations:2,
    vmstate:'HALT',execution_evidence:'consistent',blockhash:'0x'+'de'.repeat(32),tip_hash:'0x'+'fe'.repeat(32)};
  async function check(patch) {
    ui.replies.set(path,patch instanceof Promise || patch instanceof Error ? patch : {...result,...patch});
    await ui.event('click','[data-outcome]',button);
    return output.innerHTML;
  }
  return {ui,path,output,button,result,check};
}

for (const lang of ['en','zh']) {
  test(lang+' compact receipt provenance never decides execution or asserts complete witnesses',async()=>{
    const {check} = outcomeFixture(lang);
    const compact = lang==='zh' ? /NCSP 精简历史/ : /Compact NCSP history/;
    const warning = lang==='zh' ? /原始见证.*可能不完整/ : /Original witnesses.*May be incomplete/;
    const reconstructed = await check({compact_history:true,witnesses_may_be_incomplete:true});
    assert.match(reconstructed,compact);
    assert.match(reconstructed,warning);
    assert.match(reconstructed,/HALT/);
    const inclusion = await check({compact_history:true,witnesses_may_be_incomplete:null,
      blockhash:null,vmstate:null,execution_evidence:'unknown'});
    assert.match(inclusion,compact);
    assert.match(inclusion,lang==='zh' ? /原始见证.*未核实/ : /Original witnesses.*Unverified/);
    assert.doesNotMatch(inclusion,/HALT/);
    for (const compact_history of [null,false,undefined]) {
      const ordinary = await check({compact_history,witnesses_may_be_incomplete:null});
      assert.doesNotMatch(ordinary,compact);
      assert.doesNotMatch(ordinary,/原始见证|Original witnesses/);
    }
  });
}

test('explicit local result checks separate execution from inclusion and never expose raw data',async()=>{
  const {ui,check,path,result} = outcomeFixture();
  assert.match(ui.module.outcomeCheck(result.txid),/data-outcome/);
  assert.equal(ui.module.outcomeCheck('short'),'');
  assert.equal(ui.module.outcomeCheck(result.txid,456),'');
  assert.equal(ui.requests.length,0);
  const good = await check({exception:'private text',sender:'secret',witnesses:['signature bytes']});
  assert.match(good,/execution succeeded.*HALT.*Confirmations.*>2</s);
  assert.doesNotMatch(good,/private text|secret|signature bytes/);
  assert.match(await check({vmstate:'FAULT',execution_evidence:'ledger_only'}),/execution failed.*FAULT/);
  assert.match(await check({execution_evidence:'log_only'}),/Application log/);
  assert.match(await check({execution_evidence:'conflict'}),/execution unresolved.*disagree/s);
  for(const evidence of ['invalid_ledger','ambiguous_log','unknown','unrecognised']) {
    const pending = await check({execution_evidence:evidence});
    assert.match(pending,/execution unresolved/);
    assert.doesNotMatch(pending,/succeeded/);
  }
  for(const status of ['held','quarantined','mempool_verified','mempool_unverified','recently_rejected','not_found']) {
    const local = await check({status});
    assert.match(local,/Local view only/);
    assert.doesNotMatch(local,/HALT|Confirmations|execution succeeded/);
  }
  assert.ok(ui.requests.every(req=>req.path === path && !req.body && !req.method));
});

test('ledger lookup never carries forward a previous success on mismatch, cancellation or permission changes',async()=>{
  const {ui,output,check} = outcomeFixture();
  for (const mismatch of [{txid:'0x'+'a1'.repeat(32)},{network_magic:456},{current_height:139},
      {confirmations:3},{blockhash:'invalid'},{tip_hash:null},{status:'bad'},{blockindex:-1}]) {
    assert.match(await check({}),/execution succeeded/);
    assert.match(await check(mismatch),/Could not verify/);
    assert.doesNotMatch(output.innerHTML,/succeeded/);
  }
  assert.match(await check(Object.assign(new Error('raw internal response'),{status:403})),/disabled/);
  let resolve;
  const running = check(new Promise(done=>{resolve=done;}));
  ui.S.session.session_id='other';
  output.innerHTML = 'new session';
  resolve({});
  await running;
  assert.equal(output.innerHTML,'new session');
});

const councilFailure = (status,message) => Object.assign(new Error(message),{status});

test('Council VM failures explain the checks on every review path without opening approval',async()=>{
  for (const language of ['zh','en']) {
    const ui=governance(language);
    ui.S.overview.capabilities.council_inspection=true;
    ui.page.refresh();
    ui.form.elements.payload.value='original transaction';
    ui.form.reportValidity=()=>true;
    const message='Council call failed local VM simulation or its fee budget';
    const guidance=language==='zh' ? /本机试运行.*调用顺序.*参数.*系统费/ : /simulation.*call order.*arguments.*system fee/i;
    const pending=()=>ui.module.inspectPendingCouncil({hash:'0xaaaa',review_revision:'current'},()=>true);
    for (const [path,action] of [
      ['/council/inspect',()=>ui.event('click','#inspect-local',{form:ui.form})],
      ['/council/inspect-pending',pending],['/signing/preview',ui.manual],
    ]) {
      ui.replies.set(path,councilFailure(400,message));
      await assert.rejects(action(),error=>error.status===400 && guidance.test(error.message));
    }
    assert.equal(ui.form.elements.payload.value,'original transaction');
    assert.deepEqual(ui.dialogs,[]);
    assert.deepEqual(ui.calls,['/council/inspect','/council/inspect-pending','/signing/preview']);
  }
});

test('Council guidance distinguishes local checks, signing failures and an obsolete pool selection',async()=>{
  const ui=governance('zh');
  ui.page.refresh();
  for (const [message,match] of [
    ['expected an N3 committee transaction or N3 signing context',/交易体.*多签上下文/],
    ['expected standard N3 transaction JSON for the current committee with matching hash, size and sender',/网络.*交易体/],
    ['Unsupported council contract, method or arguments',/合约.*方法.*参数/],
    ['transaction is expired or outside the allowed block window',/有效期.*高度/],
    ['network fee below the committee witness cost',/网络费.*多签/],
    ['the configured key is not a current committee member',/当前委员会/],
    ['invalid, duplicate or out-of-order committee signature',/签名成员.*顺序.*交易哈希/],
    ['this member already signed',/已签名.*勿重复/],
  ]) {
    ui.replies.set('/signing/preview',councilFailure(400,message));
    await assert.rejects(ui.manual(),match);
  }
  ui.replies.set('/signing/preview',councilFailure(413,'HTTP 413'));
  await assert.rejects(ui.manual(),/64 KiB/);
  assert.deepEqual(ui.dialogs,[]);
  ui.replies.set('/signing/preview',ui.preview);
  for (const [status,message,match] of [
    [400,'signature preview expired or replaced',/重新预览/],
    [400,'wallet unlock failed',/钱包密码.*重新预览/],
    [403,'a fresh authenticator code is required',/新.*动态验证码/],
    [400,'signer declined or failed. Check the signer audit before retrying',/签名.*审计/],
  ]) {
    ui.replies.set('/signing/approve',councilFailure(status,message));
    await assert.rejects(ui.manual(),match);
    assert.deepEqual(ui.calls.slice(-2),['/signing/preview','/signing/approve']);
  }
  assert.equal(ui.calls.filter(path=>path==='/signing/approve').length,4);
  const item={hash:'0xaaaa',review_revision:'v1'};
  for (const [status,message] of [
    [404,'transaction left the local pool'],
    [409,'transaction or local policy changed. Refresh the transaction and review it again'],
  ]) {
    ui.replies.set('/council/inspect-pending',councilFailure(status,message));
    await assert.rejects(ui.module.inspectPendingCouncil(item,()=>true),/刷新交易池/);
  }
  assert.ok(!ui.calls.includes('/council'));
});

test('Council preserves cancellation, unknown failures and retry details',async()=>{
  const ui=governance('zh');
  ui.page.refresh();
  const known='Council call failed local VM simulation or its fee budget';
  for (const failure of [
    Object.assign(councilFailure(400,known),{name:'AbortError'}),
    councilFailure(400,'future Council rule'),councilFailure(503,known),
    Object.assign(councilFailure(429,'Retry in 7s'),{retry:7}),
    new Error('connection lost'),
  ]) {
    ui.replies.set('/signing/preview',failure);
    await assert.rejects(ui.manual(),error=>error===failure);
  }
  assert.deepEqual(ui.dialogs,[]);
});

test('Neo3Scan lookup errors offer local review and expired delivery tickets are never retried',async()=>{
  const local=governance('zh');
  local.page.refresh();
  await local.tab('neo3scan');
  local.replies.set('/council',councilFailure(400,'Neo3Scan supports N3 MainNet and TestNet only'));
  await assert.rejects(local.click('[data-load-proposals]'),/主网.*测试网.*手动交易/);
  assert.equal(local.calls.length,1);
  const ui=await withProposal();
  ui.replies.set('/council',councilFailure(400,'Neo3Scan proposal not found on this network'));
  await assert.rejects(ui.click('[data-proposal]',{proposal:'42'}),/network.*reload/i);
  assert.equal(ui.element('#council-detail').innerHTML,'');
  const delivery=await withProposal();
  delivery.replies.set(delivery.receipt,new Map());
  delivery.replies.set('Submit signature to Neo3Scan',null);
  delivery.replies.set('/council',councilFailure(400,'Council ticket expired or replaced'));
  await delivery.click('[data-sign-proposal]');
  await delivery.click('[data-sign-proposal]');
  assert.match(delivery.forms.at(-1),/ticket.*Neo3Scan.*Do not resubmit/i);
  assert.doesNotMatch(delivery.forms.at(-1),/acknowledged|server-ticket/);
  assert.deepEqual(delivery.calls.slice(3),['/signing/preview','/signing/approve','/council']);
});

test('hold and release invalidate the displayed receipt before the queue refresh returns',async()=>{
  for (const action of ['hold','release']) {
    const ui=open('pool','en');
    const hash='0x'+'c4'.repeat(32), release=action==='release';
    ui.S.overview.snapshot={network_magic:123};
    ui.module.pool(ui.root);
    const query='/mempool?status=all&q='+hash+'&offset=0&limit=15';
    const watched=query+'&watch='+hash;
    const sample={items:[],counts:{total:1},limit:15,filtered:0,offset:0,watched_revision:'rev'};
    ui.element('input').value=hash;
    ui.replies.set(query,sample);
    ui.replies.set(watched,sample);
    await ui.event('submit','#query',ui.root);
    const box=ui.element('#queue-outcome');
    box.innerHTML=release ? 'held' : 'mempool_verified';
    ui.replies.set('/mempool/transaction/'+hash,{
      hash,flags:[],attributes:[],signers:[],signals:{},review_revision:'rev',
      status:release ? 'held' : 'verified',verified:!release,hold:release ? {id:'one'} : null,
    });
    await ui.event('click','[data-tx]',{dataset:{tx:hash}});
    const panel=ui.element('#inspection');
    assert.match(panel.innerHTML,/id="review"/);
    ui.replies.set('/mempool/review',release ? {outcome:'admitted'} : {outcome:'held',expires_at_block:56});
    let finish;
    const refresh=new Promise(resolve=>{finish=resolve;});
    ui.replies.set(query,refresh);
    ui.replies.set(watched,refresh);
    const form={elements:{seconds:{value:'30'},reason:{value:'reviewed locally'}}};
    let displayedBeforeRefresh;
    setImmediate(()=>{
      displayedBeforeRefresh=box.innerHTML;
      finish(sample);
    });
    await ui.event('submit','#review',form,{submitter:{value:action}});
    assert.equal(ui.changes.length,1);
    const change=ui.changes[0];
    assert.equal(change.path,'/mempool/review');
    assert.equal(change.body.review_revision,'rev');
    assert.equal(change.body.decision.action,action);
    if(release) assert.equal(change.body.decision.id,'one');
    else assert.equal(change.body.decision.seconds,30);
    assert.equal(panel.hidden,true);
    assert.match(box.innerHTML,/data-outcome/);
    assert.equal(displayedBeforeRefresh,box.innerHTML);
    assert.doesNotMatch(box.innerHTML,/held|mempool_verified/);
    assert.equal(ui.calls.filter(path=>path===query||path===watched).length,2);
    assert.ok(!ui.calls.some(path=>path.startsWith('/transactions/')));
  }
});

async function recoveryEditor(role, dbft, startup = dbft) {
  const ui = open('config','en'), page = ui.module.roles(ui.root);
  ui.S.overview.role = role;
  const deployment = {role,rpc:{},dbft:dbft.enabled,dbft_auto_start:dbft.auto_start};
  const service = {id:'consensus',config:{dbft},startup_config:{dbft:startup}};
  ui.replies.set('/roles',{deployment,next_boot:deployment,editable:true,revision:'r1',roles:[service]});
  await page.refresh();
  const edit = () => ui.event('click','[data-edit-role]',{dataset:{editRole:'consensus'}});
  await assert.rejects(edit(),/cancelled by test/);
  const save = async values => {
    const form = new FormData();
    for (const [key,value] of Object.entries(values)) form.set(key,String(value));
    ui.replies.set(ui.dialogs[0],form);
    await edit();
  };
  return {ui,save};
}

test('dBFT recovery changes preserve false in the pending restart review and service request', async () => {
  for (const role of ['consensus','candidate']) {
    const dbft = {present:true,enabled:true,auto_start:true,min_sync_peers:2,auto_recover:false};
    const {ui,save} = await recoveryEditor(role,dbft,{...dbft,auto_recover:true});
    assert.match(ui.root.innerHTML,/Pending restart/);
    assert.match(ui.root.innerHTML,/Automatic dBFT recovery/);
    assert.match(ui.forms[0],/name="auto_recover".*value="false" selected/);
    await save({auto_recover:true});
    assert.equal(ui.changes[0].body.auto_recover,true);
    dbft.auto_recover = true;
    await save({auto_recover:false});
    const {path,body,options} = ui.changes[1];
    assert.equal(path,'/roles/configure');
    assert.equal(body.role,'consensus');
    assert.equal(body.dbft,true);
    assert.equal(body.auto_recover,false);
    assert.equal(body.revision,'r1');
    assert.match(options.confirm,/Automatic dBFT recovery/);
    await save({auto_recover:true,min_sync_peers:4});
    assert.equal(ui.changes[2].body.min_sync_peers,4);
    assert.ok(!('auto_recover' in ui.changes[2].body));
  }
});

test('dBFT recovery edits are unavailable to observers, legacy nodes and unsupported profiles', async () => {
  for (const [role,enabled,recovery] of [['candidate',false,null],['full',true,true],
    [null,true,true],['consensus',true,undefined]]) {
    const dbft = {present:true,enabled,auto_start:enabled,min_sync_peers:2,auto_recover:recovery};
    const {ui,save} = await recoveryEditor(role,dbft);
    assert.doesNotMatch(ui.forms[0],/name="auto_recover"/);
    await save({auto_recover:false,min_sync_peers:3});
    assert.equal(ui.changes[0].body.enabled,enabled);
    assert.equal(ui.changes[0].body.auto_start,enabled);
    assert.ok(!('auto_recover' in ui.changes[0].body));
  }
});

test('dBFT recovery clearing is reviewed when a candidate disables the service', async () => {
  const {ui,save} = await recoveryEditor('candidate',{present:true,enabled:true,auto_start:true,auto_recover:false});
  await save({enabled:false,auto_start:false,auto_recover:false});
  assert.match(ui.changes[0].options.confirm,/Automatic dBFT recovery/);
  assert.match(ui.changes[0].options.confirm,/defaults to on/i);
  assert.ok(!('auto_recover' in ui.changes[0].body));
});
