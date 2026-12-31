import { createDjiWorkspace } from '../extension/src/dji-workspace.js';
import { readDjiTasks, reconcileFlightStatus } from '../extension/src/dji-tasks.js';
import { evaluateBackgroundRead } from '../extension/src/background-read.js';
import test from 'node:test';
import assert from 'node:assert/strict';
import { runInNewContext } from 'node:vm';
import { parseHTML } from 'linkedom';
import { evaluationValue } from '../extension/src/bridge-core.js';
import { PLAN_URL, PLAN_RECIPE, validatePlanJob, validateSubmitJob, findPlanEntry, findPlanForm, planDraftGuard, eventFlightTab, retirePlanDraft, draftDisposition, matchesLegacyDraft, openPlanForm, fillFlightPlan, readFlightStatus, readFlightSubmissionIssue, stepError } from '../extension/src/flight-plan.js';
const TEST_ROUTE = '东南火点巡查航线-改';
const TEST_RECIPE = { ...PLAN_RECIPE, route: TEST_ROUTE };
const job = { expiresAt: Date.now()+600000, type: 'dji-prepare', submit: false, eventId: '00000000-0000-4000-8000-000000000001', name: '钾离子超标巡查-20260922-09', route: TEST_ROUTE, routeId: '00000000-0000-4000-8000-000000000002', folderPath: [{id:'folder',name:'日常巡逻'}] };
function workspaceBindings(chrome) {
  const storedId = async () => {
    const key = 'flight-' + job.eventId;
    return (await chrome.storage.local.get([key]))[key];
  };
  const djiWorkspace = {
    inspect: async () => {
      const id = await storedId();
      return Number.isInteger(id) ? { role: 'flight', key: job.eventId, tab: await chrome.tabs.getInGroup(id) } : null;
    },
    acquire: async ({ role, key, url }) => {
      assert.equal(role, 'flight'); assert.equal(key, job.eventId); assert.equal(url, PLAN_URL);
      const id = await storedId();
      return Number.isInteger(id) ? chrome.tabs.getInGroup(id) : chrome.tabs.create({ url: PLAN_URL });
    },
    waitReady: async id => chrome.tabs.getInGroup(id),
    release: async () => true,
    protectManual: async (_role, id, tabId) => { assert.equal(id, job.eventId); assert.equal(tabId, 42); return true; },
  };
  return { djiWorkspace, eventFlightTab, retirePlanDraft, draftDisposition, matchesLegacyDraft };
}
test('flight status reads the actual ended tab and progress-suffixed status', async () => {
  const { window, document } = parseHTML(`<html><body><button id="open">未完成</button><button id="done">已结束</button><table><tbody></tbody></table></body></html>`);
  window.HTMLElement.prototype.getClientRects = () => [1];
  const body = document.querySelector('tbody');
  const rows = {
    open: `<tr><td><span>${job.name}</span></td><td><span>执行中</span></td></tr>`,
    done: `<tr><td><span>${job.name}</span></td><td><span>执行成功 (9/9)</span></td></tr>`,
  };
  let phase = 'open';
  const show = key => { body.innerHTML = key === phase ? rows[key] : ''; };
  document.querySelector('#open').onclick = () => show('open');
  document.querySelector('#done').onclick = () => show('done');
  const read = () => runInNewContext(`(${readFlightStatus.toString()})(${JSON.stringify(job.name)},${JSON.stringify(PLAN_URL)})`, { document, location: { href: PLAN_URL }, setTimeout: fn => fn() });
  assert.equal((await read()).status, '执行中');
  phase = 'done';
  assert.equal((await read()).status, '执行成功');
  rows.done += rows.done;
  await assert.rejects(read(), /不唯一/);
  rows.done = '';
  assert.equal((await read()).status, null);
});
test('flight task cannot enable submission or choose arbitrary recipe inputs', () => {
  validatePlanJob(job);
  assert.throws(() => validatePlanJob({ ...job, route: '' }));
  for (const change of [{ submit:true }, {submit:undefined}, {type:'submit'}, {name:'任意名称'}, {eventId:'invalid'}]) assert.throws(() => validatePlanJob({...job,...change}));
});
test('active FlightHub task labels normalize to the client status without accepting unrelated text', async () => {
  const name='手动巡查-20261011-14-7393d788';
  for (const [label,expected] of [
    ['任务执行  (3/9)','执行中'], ['任务执行（3/9）','执行中'],
    ['任务执行 <span>(3/9)</span>','执行中'], ['执行中','执行中'],
    ['执行成功 (9/9)','执行成功'], ['任务执行异常',null], ['未知状态',null],
  ]) {
    const {window,document}=parseHTML(`<button role="tab">未完成</button><aside>${name} 飞行作业中</aside><table><tr><td>${name}</td><td>${label}</td></tr><tr><td>其他计划</td><td>执行失败</td></tr></table>`);
    window.HTMLElement.prototype.getClientRects=()=>[1];
    const result=await runInNewContext(`(${readFlightStatus.toString()})(${JSON.stringify(name)},${JSON.stringify(PLAN_URL)})`,{document,location:{href:PLAN_URL},setTimeout:fn=>fn()});
    assert.equal(result.status,expected,label);
  }
});
test('wrong project and login redirects fail before reading or changing the page', async () => {
  for (const url of ['https://fh.dji.com/login', PLAN_URL.replace('c7ea6bbc','aaaaaaaa'), 'https://evil.test']) {
    // Failures are now tagged with whether the confirmation could have been
    // clicked; assert on the message rather than the whole rejection object.
    await assert.rejects(runInNewContext(`(${fillFlightPlan.toString()})(${JSON.stringify(TEST_RECIPE)},${JSON.stringify(job.name)},${JSON.stringify(PLAN_URL)})`, {location:{href:url}, Date, get document(){throw Error('must not read DOM');}}), error => { assert.match(String(error.message), /页面不匹配/); assert.equal(error.sent, false); return true; });
  }
});
function fixture({ ambiguous=false, confirmOnly=false, changedHeight=false, baseRoute=false, submit=false, name=job.name,
  libraryRoute=TEST_ROUTE, libraryRoutes=null, selectedRoute=`${TEST_ROUTE}-副本(2)`, previewRoute=null, submissionDialog=null, dialogDelay=0,
  receiptRows=1, deviceCard=false, fastClock=false, folderTest=false, missingFolder=false }={}) {
  const buttons = ['普通任务','高精度 RTK','立即','返航'].map(s=>`<button>${s}</button>`).join('');
  const switches = ['多模态识别','自动断点续飞','智能规划最佳返航路线'].map(s=>`<div><span>${s}</span><button role="switch" aria-checked="true"></button></div>`).join('');
  const { window, document } = parseHTML(`<html><body><main><section id="form"><h2>新建计划</h2><label>计划名称<input placeholder="请输入计划名称" value="新建计划30"></label><span>任务类型</span>${buttons}<button>选择航线</button><div id="selected-route"></div><span>选择设备</span><button>选择设备</button><div id="selected-device"></div>${switches}<div><span>最低返航高度（相对机场）</span><input type="number" value="0" id="height"></div><span>自动返航</span><span>媒体存储位置</span><span>全部文件</span><button>编辑</button><div id="subscriber">毛慧</div><button id="confirm">确定</button></section></main></body></html>`);
  window.HTMLElement.prototype.getClientRects = function(){return [1]};
  window.HTMLElement.prototype.scrollIntoView = function(){};
  window.HTMLElement.prototype.focus = function(){};
  window.HTMLElement.prototype.blur = function(){};
  let submissions=0; let followupExecutions=0; let chosenRoute=null;
  class FakeXHR {
    listeners=[];
    open() {}
    addEventListener(event, fn) { if(event==='load') this.listeners.push(fn); }
    finish(rows) {this.responseText=JSON.stringify({code:0,data:{list:rows}});this.listeners.forEach(fn=>fn());}
  }
  const location = {href:PLAN_URL+'/create-plan'};
  const btn = s => [...document.querySelectorAll('button')].find(e=>e.textContent===s);
  document.querySelector('#confirm').onclick=()=>{
    submissions++;
    if (submissionDialog) {
      const show=()=>{
        const dialog=document.createElement('div');dialog.setAttribute('role','dialog');dialog.innerHTML=submissionDialog;
        for(const button of dialog.querySelectorAll('button')) button.onclick=()=>followupExecutions++;
        document.body.append(dialog);
      };
      if (dialogDelay) setTimeout(show,dialogDelay);else show();
    } else if (submit) {
      document.body.innerHTML = `${deviceCard ? `<aside>${name}</aside>` : ''}<table>${`<tr><td><span>${name}</span></td><td>任务执行 (3/9)</td></tr>`.repeat(receiptRows)}</table>`;
      location.href = PLAN_URL;
    }
  };
  for(const label of ['普通任务','高精度 RTK','立即','返航']) btn(label).onclick=e=>e.currentTarget.className='button-primary';
  for(const el of document.querySelectorAll('[role="switch"]')) el.onclick=()=>el.setAttribute('aria-checked',el.getAttribute('aria-checked')==='true'?'false':'true');
  btn('选择航线').onclick=()=>{
    const names=libraryRoutes || (ambiguous ? [TEST_ROUTE+'-副本(98)',TEST_ROUTE+'-副本(99)'] : [libraryRoute]);
    const library=document.createElement('aside'); library.innerHTML=`<h2>航线库</h2><section>${names.map(name=>`<div class="route"><span>${name}</span></div>`).join('')}</section>`;document.body.append(library);
    if (folderTest) {
      const tree = document.createElement('div'); tree.className='wayline-folder-tree';
      tree.innerHTML=`<div data-id="folder-other" class="uranus-tree-item-selected"><span>其他目录</span></div>${missingFolder?'':'<div data-id="folder-target"><span>日常巡逻航线</span></div>'}`;
      library.prepend(tree);
      const card=library.querySelector('.route');card.classList.add('component-plan-app-wayline-item');
      card.__vueParentComponent={props:{item:{id:'wrong-route',parent_id:'folder-other'}}};
      const target=tree.querySelector('[data-id="folder-target"]');
      if(target) target.querySelector('span').onclick=()=>{
        tree.firstElementChild.className='';target.className='uranus-tree-item-selected';
        // Same name remains visible until the async list response arrives.
        const xhr=new FakeXHR();xhr.open('GET','https://es-flight-api-cn.djigate.com/wayline/api/v1/workspaces/project/web-waylines?file_type=5&parent_id=folder-target&page=1');
        setTimeout(()=>{card.__vueParentComponent.props.item={id:job.routeId,parent_id:'folder-target'};xhr.finish([{id:job.routeId,parent_id:'folder-target',name:TEST_ROUTE}]);},25);
      };
      card.querySelector('span').addEventListener('click',()=>assert.equal(card.__vueParentComponent.props.item.id,job.routeId));
    }
    if (previewRoute) { const preview=document.createElement('aside'); preview.textContent=previewRoute; preview.onclick=()=>{throw Error('must not click a preview title')}; document.body.append(preview); }
    for (const item of library.querySelectorAll('.route span')) item.onclick=()=>{chosenRoute=item.textContent;document.querySelector('input[placeholder]').value='新建计划30';document.querySelector('#selected-route').textContent=baseRoute?TEST_ROUTE:selectedRoute;library.remove()};
  };
  btn('选择设备').onclick=()=>{
    const devices=document.createElement('aside');devices.innerHTML=`<div><span>Dock 3</span><span>泰州环境监测</span><span>Matrice 4TD</span></div>`;document.body.append(devices);
    devices.firstElementChild.onclick=()=>{document.querySelector('#selected-device').append(devices.firstElementChild);devices.remove()};
  };
  btn('编辑').onclick=()=>{
    const notice=document.createElement('aside');notice.innerHTML=`<h2>告警通知设置</h2><div><label><input type="checkbox">站内通知</label><label><input type="checkbox">短信</label><label><input type="checkbox">邮件</label></div><div><span>告警频率 (分钟)</span><input type="number" value="9"></div><span>订阅人员</span><input placeholder="搜索"><table><tr><td>毛慧</td><td><input type="checkbox"></td></tr><tr><td>运维</td><td><input type="checkbox"></td></tr></table>`;document.body.append(notice);
    for(const input of notice.querySelectorAll('[type="checkbox"]')) {input.checked = input.closest('tr')?.textContent==='毛慧'; input.onclick=()=>{input.checked=!input.checked;document.querySelector('#subscriber').textContent='运维'}};
  };
  if(confirmOnly) btn('普通任务').setAttribute('type','submit');
  if(changedHeight) document.querySelector('#height').addEventListener('change',e=>e.target.value='60');
  let clock=0;
  const run=(commit,expiresAt=job.expiresAt)=>runInNewContext(`(${fillFlightPlan.toString()})(${JSON.stringify(folderTest ? {...TEST_RECIPE,routeId:job.routeId,folderPath:[{id:'folder-target',name:'日常巡逻航线'}]} : TEST_RECIPE)},${JSON.stringify(name)},${JSON.stringify(PLAN_URL)},${commit},(${readFlightSubmissionIssue.toString()}),{eventId:${JSON.stringify(job.eventId)},expiresAt:${JSON.stringify(expiresAt)},findPlanForm:(${findPlanForm.toString()})})`, { document, location, URL, XMLHttpRequest:FakeXHR, HTMLInputElement:window.HTMLInputElement, Event:window.Event, Date:fastClock?{now:()=>clock}:Date, setTimeout:fastClock?(fn,ms)=>{clock+=ms;fn()}:setTimeout, getComputedStyle:()=>({visibility:'visible'}) });
  const execute=async()=>{const draft=await run(false); return submit?run(true):draft;};
  return {execute,prepare:()=>run(false),commit:expiresAt=>run(true,expiresAt),document,chosenRoute:()=>chosenRoute,submissions:()=>submissions,followupExecutions:()=>followupExecutions};
}
test('video recipe fills and verifies the form without ever clicking final confirmation', async()=>{
  const f=fixture();const result=await f.execute();assert.equal(result.submitted,false);assert.equal(result.status,'ready');assert.equal(f.submissions(),0);assert.equal(f.document.querySelector('#height').value,'110');assert.equal(f.document.querySelector('input[placeholder]').value,job.name);
});
for (const notificationControls of [false, true]) {
 test(`preparation and submission ignore ${notificationControls ? 'existing' : 'absent'} notification settings`,async()=>{
  const f=fixture({submit:true});
  const edit=[...f.document.querySelectorAll('button')].find(e=>e.textContent==='编辑');
  if (notificationControls) {
   edit.onclick=()=>{throw Error('notification settings must not be opened')};
   const notice=f.document.createElement('aside');
   notice.innerHTML='<h2>告警通知设置</h2><label><input type="checkbox" checked>邮件</label><label>告警频率<input type="number" value="15"></label><span>订阅人员</span><span>其他人员</span>';
   for (const input of notice.querySelectorAll('input')) {
    for (const event of ['click','input','change']) input.addEventListener(event,()=>{throw Error('notification settings must not be changed')});
   }
   f.document.body.append(notice);
  } else {
   edit.remove();f.document.querySelector('#subscriber').remove();
  }
  const result=await f.prepare();
  assert.equal(result.status,'ready');assert.equal(f.submissions(),0);
  assert.ok(!result.verified.some(label=>/通知|告警|订阅|短信|邮件/.test(label)));
  if (notificationControls) assert.equal(f.document.querySelector('#subscriber').textContent,'毛慧');
  assert.equal((await f.commit()).status,'submitted');assert.equal(f.submissions(),1);
 });
}
test('original route name is accepted when the platform omits its temporary copy suffix',async()=>{const f=fixture({baseRoute:true});assert.equal((await f.execute()).status,'ready');assert.equal(f.submissions(),0)});
test('only recognized FlightHub copy suffixes may change during submission', async()=>{
  for (const suffix of ['-副本(6)', '-副本(27)', '-副本（7）', '']) {
    const route=TEST_ROUTE+suffix;
    const f=fixture({submit:true,libraryRoute:route,selectedRoute:route,previewRoute:TEST_ROUTE});
    assert.equal((await f.prepare()).status,'ready');assert.equal(f.submissions(),0);
    // The platform may replace the copy number again before submission.
    f.document.querySelector('#selected-route').textContent=TEST_ROUTE+'-副本(100)';
    assert.equal((await f.commit()).status,'submitted');
    assert.equal(f.submissions(),1);
  }
});
test('submission rejects other routes and ambiguous selected prefix matches',async()=>{
  for (const route of ['南侧火点巡查航线', '备份-'+TEST_ROUTE, '东南火点巡查航线', '东南火点巡查航线（已验证）-副本(6)', '东南火点巡查航线（未验证）']) {
    const f=fixture();await f.execute();f.document.querySelector('#selected-route').textContent=route;
    await assert.rejects(f.commit(), /指定航线已变化/);assert.equal(f.submissions(),0);
  }
  const f=fixture();await f.execute();
  f.document.querySelector('#selected-route').innerHTML=`<span>${TEST_ROUTE}-副本(6)</span><span>${TEST_ROUTE}-副本(7)</span>`;
  await assert.rejects(f.commit(), /已选航线不唯一/);assert.equal(f.submissions(),0);
});
test('ambiguous routes, submission controls and rejected height values fail closed',async()=>{
  for(const options of [{ambiguous:true},{confirmOnly:true},{changedHeight:true}]) {const f=fixture(options); await assert.rejects(f.execute());assert.equal(f.submissions(),0)}
});

test('explicit submission accepts only a real mission and clicks exactly once after validation', async () => {
  validateSubmitJob({...job,type:'dji-submit',submit:true});
  assert.throws(() => validateSubmitJob({...job,type:'dji-submit',submit:true,route:''}));
  for (const change of [{submit:false}, {name:'司空填写演练-20260922-09'}, {eventId:'wrong'}, {type:'dji-prepare'}]) assert.throws(()=>validateSubmitJob({...job,type:'dji-submit',submit:true,...change}));
  const f=fixture({submit:true}); const receipt=await f.execute();
  assert.equal(f.submissions(),1); assert.equal(receipt.status,'submitted'); assert.equal(receipt.submitted,true);
});
test('submission receipt uses the unique plan row even when the device card repeats its name',async()=>{
  const f=fixture({submit:true,deviceCard:true,name:'手动巡查-20261011-14-7393d788'});
  assert.equal((await f.execute()).status,'submitted');
  assert.equal(f.submissions(),1);
});
test('device card alone and duplicate plan rows cannot confirm submission or cause a retry',async()=>{
  for(const receiptRows of [0,2]) {
    const f=fixture({submit:true,deviceCard:true,receiptRows,fastClock:true});
    await assert.rejects(f.execute(),/未收到可核对的计划列表回执/);
    assert.equal(f.submissions(),1);
  }
});
test('real FlightHub weather modal returns its device and wind reason without a second execution', async () => {
  for (const dialogDelay of [0, 50]) {
    const f=fixture({submit:true,dialogDelay,submissionDialog:`<div class="plan-app-ant-modal"><h2>提示</h2><div class="plan-app-ant-modal-body"><p>执行任务不满足天气阻飞设置中的作业要求，是否要继续执行</p><div>执行设备 泰州环境监测 因天气原因：<span>在线天气风速： 12.75m/s</span></div></div><footer><button>取消</button><button>执行</button></footer></div>`});
    await assert.rejects(f.execute(), error => {
      assert.match(error.message,/司空平台天气阻飞/);
      assert.match(error.message,/泰州环境监测/);
      assert.match(error.message,/在线天气风速： 12\.75m\/s/);
      assert.match(error.message,/未继续执行/);
      assert.doesNotMatch(error.message,/\n|未收到可核对/);
      return true;
    });
    assert.equal(f.submissions(),1);assert.equal(f.followupExecutions(),0);
  }
});
test('unknown follow-up confirmation reports its text without treating it as a submitted flight',async()=>{
  const f=fixture({submit:true,submissionDialog:'<div class="plan-app-ant-modal-body">设备存在告警，请核对后执行</div><button>执行</button>'});
  await assert.rejects(f.execute(),/司空平台要求人工确认：设备存在告警/);
  assert.equal(f.submissions(),1);assert.equal(f.followupExecutions(),0);
});
test('submission issue reader ignores hidden dialogs and other projects',()=>{
  const {window,document}=parseHTML('<div role="dialog" hidden><div class="plan-app-ant-modal-body">旧的天气阻飞提示</div></div><div role="dialog"><div class="plan-app-ant-modal-body">因天气原因：在线天气风速： 13.2m/s</div><button>执行</button></div>');
  window.HTMLElement.prototype.getClientRects=function(){return this.hasAttribute('hidden')?[]:[1]};
  const read=url=>runInNewContext(`(${readFlightSubmissionIssue.toString()})(${JSON.stringify(PLAN_URL)})`,{document,location:{href:url},getComputedStyle:()=>({visibility:'visible'})});
  assert.match(read(PLAN_URL+'/create-plan'),/13\.2m\/s/);
  assert.doesNotMatch(read(PLAN_URL+'/create-plan'),/旧的/);
  assert.equal(read('https://fh.dji.com/login'),null);
  assert.equal(read(PLAN_URL.replace('c7ea6bbc','aaaaaaaa')+'/create-plan'),null);
});
test('an existing weather modal stops submission before clicking the plan confirmation',async()=>{
  const f=fixture();await f.prepare();
  const dialog=f.document.createElement('div');dialog.setAttribute('role','dialog');dialog.innerHTML='<div class="plan-app-ant-modal-body">因天气原因：在线天气风速： 12.75m/s</div><button>执行</button>';
  f.document.body.append(dialog);
  await assert.rejects(f.commit(),/司空平台天气阻飞/);
  assert.equal(f.submissions(),0);
});
test('status polling recovers a matching draft weather reason without submitting or mixing another plan',async()=>{
  const {readFile}=await import('node:fs/promises');
  const worker=await readFile(new URL('../extension/src/service-worker.js',import.meta.url),'utf8');
  const source=worker.slice(worker.indexOf('async function watchFlight(job)'),worker.indexOf('async function syncDjiTasks(job)'));
  for(const name of [job.name,'其他计划']) {
    const {window,document}=parseHTML(`<input placeholder="请输入计划名称" value="${name}"><div role="dialog"><div class="plan-app-ant-modal-body">执行设备 泰州环境监测 因天气原因：在线天气风速： 12.75m/s</div><button>执行</button></div>`);
    window.HTMLElement.prototype.getClientRects=()=>[1];
    for(const element of document.querySelectorAll('*')) element.click=()=>{throw Error('read-only polling must not click')};
    const stored={[`flight-${job.eventId}`]:42,['flight-task-sync-tab']:43};
    const calls=[];
    const chrome={storage:{local:{get:async()=>({...stored})}},tabs:{query:async()=>[{id:43,status:'complete',url:PLAN_URL}],getInGroup:async id=>({id,status:'complete',url:id===42?PLAN_URL+'/create-plan':PLAN_URL})},debugger:{sendCommand:async(target,method,args)=>{
      if (method !== "Runtime.evaluate") return;
      calls.push(target.tabId);
      return {result:{value:target.tabId===42?runInNewContext(args.expression,{document,location:{href:PLAN_URL+'/create-plan'},getComputedStyle:()=>({visibility:'visible'})}):{url:PLAN_URL,name:job.name,status:'执行中'}}};
    }}};
    const released=[];
    const debuggerSession={acquire:async()=>true,release:async id=>released.push(id)};
    const execute=runInNewContext(`${source}; watchFlight`,{chrome,...workspaceBindings(chrome),debuggerSession,Date,JSON,PLAN_URL,planDraftGuard,readFlightSubmissionIssue,readFlightStatus,evaluationValue,evaluateBackgroundRead});
    if(name===job.name) {await assert.rejects(execute(job),/在线天气风速： 12\.75m\/s/);assert.deepEqual(calls,[42]);}
    else {const hold=await execute(job);assert.equal(hold.status,'waiting_for_draft');assert.equal(hold.eventId,job.eventId);assert.equal(hold.name,job.name);assert.match(hold.detail,/返回计划列表后/);assert.deepEqual(calls,[42]);}
    assert.deepEqual(released,calls);
  }
});
test('manual mission can submit while previews and invalid recipes cannot', async () => {
  const name='手动巡查-20260922-09-ab123456';
  validatePlanJob({...job,name}); validateSubmitJob({...job,type:'dji-submit',submit:true,name});
  const f=fixture({submit:true,name}); assert.equal((await f.execute()).status,'submitted');
  for(const options of [{changedHeight:true},{ambiguous:true},{name:'司空填写演练-20260922-09'}]) {
    const invalid=fixture({submit:true,...options}); await assert.rejects(invalid.execute()); assert.equal(invalid.submissions(),0);
  }
});

test('submit revalidates without silently overwriting user changes to the prepared plan',async()=>{
  const f=fixture(); await f.execute();
  f.document.querySelector('#height').value='60';
  await assert.rejects(f.commit(), /返航高度/);
  assert.equal(f.document.querySelector('#height').value,'60'); assert.equal(f.submissions(),0);
});
test('extension persists a submission claim before evaluation and refuses replay after a lost receipt', async()=>{
  const { readFile }=await import('node:fs/promises');
  const worker=await readFile(new URL('../extension/src/service-worker.js',import.meta.url),'utf8');
  const source=worker.slice(worker.indexOf('async function submitFlight(job)'),worker.indexOf('async function openPreparedFlight(job)'));
  const submittedJob={...job,type:'dji-submit',submit:true};
  for(const loseReceipt of [false,true]) {
    const stored={[`flight-${job.eventId}`]:42,[`flight-entry-${job.eventId}`]:{tabId:42,phase:'entered'},[`flight-review-${job.eventId}`]:{tabId:42,startedAt:Date.now()-31000,canceled:false}};let evaluations=0;
    const chrome={storage:{local:{get:async keys=>Object.fromEntries(keys.map(k=>[k,stored[k]])),set:async values=>Object.assign(stored,values)}},tabs:{getInGroup:async()=>({id:42,url:PLAN_URL+'/create-plan'}),update:async()=>{},sendMessage:async()=>({ok:true})},debugger:{attach:async()=>{},detach:async()=>{},sendCommand:async()=>{
      assert.ok(stored[`flight-submit-${job.eventId}`]);evaluations++;
      if(loseReceipt)throw Error('receipt lost');
      return {status:'submitted',submitted:true,name:job.name,url:PLAN_URL};
    }}};
    const debuggerSession={acquire:async tabId=>{await chrome.debugger.attach({tabId},'1.3');return true},release:async(tabId,attached)=>{if(attached)await chrome.debugger.detach({tabId})}};
    const execute=runInNewContext(`let capturing=false; ${source}; submitFlight`,{chrome,...workspaceBindings(chrome),debuggerSession,Date,JSON,PLAN_URL,PLAN_RECIPE,validateSubmitJob,findPlanForm,planDraftGuard,fillFlightPlan,readFlightSubmissionIssue,evaluationValue:v=>v});
    if(loseReceipt)await assert.rejects(execute(submittedJob),/receipt lost/);else await execute(submittedJob);
    await assert.rejects(execute(submittedJob),/禁止重复提交/);assert.equal(evaluations,1);
  }
});

test('a canceled browser review cannot reach the final confirmation', async()=>{
  const { readFile }=await import('node:fs/promises');
  const worker=await readFile(new URL('../extension/src/service-worker.js',import.meta.url),'utf8');
  const source=worker.slice(worker.indexOf('async function submitFlight(job)'),worker.indexOf('async function openPreparedFlight(job)'));
  const stored={
    [`flight-${job.eventId}`]:42,
    [`flight-entry-${job.eventId}`]:{tabId:42,phase:'entered'},
    [`flight-review-${job.eventId}`]:{tabId:42,startedAt:Date.now()-31000,canceled:true},
  };
  let evaluations=0;
  const chrome={
    storage:{local:{get:async keys=>Object.fromEntries(keys.map(k=>[k,stored[k]])),set:async values=>Object.assign(stored,values)}},
    tabs:{getInGroup:async()=>({id:42,url:PLAN_URL+'/create-plan'}),update:async()=>{},sendMessage:async()=>({ok:true})},
    debugger:{attach:async()=>{},detach:async()=>{},sendCommand:async()=>{evaluations++;throw Error('must not submit')}},
  };
  const debuggerSession={acquire:async tabId=>{await chrome.debugger.attach({tabId},'1.3');return true},release:async(tabId,attached)=>{if(attached)await chrome.debugger.detach({tabId})}};
  const execute=runInNewContext(`let capturing=false; ${source}; submitFlight`,{chrome,...workspaceBindings(chrome),debuggerSession,Date,JSON,PLAN_URL,PLAN_RECIPE,validateSubmitJob,findPlanForm,planDraftGuard,fillFlightPlan,readFlightSubmissionIssue,evaluationValue:v=>v});
  await assert.rejects(execute({...job,type:'dji-submit',submit:true}),/已取消/);
  assert.equal(evaluations,0);
});

test('a missing review panel does not block automatic final confirmation', async()=>{
  const { readFile }=await import('node:fs/promises');
  const worker=await readFile(new URL('../extension/src/service-worker.js',import.meta.url),'utf8');
  const source=worker.slice(worker.indexOf('async function submitFlight(job)'),worker.indexOf('async function openPreparedFlight(job)'));
  const stored={
    [`flight-${job.eventId}`]:42,
    [`flight-entry-${job.eventId}`]:{tabId:42,phase:'entered'},
    [`flight-review-${job.eventId}`]:{tabId:42,startedAt:Date.now()-31000,canceled:false},
  };
  let evaluations=0;
  const chrome={
    storage:{local:{get:async keys=>Object.fromEntries(keys.map(k=>[k,stored[k]])),set:async values=>Object.assign(stored,values)}},
    tabs:{getInGroup:async()=>({id:42,url:PLAN_URL+'/create-plan'}),update:async()=>{},sendMessage:async(_tab,message)=>({ok:message.type==='flight.review.close'})},
    debugger:{attach:async()=>{},detach:async()=>{},sendCommand:async()=>{evaluations++;return {status:'submitted',submitted:true,name:job.name,url:PLAN_URL}}},
  };
  const debuggerSession={acquire:async tabId=>{await chrome.debugger.attach({tabId},'1.3');return true},release:async(tabId,attached)=>{if(attached)await chrome.debugger.detach({tabId})}};
  const execute=runInNewContext(`let capturing=false; ${source}; submitFlight`,{chrome,...workspaceBindings(chrome),debuggerSession,Date,JSON,PLAN_URL,PLAN_RECIPE,validateSubmitJob,findPlanForm,planDraftGuard,fillFlightPlan,readFlightSubmissionIssue,evaluationValue:v=>v});
  await execute({...job,type:'dji-submit',submit:true});
  assert.equal(evaluations,1);
  assert.ok(stored[`flight-submit-${job.eventId}`]);
});

test('completed flight reads actual minute times, ignores planned times, and handles midnight', async () => {
  const name = '手动巡查-20260922-20-ba0c4948';
  for (const [date, start, end, expectedStart, expectedEnd] of [
    ['2026-09-22', '20:19', '20:40', '2026-09-22T20:19:00+08:00', '2026-09-22T20:40:00+08:00'],
    ['2026-09-22', '23:55', '00:16', '2026-09-22T23:55:00+08:00', '2026-09-23T00:16:00+08:00'],
    ['2026-09-22', '--', '--', null, null],
    ['2026-09-22', '20:19', '--', null, null],
    ['2026-09-22', '20:19', '20:19', null, null],
    ['2026-02-30', '20:19', '20:40', null, null],
    ['', '20:19', '20:40', null, null],
  ]) {
    const { window, document } = parseHTML(`<button role="tab">已结束</button><table><tr><td>${date} 今天</td></tr><tr><td><div class="duration-box"><div class="time-content"><div class="start-time">19:00</div><div class="end-time">19:50</div></div><div class="time-content"><div class="start-time">${start}</div><div class="end-time">${end}</div></div></div></td><td>${name}</td><td>执行成功 (9/9)</td></tr></table>`);
    window.HTMLElement.prototype.getClientRects = () => [1];
    const result = await runInNewContext(`(${readFlightStatus.toString()})(${JSON.stringify(name)},${JSON.stringify(PLAN_URL)})`, { document, location: { href: PLAN_URL }, setTimeout: fn => fn() });
    assert.equal(result.status, '执行成功');
    if (!expectedStart) assert.equal(result.flightTime, null);
    else {
      assert.equal(result.flightTime.startTime, Date.parse(expectedStart));
      assert.equal(result.flightTime.endTime, Date.parse(expectedEnd));
      assert.equal(result.flightTime.durationMs, 21 * 60000);
      assert.equal(result.flightTime.precision, 'minute');
      assert.equal(result.flightTime.source, 'dji-plan');
    }
  }
});

test('a finished row briefly appearing in both tabs does not lose its receipt', async () => {
  const { window, document } = parseHTML(`<button role="tab">未完成</button><button role="tab">已结束</button><table><tr><td>${job.name}</td><td>执行成功 (9/9)</td></tr></table>`);
  window.HTMLElement.prototype.getClientRects = () => [1];
  const result = await runInNewContext(`(${readFlightStatus.toString()})(${JSON.stringify(job.name)},${JSON.stringify(PLAN_URL)})`, { document, location: { href: PLAN_URL }, setTimeout: fn => fn() });
  assert.equal(result.status, '执行成功');
});

test('status lookup clears stale dates and finds a completed flight on the second page', async () => {
  const { window, document } = parseHTML(`<button role="tab">已结束</button><span class="ant-calendar-picker"><input placeholder="开始日期" value="2026-09-01"><i class="ant-calendar-picker-clear"></i></span><table><tbody></tbody></table><li class="ant-pagination-next" title="下一页"></li><li class="ant-pagination-prev" title="上一页" aria-disabled="true"></li>`);
  window.HTMLElement.prototype.getClientRects = () => [1];
  let page = 1, cleared = false;
  const next = document.querySelector('.ant-pagination-next'), previous = document.querySelector('.ant-pagination-prev');
  const render = () => {
    document.querySelector('tbody').innerHTML = `<tr><td><span>${page === 2 ? job.name : '其他计划'}</span></td><td><span>执行成功</span></td></tr>`;
    next.setAttribute('aria-disabled', String(page === 2)); previous.setAttribute('aria-disabled', String(page === 1));
  };
  next.onclick = () => { page++; render(); }; previous.onclick = () => { page--; render(); };
  document.querySelector('i').onclick = () => { document.querySelector('input').value = ''; cleared = true; };
  render();
  const run = () => runInNewContext(`(${readFlightStatus.toString()})(${JSON.stringify(job.name)},${JSON.stringify(PLAN_URL)})`, { document, location: { href: PLAN_URL }, setTimeout: fn => fn() });
  assert.equal((await run()).status, '执行成功'); assert.equal(cleared, true);
  assert.equal((await run()).status, '执行成功'); // retained last page resets correctly
});

test('status lookup refuses duplicate names across pages instead of releasing the task', async () => {
  const { window, document } = parseHTML(`<button role="tab">已结束</button><table><tbody></tbody></table><li class="ant-pagination-next" title="下一页"></li>`);
  window.HTMLElement.prototype.getClientRects = () => [1];
  const row = extra => `<tr><td><span>${job.name}</span></td><td><span>执行成功</span></td><td>${extra}</td></tr>`;
  document.querySelector('tbody').innerHTML = row('first');
  document.querySelector('li').onclick = () => { document.querySelector('tbody').innerHTML = row('second'); document.querySelector('li').setAttribute('aria-disabled', 'true'); };
  await assert.rejects(runInNewContext(`(${readFlightStatus.toString()})(${JSON.stringify(job.name)},${JSON.stringify(PLAN_URL)})`, { document, location: { href: PLAN_URL }, setTimeout: fn => fn() }), /不唯一/);
});

for (const placeholder of ['按航线或计划名搜索', '航线名称/计划名称']) test(`status search replaces stale term using ${placeholder}`, async () => {
  const { window, document } = parseHTML(`<button role="tab">已结束</button><input placeholder="${placeholder}" value="旧计划"><table><tbody></tbody></table>`);
  window.HTMLElement.prototype.getClientRects = () => [1];
  const input = document.querySelector('input');
  input.addEventListener('keydown', () => { document.querySelector('tbody').innerHTML = `<tr><td><span>${input.value}</span></td><td><span>执行成功</span></td></tr>`; });
  const result = await runInNewContext(`(${readFlightStatus.toString()})(${JSON.stringify(job.name)},${JSON.stringify(PLAN_URL)})`, { document, location: { href: PLAN_URL }, HTMLInputElement: window.HTMLInputElement, Event: window.Event, KeyboardEvent: window.Event, setTimeout: fn => fn() });
  assert.equal(input.value, job.name); assert.equal(result.status, '执行成功');
});

test('PM2.5-only automatic tasks prepare, submit once and remain readable', async()=>{
  const name='PM2.5超标巡查-20261027-10';
  validatePlanJob({...job,name});validateSubmitJob({...job,type:'dji-submit',submit:true,name});
  const f=fixture({submit:true,name,fastClock:true});
  assert.equal((await f.execute()).status,'submitted'); assert.equal(f.submissions(),1);
  const {window,document}=parseHTML(`<button role="tab">已结束</button><table><tr><td>${name}</td><td>执行成功</td></tr></table>`);
  window.HTMLElement.prototype.getClientRects=()=>[1];
  const value=await runInNewContext(`(${readFlightStatus.toString()})(${JSON.stringify(name)},${JSON.stringify(PLAN_URL)})`,{document,location:{href:PLAN_URL},setTimeout:fn=>fn()});
  assert.equal(value.status,'执行成功');
  for(const invalid of ['PM2x5超标巡查-20261027-10','PM2.5超标巡查-20261027-10-extra','司空填写演练-20261027-10']) {
    assert.throws(()=>validateSubmitJob({...job,type:'dji-submit',submit:true,name:invalid}));
  }
});
test('route library chooses smallest normalized prefix difference and rejects equal minima',async()=>{
  for(const candidates of [[TEST_ROUTE+'-副本(123)',TEST_ROUTE],[TEST_ROUTE+'-副本(123)',TEST_ROUTE+'-副本(1)']]) {
    const f=fixture({libraryRoutes:candidates,fastClock:true});
    assert.equal((await f.execute()).status,'ready');assert.equal(f.chosenRoute(),candidates[1]);assert.equal(f.submissions(),0);
  }
  for(const candidates of [[TEST_ROUTE+'-副本(1)',TEST_ROUTE+'-副本(2)'],[TEST_ROUTE,TEST_ROUTE]]) {
    const f=fixture({libraryRoutes:candidates,fastClock:true});
    await assert.rejects(f.execute(),/差异最小/);assert.equal(f.submissions(),0);
  }
});

// A blocked list must release the serial reader before the worker watchdog.
test('status lookup stops waiting before the background read watchdog', async () => {
  const { window, document } = parseHTML('<button role="tab">未完成</button><div aria-busy="true"></div>');
  window.HTMLElement.prototype.getClientRects = () => [1];
  let elapsed = 0;
  await assert.rejects(runInNewContext(`(${readFlightStatus.toString()})(${JSON.stringify(job.name)},${JSON.stringify(PLAN_URL)})`, {
    document, location: { href: PLAN_URL }, Date: { now: () => elapsed },
    setTimeout: (fn, ms) => { elapsed += ms; fn(); },
  }), /状态查询未完成/);
  assert.ok(elapsed > 0 && elapsed < 25000);
});

test('switches folder before choosing a same-name card and waits for its identity',async()=>{
 const f=fixture({folderTest:true});
 assert.equal((await f.prepare()).status,'ready');
 assert.equal(f.chosenRoute(),TEST_ROUTE);
 assert.equal(f.submissions(),0);
});
test('missing folder stops preparation without choosing the visible same-name route',async()=>{
 const f=fixture({folderTest:true,missingFolder:true,fastClock:true});
 await assert.rejects(f.prepare(),/文件夹.*超时/);
 assert.equal(f.chosenRoute(),null);
 assert.equal(f.submissions(),0);
});
test('folder selection ignores an existing selected route card outside the library',async()=>{
 const f=fixture({folderTest:true});
 f.document.querySelector('#selected-route').innerHTML=`<div class="component-plan-app-wayline-item"><span>${TEST_ROUTE}-副本(19)</span></div>`;
 assert.equal((await f.prepare()).status,'ready');
 assert.equal(f.chosenRoute(),TEST_ROUTE);
 assert.equal(f.submissions(),0);
});

test('automatic preparation accepts verified flight fields while still rejecting a missing safety check', async () => {
  const {readFile}=await import('node:fs/promises');
  const worker=await readFile(new URL('../extension/src/service-worker.js',import.meta.url),'utf8');
  const source=worker.slice(worker.indexOf('async function prepareFlight(job)'),worker.indexOf('async function submitFlight(job)'));
  const f=fixture();
  const filled=await f.prepare();
  for (const missing of [null,'选择设备','最低返航高度（相对机场）']) {
    const stored={};const messages=[];
    const result={...filled,verified:filled.verified.filter(label=>label!==missing)};
    const chrome={storage:{local:{get:async()=>({...stored}),set:async values=>Object.assign(stored,values)}},tabs:{
      create:async()=>({id:42,status:'complete',url:PLAN_URL}),
      getInGroup:async()=>({id:42,status:'complete',url:filled.url}),
      sendMessage:async(id,message)=>{messages.push(message);return {ok:true};},
    },debugger:{sendCommand:async (_target,_method,params)=>({result:{value:params.expression.startsWith('('+fillFlightPlan.toString())?result:true}})}};
    const execute=runInNewContext(`let capturing=false; ${source}; prepareFlight`,{
      chrome,...workspaceBindings(chrome),validatePlanJob,PLAN_URL,PLAN_RECIPE,findPlanEntry,findPlanForm,planDraftGuard,openPlanForm,fillFlightPlan,evaluationValue,
      debuggerSession:{acquire:async()=>true,release:async()=>{}},Date,JSON,
    });
    const task=execute({...job,autoSubmit:true});
    if(missing) {
      const review=await task; assert.equal(review.status,'review_required'); assert.match(review.detail,/核对面板字段未全部通过/);
      assert.ok(!messages.some(message=>message.type==='flight.review.verified'));
    } else {
      assert.equal((await task).status,'ready');
      assert.ok(messages.some(message=>message.type==='flight.review.verified'));
      assert.ok(stored[`flight-review-${job.eventId}`].startedAt>0);
    }
  }
});
test('transport errors cannot stand in for a structured pre-click receipt',async()=>{
  const { readFile }=await import('node:fs/promises');
  const worker=await readFile(new URL('../extension/src/service-worker.js',import.meta.url),'utf8');
  const source=worker.slice(worker.indexOf('async function submitFlight(job)'),worker.indexOf('async function openPreparedFlight(job)'));
  const submittedJob={...job,type:'dji-submit',submit:true};
  for(const error of ['Runtime.evaluate: Target closed','页面脚本执行失败','填写超时；未发送起飞请求']){
    const stored={[`flight-${job.eventId}`]:42,[`flight-entry-${job.eventId}`]:{tabId:42,phase:'entered'},[`flight-review-${job.eventId}`]:{tabId:42,startedAt:null,canceled:false}};
    const chrome={storage:{local:{get:async keys=>Object.fromEntries(keys.map(k=>[k,stored[k]])),set:async values=>Object.assign(stored,values)}},tabs:{getInGroup:async()=>({id:42,url:PLAN_URL+'/create-plan'}),update:async()=>{},sendMessage:async()=>({ok:true})},debugger:{attach:async()=>{},detach:async()=>{},sendCommand:async()=>{throw Error(error)}}};
    const execute=runInNewContext('let capturing=false; '+source+'; submitFlight',{chrome,...workspaceBindings(chrome),debuggerSession:{acquire:async()=>true,release:async()=>{}},Date,JSON,PLAN_URL,PLAN_RECIPE,validateSubmitJob,findPlanForm,planDraftGuard,fillFlightPlan,readFlightSubmissionIssue,evaluationValue,stepError});
    await assert.rejects(execute(submittedJob),e=>e.message===error);
  }
});

test('slow plan entry reuses its loading tab indefinitely and fills only after actionable form controls appear', async () => {
  const { readFile } = await import('node:fs/promises');
  const worker = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const source = worker.slice(worker.indexOf('async function prepareFlight(job)'), worker.indexOf('async function submitFlight(job)'));
  const { window, document } = parseHTML('<html><body><div>加载中</div></body></html>');
  window.HTMLElement.prototype.getClientRects = function () { return this.hidden ? [] : [1]; };
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const tab = { id: 42, status: 'loading', url: 'about:blank', pendingUrl: PLAN_URL, active: true };
  const stored = {};
  let now = 1000, creates = 0, clicks = 0, fills = 0;
  const clock = { now: () => now };
  const page = {
    location: { get href() { return tab.url; } }, document, Date: clock,
    getComputedStyle: () => ({ visibility: 'visible' }),
    setTimeout(callback, ms) { now += ms; document.querySelector('#ordinary').disabled = false; callback(); },
  };
  const chrome = {
    storage: { local: { get: async () => ({ ...stored }), set: async values => Object.assign(stored, values) } },
    tabs: { create: async () => { creates++; return tab; }, getInGroup: async () => tab,
      sendMessage: async () => { throw Error('unexpected review during prefill'); } },
    debugger: { sendCommand: async (_target, _method, params) => {
      if (params.expression.startsWith('(' + fillFlightPlan.toString())) {
        assert.equal(document.querySelector('#ordinary').disabled, false);
        fills++;
        return { result: { value: { name: job.name, status: 'ready', submitted: false, url: tab.url } } };
      }
      return { result: { value: await runInNewContext(params.expression, page) } };
    } },
  };
  const prepare = runInNewContext('let capturing=false; ' + source + '; prepareFlight', {
    chrome, ...workspaceBindings(chrome), validatePlanJob, PLAN_URL, PLAN_RECIPE, findPlanEntry, findPlanForm, planDraftGuard, openPlanForm, fillFlightPlan,
    evaluationValue, debuggerSession: { acquire: async () => true, release: async () => {} }, Date: clock,
  });
  const poll = () => prepare({ ...job, expiresAt: now + 180000 });
  const expectWaiting = async () => {
    const result = await poll();
    assert.equal(result.waitingForEntry, true);
    assert.equal(result.submitted, false);
    assert.equal(result.eventId, job.eventId);
    assert.equal(creates, 1);
    assert.equal(clicks, 0);
    assert.equal(fills, 0);
  };
  await expectWaiting();
  now += 24 * 3600 * 1000;
  await expectWaiting();
  Object.assign(tab, { url: PLAN_URL, pendingUrl: null, status: 'complete' });
  await expectWaiting();
  document.body.innerHTML = '<button disabled>新建计划</button>';
  const entry = document.querySelector('button');
  entry.onclick = () => {
    clicks++;
    tab.url = PLAN_URL + '/create-plan';
    document.body.innerHTML = '<section><input placeholder="请输入计划名称"><label>任务类型</label><button id="ordinary" disabled>普通任务</button><label>媒体存储位置</label></section>';
  };
  await expectWaiting();
  entry.disabled = false;
  entry.hidden = true;
  await expectWaiting();
  entry.hidden = false;
  assert.equal((await poll()).status, 'ready');
  assert.equal(clicks, 1);
  assert.equal(fills, 1);
  assert.equal(creates, 1);
  stored['flight-review-' + job.eventId] = { canceled: true };
  await assert.rejects(poll(), /取消/);
  delete stored['flight-review-' + job.eventId];
  stored['flight-submit-' + job.eventId] = { attemptedAt: now };
  await assert.rejects(poll(), /禁止重复/);
  delete stored['flight-submit-' + job.eventId];
  assert.match((await prepare({ ...job, expiresAt: now })).detail, /过期/);
  tab.url = 'https://fh.dji.com/login';
  assert.equal((await poll()).status, 'review_required');
  assert.equal(fills, 1);
});

test('after one entry click a slow form can expire without filling or confirming', async () => {
  let at = 0, clicks = 0;
  const location = { href: PLAN_URL };
  const { window, document } = parseHTML('<html><body><button>新建计划</button></body></html>');
  window.HTMLElement.prototype.getClientRects = () => [1];
  window.HTMLElement.prototype.scrollIntoView = () => {};
  document.querySelector('button').onclick = () => { clicks++; location.href += '/create-plan'; };
  const page = { location, document, Date: { now: () => at }, getComputedStyle: () => ({}),
    setTimeout(fn, ms) { at += ms; fn(); } };
  const open = (expires, mayEnter) => runInNewContext('(' + openPlanForm.toString() + ')(expected, name, expires, (' + findPlanEntry.toString() + '), (' + findPlanForm.toString() + '), eventId, mayEnter, (' + planDraftGuard.toString() + '))',
    { ...page, expected: PLAN_URL, name: job.name, expires, eventId: job.eventId, mayEnter });
  await assert.rejects(open(1000,true), /请求已过期/);
  assert.equal(at, 1000);
  assert.equal(clicks, 1);
  await assert.rejects(open(null,false), /司空预填加载超时：计划表单控件尚未就绪/);
  assert.equal(clicks, 1);
});

test('custom plan entry wrappers require one visible exact label and respect disabled ancestors', () => {
  const { window, document } = parseHTML('<html><body><div id="entry" aria-disabled="true"><span>新建计划</span></div><button>新建计划帮助</button></body></html>');
  window.HTMLElement.prototype.getClientRects = () => [1];
  const probe = () => runInNewContext('(' + findPlanEntry.toString() + ')(expected)',
    { location: { href: PLAN_URL }, expected: PLAN_URL, document, getComputedStyle: () => ({}) });
  const entry = document.getElementById('entry');
  let clicks = 0;
  entry.onclick = () => { clicks++; };
  assert.equal(probe(), null);
  entry.removeAttribute('aria-disabled');
  probe().click();
  assert.equal(clicks, 1);
  entry.insertAdjacentHTML('afterend', '<div>新建计划</div>');
  assert.throws(probe, /未唯一定位/);
  assert.equal(clicks, 1);
});

test('a preparation retry can fill only the original live draft after a worker restart', async () => {
  const { readFile } = await import('node:fs/promises');
  const worker = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const source = worker.slice(worker.indexOf('async function prepareFlight(job)'), worker.indexOf('async function submitFlight(job)'));
  for (const change of ['same', 'list', 'moved', 'closed', 'new document', 'new draft', 'operator clicked', 'storage lost']) {
    const tab = { id: 42, status: 'complete', url: PLAN_URL, active: true };
    const stored = {};
    let clicks = 0, fills = 0, creates = 0, inGroup = true;
    const listeners = new Map();
    const form = '<section><input placeholder="请输入计划名称"><label>任务类型</label><button>普通任务</button><label>媒体存储位置</label></section>';
    const page = { location: { get href() { return tab.url; } }, Date, getComputedStyle: () => ({ visibility: 'visible' }),
      addEventListener(type, fn) { listeners.set(type, fn); } };
    function load(html) {
      const { window, document } = parseHTML('<html><body>' + html + '</body></html>');
      window.HTMLElement.prototype.getClientRects = () => [1];
      window.HTMLElement.prototype.scrollIntoView = () => {};
      page.document = document;
    }
    load('<button>新建计划</button>');
    page.document.querySelector('button').onclick = () => {
      clicks++;
      assert.equal(stored['flight-entry-' + job.eventId].phase, 'entered');
      tab.url = PLAN_URL + '/create-plan';
      page.document.body.innerHTML = form;
    };
    const chrome = {
      storage: { local: { get: async () => ({ ...stored }), set: async values => Object.assign(stored, values) } },
      tabs: { create: async () => { creates++; return tab; }, getInGroup: async () => inGroup ? tab : null },
      debugger: { sendCommand: async (_target, _method, { expression }) => {
        if (expression.startsWith('(' + fillFlightPlan.toString())) {
          if (++fills === 1) throw Error('等待指定设备超时，已停止填写');
          return { result: { value: { name: job.name, status: 'ready', submitted: false, url: tab.url } } };
        }
        return { result: { value: await runInNewContext(expression, page) } };
      } },
    };
    const restart = () => runInNewContext('let capturing=false; ' + source + '; prepareFlight', {
      chrome, ...workspaceBindings(chrome), validatePlanJob, PLAN_URL, PLAN_RECIPE, findPlanEntry, findPlanForm, planDraftGuard, openPlanForm,
      fillFlightPlan, evaluationValue, debuggerSession: { acquire: async () => true, release: async () => {} },
    });
    assert.equal((await restart()(job)).status, 'waiting_for_form');
    if (change === 'list') tab.url = PLAN_URL;
    if (change === 'moved' || change === 'closed') inGroup = false;
    if (change === 'new document') load(form);
    if (change === 'new draft') {
      listeners.get('hashchange')({ oldURL: tab.url, newURL: PLAN_URL });
      listeners.get('hashchange')({ oldURL: PLAN_URL, newURL: tab.url });
      page.document.body.innerHTML = form;
    }
    if (change === 'operator clicked') {
      const button = page.document.createElement('button');
      button.textContent = '确定';
      page.document.body.append(button);
      const { window } = parseHTML('<body/>');
      const click = new window.Event('click', { bubbles: true });
      Object.defineProperty(click, 'isTrusted', { value: true });
      button.dispatchEvent(click);
    }
    if (change === 'storage lost') for (const key of Object.keys(stored)) delete stored[key];
    const expected = change === 'same' ? 'ready' : 'review_required';
    const resume = { ...job, resumingPreparation: true };
    const result = await restart()(resume);
    assert.equal(result.status, expected, change);
    assert.equal(clicks, 1, change);
    assert.equal(creates, 1, change);
    assert.equal(fills, change === 'same' ? 2 : 1, change);
    if (change !== 'same') {
      assert.equal(result.eventId, job.eventId);
      assert.ok(result.detail);
      inGroup = true;
      assert.equal((await restart()(resume)).status, 'review_required');
    }
  }
});

test('a failed first workspace acquisition can resume, but missing draft evidence still requires review', async () => {
  const { readFile } = await import('node:fs/promises');
  const worker = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const source = worker.slice(worker.indexOf('async function prepareFlight(job)'), worker.indexOf('async function submitFlight(job)'));
  const stored = {};
  let attempts = 0;
  const chrome = {
    storage: { local: { get: async () => structuredClone(stored), set: async values => Object.assign(stored, values) } },
    tabs: { create: async () => {
      if (++attempts === 1) throw new Error('司空工作页正被占用');
      return { id: 42, status: 'loading', url: PLAN_URL };
    } },
  };
  const restart = () => runInNewContext('let capturing=false; ' + source + '; prepareFlight', {
    chrome, ...workspaceBindings(chrome), validatePlanJob, PLAN_URL, debuggerSession: { release: async () => {} },
  });
  const resume = { ...job, resumingPreparation: true };
  await assert.rejects(restart()(job), /正被占用/);
  stored['flight-submit-' + job.eventId] = { attemptedAt: Date.now() };
  await assert.rejects(restart()(resume), /禁止重复填写/);
  delete stored['flight-submit-' + job.eventId];
  stored['flight-review-' + job.eventId] = { canceled: true };
  await assert.rejects(restart()(resume), /用户已取消/);
  delete stored['flight-review-' + job.eventId];
  assert.equal((await restart()(resume)).status, 'waiting_for_entry');
  assert.equal(stored['flight-entry-' + job.eventId].phase, 'waiting');
  delete stored['flight-entry-' + job.eventId];
  delete stored['flight-' + job.eventId];
  assert.equal((await restart()(resume)).status, 'review_required');
  assert.equal(attempts, 2);
});

test('legacy event tabs require a verified unopened list before entry', async () => {
  const { readFile } = await import('node:fs/promises');
  const worker = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const source = worker.slice(worker.indexOf('async function prepareFlight(job)'), worker.indexOf('async function submitFlight(job)'));
  for (const [legacyEntryUnopened, url, expected] of [
    [false, PLAN_URL, 'review_required'], [true, PLAN_URL + '/create-plan', 'review_required'],
    [true, PLAN_URL, 'waiting_for_entry'],
  ]) {
    const stored = { ['flight-' + job.eventId]: 42 };
    const chrome = {
      tabs: { getInGroup: async () => ({ id: 42, status: 'complete', url, active: true }) },
      storage: { local: { get: async () => ({ ...stored }), set: async values => Object.assign(stored, values) } },
      debugger: { sendCommand: async (_, __, { expression }) => {
        assert.ok(expression.startsWith('Boolean(')); return { result: { value: false } };
      } },
    };
    const prepare = runInNewContext('let capturing=false; ' + source + '; prepareFlight', {
      chrome, ...workspaceBindings(chrome), validatePlanJob, PLAN_URL, findPlanEntry, evaluationValue, debuggerSession: { acquire: async () => true, release: async () => {} },
    });
    assert.equal((await prepare({ ...job, resumingPreparation: true, legacyEntryUnopened })).status, expected);
  }
});

test('a draft moved during the final review cannot be submitted or focused', async () => {
  const { readFile } = await import('node:fs/promises');
  const worker = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const source = worker.slice(worker.indexOf('async function submitFlight(job)'), worker.indexOf('async function openAirinsRealtime(job)'));
  const tab = { id: 42, url: PLAN_URL + '/create-plan' };
  let inGroup = true;
  const stored = {
    ['flight-' + job.eventId]: tab.id,
    ['flight-entry-' + job.eventId]: { tabId: tab.id, phase: 'entered' },
    ['flight-review-' + job.eventId]: { tabId: tab.id, startedAt: 1000 },
  };
  const chrome = {
    tabs: { getInGroup: async () => inGroup ? tab : null },
    storage: { local: { get: async () => ({ ...stored }), set: async values => Object.assign(stored, values) } },
  };
  const { submitFlight, openPreparedFlight } = runInNewContext('let capturing=false; ' + source + '; ({submitFlight,openPreparedFlight})', {
    chrome, ...workspaceBindings(chrome), validateSubmitJob, PLAN_URL, Date: { now: () => 1100 },
    setTimeout(fn) { inGroup = false; fn(); }, debuggerSession: { release: async () => {} },
  });
  const refusal = await submitFlight({ ...job, type: 'dji-submit', submit: true });
  assert.equal(refusal.status, 'not_clicked');
  assert.match(refusal.detail, /核查原任务/);
  await assert.rejects(openPreparedFlight(job), /核查原任务/);
  assert.equal(stored['flight-submit-' + job.eventId], undefined);
});

test('preview, manual review and the next event share one tab; release respects operator edits and platform dialogs', async () => {
  const { readFile } = await import('node:fs/promises');
  const worker = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const source = worker.slice(worker.indexOf('async function prepareFlight(job)'), worker.indexOf('async function syncDjiTasks(job)'));
  const { window, document } = parseHTML('<html><body></body></html>');
  window.HTMLElement.prototype.getClientRects = () => [1];
  window.HTMLElement.prototype.scrollIntoView = () => {};
  const tab = { id: 54, url: PLAN_URL, status: 'complete', active: true, windowId: 1 };
  const stored = {};
  let creates = 0, entryClicks = 0, fills = 0, statusReads = 0;
  let currentJob = job;
  const renderList = () => {
    document.body.innerHTML = '<button>新建计划</button>';
    document.querySelector('button').onclick = () => {
      entryClicks++; tab.url = PLAN_URL + '/create-plan';
      document.body.innerHTML = '<section><input placeholder="请输入计划名称"><label>任务类型</label><button>普通任务</button><label>媒体存储位置</label></section>';
    };
  };
  renderList();
  const page = { document, getComputedStyle: () => ({ visibility: 'visible' }),
    location: { get href() { return tab.url; }, set hash(hash) {
      assert.equal(hash, '#/plan'); tab.url = PLAN_URL; renderList();
    } },
  };
  const chrome = {
    storage: { local: {
      get: async keys => keys === null ? { ...stored } : Object.fromEntries([keys].flat().map(k => [k, stored[k]])),
      set: async values => Object.assign(stored, values),
      remove: async keys => { for (const key of [keys].flat()) delete stored[key]; },
    } },
    tabs: { query: async () => creates ? [tab] : [], create: async () => { creates++; return tab; },
      sendMessage: async () => {}, getInGroup: async id => id === tab.id ? tab : null },
    debugger: { sendCommand: async ({ tabId }, _method, { expression }) => {
      assert.equal(tabId, tab.id);
      if (expression.startsWith('(' + fillFlightPlan.toString())) {
        fills++; document.querySelector('input').value = currentJob.name;
        return { result: { value: { status: 'ready', submitted: false, name: currentJob.name, url: tab.url } } };
      }
      if (expression.startsWith('(' + readFlightStatus.toString())) {
        statusReads++;
        return { result: { value: { url: tab.url, name: currentJob.name, status: '待执行' } } };
      }
      return { result: { value: await runInNewContext(expression, page) } };
    } },
  };
  const djiWorkspace = createDjiWorkspace(chrome, { refresh: async () => {} });
  const callbacks = runInNewContext('let capturing=false; ' + source + '; ({prepareFlight, watchFlight, releaseFlightWorkspace, releaseReturnedFlightWorkspace})', {
    chrome, djiWorkspace, eventFlightTab, retirePlanDraft, draftDisposition, matchesLegacyDraft, PLAN_URL, PLAN_RECIPE, validatePlanJob,
    findPlanEntry, findPlanForm, planDraftGuard, openPlanForm, fillFlightPlan, readFlightSubmissionIssue, readFlightStatus,
    evaluationValue, evaluateBackgroundRead: (api, id, params) => api.sendCommand({ tabId: id }, 'Runtime.evaluate', params),
    debuggerSession: { acquire: async () => true, release: async () => {} },
  });
  for (const [index, disposition] of ['finish preview', 'operator edit', 'weather dialog', 'returned to list', 'preview left list'].entries()) {
    const eventId = '00000000-0000-4000-8000-' + String(index + 1).padStart(12, '0');
    currentJob = { ...job, eventId, name: index && disposition !== 'preview left list' ? '手动巡查-20260922-09-ab123456' : '司空填写演练-20260922-09' };
    assert.equal((await callbacks.prepareFlight(currentJob)).eventId, eventId);
    assert.equal((await djiWorkspace.inspect()).key, eventId);
    const restart = createDjiWorkspace(chrome);
    await assert.rejects(restart.acquire({ role: 'weather', url: PLAN_URL.replace('#/plan', '#/team') }), /被占用/);
    assert.equal(await callbacks.releaseFlightWorkspace('other-event'), false);
    if (disposition === 'preview left list') {
      assert.equal(await callbacks.releaseReturnedFlightWorkspace(await djiWorkspace.inspect()), false);
      tab.url = PLAN_URL; renderList();
      assert.equal(await callbacks.releaseReturnedFlightWorkspace(await djiWorkspace.inspect()), true);
      assert.equal((await djiWorkspace.inspect()).role, 'idle');
    } else if (disposition === 'returned to list') {
      tab.url = PLAN_URL; renderList();
      assert.equal((await callbacks.watchFlight(currentJob)).status, '待执行');
      assert.equal(statusReads, 1);
    } else {
      if (disposition === 'operator edit') {
        const click = new window.Event('beforeinput', { bubbles: true });
        Object.defineProperty(click, 'isTrusted', { value: true });
        document.querySelector('input').dispatchEvent(click);
      }
      if (disposition === 'weather dialog') {
        document.body.insertAdjacentHTML('beforeend', '<div role="dialog">因天气原因，请确认执行</div>');
        await assert.rejects(callbacks.watchFlight(currentJob), /天气阻飞/);
      } else if (index) assert.equal((await callbacks.watchFlight(currentJob)).status, 'waiting_for_draft');
      const released = await callbacks.releaseFlightWorkspace(eventId);
      if (disposition === 'finish preview') assert.equal(released, true);
      else if (disposition === 'operator edit') {
        assert.equal(released, true);
        assert.equal((await djiWorkspace.inspect()).role, 'manual');
        assert.equal(tab.url, PLAN_URL + '/create-plan');
        tab.url = PLAN_URL; renderList();
        assert.equal((await djiWorkspace.inspect()).role, 'idle');
      } else {
        assert.equal(released, false);
        assert.equal(tab.url, PLAN_URL + '/create-plan');
        tab.url = PLAN_URL; renderList();
        assert.equal(await callbacks.releaseFlightWorkspace(eventId), true);
      }
      assert.equal(stored['flight-entry-' + eventId].phase, 'released');
    }
    assert.equal(tab.url, PLAN_URL);
    assert.equal(creates, 1);
    assert.equal(entryClicks, index + 1);
    assert.equal(fills, index + 1);
  }
});

test('a renamed live original and a missing document token are distinct from a confirmed replacement draft', () => {
  const { document } = parseHTML('<input placeholder="请输入计划名称" value="新建计划1">');
  const location = { href: PLAN_URL + '/create-plan' };
  const disposition = () => runInNewContext('(' + draftDisposition.toString() + ')(url, id, name)', {
    document, location, url: PLAN_URL, id: job.eventId, name: job.name,
  });
  assert.equal(disposition(), 'unknown');
  document.querySelector('input').value = '其他计划';
  assert.equal(disposition(), 'foreign');
  const guard = { eventId: job.eventId, valid: true, operatorTouched: true, check() {} };
  document[Symbol.for('taizhou.planDraft')] = guard;
  assert.equal(disposition(), 'operator');
  guard.replaced = true;
  assert.equal(disposition(), 'foreign');
});

test('missing or malformed click deadlines cannot authorize submission', async () => {
  for (const expiresAt of [undefined, null, 0, 1.5, '12345', Infinity]) {
    assert.throws(() => validateSubmitJob({ ...job, type: 'dji-submit', submit: true, expiresAt }));
  }
  const f = fixture({ fastClock: true });
  await f.prepare();
  await assert.rejects(f.commit(null), /期限已过/);
  assert.equal(f.submissions(), 0);
});

test('copied form markers cannot authorize a similar route, another dock or replacement cards', async () => {
  for (const [selector, value] of [
    ['#selected-route', TEST_ROUTE + '-测试区域'], ['#selected-device span:nth-child(2)', '泰州环境监测二号站'],
    ['#selected-device span:first-child', 'Dock 30'], ['#selected-device span:last-child', 'Matrice 4TD Plus'],
    ['#selected-route', null], ['#selected-device > div', null],
  ]) {
    const f = fixture({ folderTest: true, submit: true });
    await f.prepare();
    const node = f.document.querySelector(selector);
    if (value) node.textContent = value;
    else node.replaceWith(node.cloneNode(true));
    await assert.rejects(f.commit(), /变化/);
    assert.equal(f.submissions(), 0);
  }
});

test('a post-click question containing 取消 is an unresolved receipt', async () => {
  const f = fixture({ submit: true, fastClock: true, submissionDialog: '<p>是否取消任务？</p><button>取消</button>' });
  await assert.rejects(f.execute(), e => e.sent === true && /要求人工确认：是否取消任务/.test(e.message));
  assert.equal(f.submissions(), 1);
  assert.equal(f.followupExecutions(), 0);
});

test('empty dialogs and ambiguous weather or cancellation text never release a mission', async () => {
  for (const message of ['', '因天气原因，是否取消任务？', '在线天气风速已更新', '是否解除天气阻飞设置？']) {
    const f = fixture({ submit: true, fastClock: true, submissionDialog: '<p>' + message + '</p>' });
    await assert.rejects(f.execute(), e => e.sent === true && /要求人工确认/.test(e.message));
    assert.equal(f.submissions(), 1);
    assert.equal(f.followupExecutions(), 0);
  }
});

test('worker and serialized renderer enforce the same absolute deadline and live draft', async () => {
  const { readFile } = await import('node:fs/promises');
  const worker = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const source = worker.slice(worker.indexOf('async function submitFlight(job)'), worker.indexOf('async function openPreparedFlight(job)'));
  const start = Date.parse('2026-12-28T04:59:59.800+08:00');
  for (const scenario of ['valid', 'lost row', 'boundary', 'at deadline', 'debugger', 'storage', 'touched', 'dialog']) {
    let clock = start;
    const expiresAt = start + (scenario === 'boundary' ? 200 : scenario === 'at deadline' ? 600 : 100000);
    const f = fixture({ folderTest: true, submit: true });
    await f.prepare();
    const document = f.document;
    const location = { href: PLAN_URL + '/create-plan' };
    const guard = { eventId: job.eventId, valid: true, form: document.querySelector('#form'), check() {} };
    document[Symbol.for('taizhou.planDraft')] = guard;
    const stored = { ['flight-' + job.eventId]: 42, ['flight-entry-' + job.eventId]: { tabId: 42, phase: 'entered' },
      ['flight-review-' + job.eventId]: { startedAt: start - 31000, canceled: false } };
    const fakeDate = { now: () => clock };
    const clicks = [];
    document.querySelector('#confirm').onclick = () => {
      clicks.push(clock);
      if (scenario === 'lost row') return;
      location.href = PLAN_URL;
      document.body.innerHTML = '<table><tr><td><span>' + job.name + '</span></td></tr></table>';
    };
    const chrome = {
      storage: { local: { get: async () => stored, set: async values => {
        Object.assign(stored, values);
        if (scenario === 'storage') clock += 101000;
      } } },
      tabs: { getInGroup: async () => ({ id: 42, url: PLAN_URL + '/create-plan' }) },
      debugger: { sendCommand: async (_, op, { expression }) => {
        assert.equal(op, 'Runtime.evaluate');
        const value = await runInNewContext(expression, { document, location, Date: fakeDate,
          getComputedStyle: () => ({ visibility: 'visible' }), setTimeout: (fn, ms) => {
            clock += ms;
            if (scenario === 'touched') guard.operatorTouched = true;
            if (scenario === 'dialog' && clock === start + 600) {
              const dialog = document.createElement('div');
              dialog.setAttribute('role', 'dialog');
              dialog.textContent = '是否取消任务？';
              document.body.append(dialog);
            }
            fn();
          } });
        return { result: { value } };
      } },
    };
    const debuggerSession = { acquire: async () => { if (scenario === 'debugger') clock += 101000; return true; }, release: async () => {} };
    const execute = runInNewContext('let capturing=false; ' + source + '; submitFlight', { chrome, ...workspaceBindings(chrome),
      debuggerSession, Date: fakeDate, JSON, PLAN_URL, PLAN_RECIPE, validateSubmitJob, findPlanForm, planDraftGuard,
      fillFlightPlan, readFlightSubmissionIssue, evaluationValue });
    const request = { ...job, type: 'dji-submit', submit: true, expiresAt, folderPath: [{ id: 'folder-target', name: '日常巡逻航线' }] };
    if (scenario === 'lost row') {
      await assert.rejects(execute(request), /未收到可核对/);
      assert.equal(stored['flight-submit-' + job.eventId].clickedAt, start + 600);
      await assert.rejects(execute(request), /禁止重复提交/);
      assert.deepEqual(clicks, [start + 600]);
      continue;
    }
    const receipt = await execute(request);
    if (scenario === 'valid') {
      assert.equal(receipt.status, 'submitted', receipt.detail);
      assert.deepEqual(clicks, [start + 600]);
    } else {
      assert.equal(receipt.status, 'not_clicked', scenario);
      assert.equal(receipt.eventId, job.eventId);
      assert.equal(receipt.name, job.name);
      assert.match(receipt.detail, scenario === 'touched' ? /归属已变化/ : scenario === 'dialog' ? /要求人工确认/ : /期限已过/);
      assert.deepEqual(clicks, []);
    }
  }
});

test('only two complete FlightHub lists can report absence, never an unknown or conflicting row', async () => {
  for (const scenario of ['empty', 'other', 'unknown', 'conflict', 'single tab', 'stuck tab', 'blank', 'error', 'date filter']) {
    const { window, document } = parseHTML('<html><body><button role="tab">未完成</button><button role="tab">已结束</button><table><tbody></tbody></table></body></html>');
    window.HTMLElement.prototype.getClientRects = () => [1];
    if (scenario === 'single tab') document.querySelectorAll('button')[1].remove();
    if (scenario === 'error') document.body.insertAdjacentHTML('beforeend', '<div role="alert">登录失效</div>');
    if (scenario === 'date filter') document.body.insertAdjacentHTML('beforeend', '<input placeholder="结束日期" value="2026-12-01">');
    const tabs = [...document.querySelectorAll('button')];
    tabs.forEach((tab, index) => tab.onclick = () => {
      tabs.forEach(item => item.setAttribute('aria-selected', String(item === tab && scenario !== 'stuck tab')));
      let html = '<tr><td class="plan-app-ant-table-placeholder">暂无数据</td></tr>';
      if (scenario === 'blank') html = '';
      if (['unknown', 'conflict', 'other'].includes(scenario)) {
        const label = scenario === 'other' ? '其他任务' : job.name;
        const status = scenario === 'unknown' ? '未知状态' : index ? '执行成功' : '执行中';
        html = '<tr><td class="plan-name-wrapper">' + label + '</td><td>' + status + '</td></tr>';
      }
      document.querySelector('tbody').innerHTML = html;
    });
    const result = await runInNewContext('(' + readFlightStatus.toString() + ')(name,url)', {
      name: job.name, url: PLAN_URL, document, location: { href: PLAN_URL }, setTimeout: fn => fn(),
    });
    assert.equal(result.status, null, scenario);
    assert.equal(result.planAbsent, ['empty', 'other'].includes(scenario), scenario);
  }
});

test('expired automatic review leaves only an untouched original and rechecks the extension claim after list reads', async () => {
  const { readFile } = await import('node:fs/promises');
  const worker = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const source = worker.slice(worker.indexOf('async function watchFlight(job)'), worker.indexOf('async function syncDjiTasks(job)'));
  for (const scenario of ['expired', 'claimed', 'operator', 'renamed', 'lost guard', 'modal', 'ordinary', 'claim during read']) {
    const { window, document } = parseHTML('<html><body><input placeholder="请输入计划名称"></body></html>');
    window.HTMLElement.prototype.getClientRects = () => [1];
    document.querySelector('input').value = scenario === 'renamed' ? '其他计划' : job.name;
    if (scenario === 'modal') document.body.insertAdjacentHTML('beforeend', '<div role="dialog">请确认提交</div>');
    const tab = { id: 42, url: PLAN_URL + '/create-plan', status: 'complete' };
    const location = { get href() { return tab.url; }, set hash(value) { assert.equal(value, '#/plan'); tab.url = PLAN_URL; } };
    if (scenario !== 'lost guard') document[Symbol.for('taizhou.planDraft')] = {
      check() {}, name: job.name, eventId: job.eventId, clicked: true, entered: true, valid: true, operatorTouched: scenario === 'operator',
    };
    const claim = 'flight-submit-' + job.eventId;
    const stored = { ['flight-' + job.eventId]: tab.id, ['flight-entry-' + job.eventId]: { phase: 'review', tabId: tab.id } };
    if (scenario === 'claimed') stored[claim] = { attemptedAt: 1 };
    const chrome = {
      storage: { local: { get: async () => ({ ...stored }) } },
      tabs: { getInGroup: async () => tab },
      debugger: { sendCommand: async (_, __, { expression }) => ({ result: { value: runInNewContext(expression, {
        document, location, getComputedStyle: () => ({ visibility: 'visible' }),
      }) } }) },
    };
    const bindings = workspaceBindings(chrome);
    bindings.djiWorkspace.acquire = async () => tab;
    bindings.djiWorkspace.waitReady = async () => tab;
    const watch = runInNewContext(source + '; watchFlight', {
      chrome, ...bindings, PLAN_URL, planDraftGuard, readFlightSubmissionIssue, readFlightStatus, evaluationValue,
      debuggerSession: { acquire: async () => true, release: async () => {} },
      evaluateBackgroundRead: async () => {
        if (scenario === 'claim during read') stored[claim] = { attemptedAt: 1 };
        return { result: { value: { name: job.name, url: PLAN_URL, status: null, checkedBothLists: true, planAbsent: true } } };
      },
    });
    const request = { ...job, type: 'dji-status', expiredDraft: scenario !== 'ordinary' };
    if (scenario === 'modal') await assert.rejects(watch(request), /人工确认/);
    else assert.equal((await watch(request)).status, 'waiting_for_draft');
    if (scenario === 'expired' || scenario === 'claim during read') {
      assert.equal(tab.url, PLAN_URL);
      const receipt = await watch(request);
      assert.equal(receipt.noSubmissionClaim, scenario === 'expired');
      assert.equal(receipt.eventId, job.eventId);
    } else assert.equal(tab.url, PLAN_URL + '/create-plan', scenario);
  }
});

test('read-only reconciliation keeps conflicts, distinguishes API outages and recognizes explicit cancellation', async () => {
  const { window, document } = parseHTML('<button>未完成</button><button>已结束</button><table><tbody></tbody></table>');
  window.HTMLElement.prototype.getClientRects = () => [1];
  for (const scenario of ['执行中', '已取消', 'conflict', 'duplicate', 'missing', 'api error']) {
    [...document.querySelectorAll('button')].forEach((tab, index) => tab.onclick = () => {
      const status = index ? '执行成功' : scenario === '已取消' ? '已取消' : '执行中';
      const row = '<tr><td><span>' + job.name + '</span></td><td><span>' + status + '</span></td></tr>';
      document.querySelector('tbody').innerHTML = scenario === 'missing' || (index && scenario !== 'conflict') ? '' : scenario === 'duplicate' ? row + row : row;
    });
    const api = async () => {
      if (scenario === 'api error' || scenario === '已取消') throw Error('offline');
      return { endedTask: { status: '执行成功' } };
    };
    const result = await runInNewContext('(' + reconcileFlightStatus.toString() + ')(url,name,false,api,' + readFlightStatus.toString() + ')', {
      document, location: { href: PLAN_URL }, url: PLAN_URL, name: job.name, api, setTimeout: fn => fn(),
    });
    assert.equal(result.conflict, ['执行中', 'conflict', 'duplicate'].includes(scenario), scenario);
    if (scenario === '已取消') assert.equal(result.status, '已取消');
    if (scenario === 'api error') assert.equal(result.status, '执行中');
    if (scenario === 'missing') assert.equal(result.endedTask.status, '执行成功');
  }
});

test('watcher runs serialized lookup on original draft without navigating and refreshes only an available workspace', async () => {
  const { readFile } = await import('node:fs/promises');
  const worker = await readFile(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
  const source = worker.slice(worker.indexOf('async function watchFlight(job)'), worker.indexOf('async function syncDjiTasks(job)'));
  for (const draft of [true, false]) {
    const location = new URL(PLAN_URL + (draft ? '/create-plan' : ''));
    const tab = { id: 42, status: 'complete', url: location.href };
    const stored = { ['flight-submit-' + job.eventId]: { name: job.name, attemptedAt: 123, clickedAt: 456 } };
    if (draft) stored['flight-' + job.eventId] = 42;
    const chrome = { storage: { local: { get: async () => stored } }, tabs: { getInGroup: async () => tab },
      debugger: { sendCommand: async () => ({ result: { value: { foreign: false, issue: null } } }) } };
    const bindings = workspaceBindings(chrome);
    const refreshes = [];
    bindings.djiWorkspace.acquire = async options => { assert.equal(draft, false); refreshes.push(options.fresh); return tab; };
    const watch = runInNewContext(source + '; watchFlight', {
      chrome, ...bindings, PLAN_URL, readFlightSubmissionIssue, planDraftGuard, evaluationValue, readFlightStatus, readDjiTasks, reconcileFlightStatus,
      debuggerSession: { acquire: async () => true, release: async () => {} },
      evaluateBackgroundRead: async (_, id, { expression }) => ({ result: { value: await runInNewContext(expression, {
        location, localStorage: { getItem: () => 'fixture' }, URLSearchParams, AbortSignal,
        fetch: async (url, options) => {
          assert.equal(options.method, 'GET');
          return { ok: true, json: async () => ({ code: 0, data: { list: [], pagination: { page: 1, page_size: 50, total: 0 } } }) };
        },
      }) } }),
    });
    for (const checkDock of [false, true]) {
      const result = await watch({ ...job, type: 'dji-status', reconcile: true, checkDock });
      assert.equal(result.onDraft, draft);
      assert.equal(result.status, null);
      assert.equal(result.attemptedAt, 123);
      assert.equal(result.clickedAt, 456);
      assert.equal(result.eventId, job.eventId);
      assert.equal(result.apiUnavailable, false);
    }
    assert.deepEqual(refreshes, draft ? [] : [false, true]);
  }
});
