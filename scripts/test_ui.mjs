// 在隔离环境中运行前端原始脚本，既不连接真实 API，也不依赖 DOM 模拟库。
// node --test scripts/test_ui.mjs
import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import vm from 'node:vm';

const ui = new URL('../src/web/ui/', import.meta.url);
const read = name => readFileSync(new URL(name, ui), 'utf8');
const scripts = [...read('index.html').matchAll(/src="\/static\/([\w.-]+\.js)"/g)]
  .map(([,name]) => new vm.Script(read(name), {filename:name}));

function fixture() {
  const timers = [];
  const ctx = vm.createContext({
    document: {hidden:false, getElementById:()=>null, querySelector:()=>null, addEventListener(){}},
    window: {addEventListener(){}},
    location: new URL('http://localhost:5173/'),
    URL,
    // 暂停在初始登录检查，各测试自行填入运行状态。
    fetch: () => new Promise(() => {}),
    setTimeout: (fn,ms) => { timers.push(ms); return timers.length; },
    clearTimeout() {}, clearInterval() {},
  });
  for (const script of scripts) script.runInContext(ctx);
  const {S} = ctx.window.QM;
  S.overview = {jobs:[], destinations:0, trend:[], operations:true, health_days:7};
  S.csrf = 'test';
  return {ctx, S, timers};
}

test('设备换钥等待首次报到时保留最近心跳并区分超时', () => {
  const {ctx} = fixture();
  const device = {enabled:true, paired:true, online:true, seen:'00:00:01', awaiting_first_poll:true};
  assert.equal(ctx.dmStatus(device), '等待新脚本报到');
  assert.equal(ctx.dmStatus({...device, online:false}), '离线 · 等待新脚本报到');
  assert.equal(ctx.dmStatus({...device, seen:null, online:false}), '等待连接');
  assert.equal(ctx.dmStatus({...device, awaiting_first_poll:false}), '在线');
  assert.equal(ctx.dmStatus({...device, paired:false}), '待安装');
});

test('空仪表盘按配置阶段引导，不展示无数据的图表和筛选器', () => {
  const {ctx, S} = fixture();
  assert.match(ctx.viewDashboard(), /连接云端目的地/);
  assert.doesNotMatch(ctx.viewDashboard(), /容量分布|近 7 天备份趋势/);
  assert.doesNotMatch(ctx.viewJobs(), /data-task-filter/);
  S.dests = [{id:1,root:'/backup'}];
  assert.match(ctx.viewDashboard(), /创建第一个备份任务/);
  S.destForm = {name:'主备份',root:'/backup',address:''};
  assert.match(ctx.viewDests(), /id="d-token"/);
  assert.match(ctx.viewSettings(), /id="qm-extensions"/);
});

test('按照服务端的健康天数、当日汇总和上一轮结果展示待关注任务', () => {
  const {ctx, S} = fixture();
  S.overview.health_days = 14;
  S.overview.trend = [{date:'2026-12-22',success:2,failed:1,uploaded_bytes:2048}];
  S.overview.jobs.push({
    id:1, name:'<任务>', enabled:true, kind:'archive', created_at:1,
    last_run:{id:4,status:'partial',error:'<错误>'},
  });
  const html = ctx.viewDashboard();
  assert.match(html, /超过 14 天未成功/);
  assert.match(html, /12\/22/);
  assert.match(html, /2.0 KiB/);
  assert.match(html, /部分失败/);
  assert.match(html, /&lt;错误&gt;/);
  assert.doesNotMatch(html, /<任务>|<错误>/);
  S.overview.jobs[0].enabled = false;
  assert.doesNotMatch(ctx.viewDashboard(), /超过 14 天未成功/);
});

test('电脑、中转、云端独立统计，日志页与仪表盘均可查看计划进度', () => {
  const {ctx, S} = fixture();
  const job = {
    id:1, name:'设备备份', enabled:true, kind:'mirror', options:{inbound:{}},
    running:true, last_run:{id:1,status:'running'},
    progress:{speed_bps:1024,eta_seconds:120,total_files:4,processed_files:3,pending_files:1,pending_bytes:500},
    devices:[{name:'laptop',files:3,bytes:300}], inbox:{devices:{laptop:{files:1,bytes:500}}},
  };
  S.overview.jobs.push(job);
  S.jobs.push(job);
  for (const html of [ctx.viewDashboard(),ctx.viewRuns()]) {
    assert.match(html, /写入 CD2/);
    assert.match(html, /1.0 KiB\/s/);
    assert.match(html, /约 2 分钟/);
    assert.match(html, /laptop/);
    assert.match(html, /3 个 · 300 B/);
    assert.match(html, /1 个 · 500 B/);
  }
  S.runFilter = '2';
  assert.doesNotMatch(ctx.viewRuns(), /laptop/);
  job.drilling = true;
  assert.match(ctx.viewJobs(), /data-qm-drill="1"\s*>查看演练/);
  assert.match(ctx.viewJobs(), /data-qm-preview="1" disabled/);
  assert.doesNotMatch(ctx.viewDashboard(), /写入 CD2/);
});

test('轮询依据活动状态调节间隔，隐藏页和其他页停止轮询', () => {
  const {ctx, S, timers} = fixture();
  ctx.startRunsPolling();
  S.overview.jobs.push({running:true});
  ctx.startRunsPolling();
  ctx.document.hidden = true;
  ctx.startRunsPolling();
  S.view = 'jobs';
  ctx.document.hidden = false;
  ctx.startRunsPolling();
  assert.deepEqual(timers, [20000,3000]);
});

test('切换日志后旧请求晚到时不会覆盖新日志或偏移', async () => {
  const {ctx, S} = fixture();
  S.view = 'runs';
  S.log = {runId:1, offset:0, text:''};
  let finish;
  ctx.api = () => new Promise(resolve => { finish = resolve; });
  const old = ctx.pollLog();
  S.log = {runId:2, offset:3, text:'new'};
  finish({offset:99,text:'old'});
  await old;
  assert.equal(S.log.text,'new');
  assert.equal(S.log.offset,3);
});

test('手动刷新保留设备目录和输入焦点，不把目录草稿写入应用状态', () => {
  const {ctx,S} = fixture();
  let focused = false;
  const original = {
    id:'dm-source', type:'text', tagName:'INPUT', value:'/demo/photos',
    closest:()=>true, focus:()=>{ focused = true; },
  };
  let current = original;
  ctx.document.activeElement = original;
  ctx.document.querySelectorAll = selector => selector.startsWith('.wrap') ? [current] : [];
  ctx.document.getElementById = id => id === original.id ? current : null;
  ctx.render = () => {
    current = {type:'text',value:'',replaceWith(el) { current = el; }};
  };
  ctx.renderPreservingEdits();
  assert.equal(current.value,'/demo/photos');
  assert.equal(focused,true);
  assert.equal(JSON.stringify(S).includes('/demo/photos'),false);
});

test('可见目录刷新单文件投递进度，转义文件名并区分投递与上云', () => {
  const {ctx, S, timers} = fixture();
  S.view = 'devices';
  ctx.document.querySelector = selector => selector === '[data-file-progress]' ? {} : null;
  ctx.startRunsPolling();
  assert.deepEqual(timers, [5000]);
  const row = {name:'<视频>.mp4',phase:'copying',done:6*2**30,size:10*2**30,speed:2**20};
  const html = ctx.fileProgressHtml(row);
  assert.match(html, /&lt;视频&gt;/);
  assert.match(html, /6.0 GiB \/ 10.0 GiB/);
  assert.match(html, /1.0 MiB\/s/);
  assert.match(ctx.fileProgressHtml({...row, phase:'queued'}), /等待上云/);
});

test('近 7 天趋势用点阵展示成功与失败，超量按比例缩放且不溢出', () => {
  const {ctx} = fixture();
  const render = trend => {
    ctx.trendDays = trend;
    return vm.runInContext('backupTrend(trendDays)', ctx);
  };
  const days = [
    {date:'2026-12-20',success:24,failed:0,uploaded_bytes:0},
    {date:'2026-12-21',success:26,failed:0,uploaded_bytes:0},
    {date:'2026-12-22',success:18,failed:6,uploaded_bytes:0},
    {date:'2026-12-23',success:13,failed:4,uploaded_bytes:0},
    {date:'2026-12-24',success:25,failed:5,uploaded_bytes:0},
    {date:'2026-12-25',success:0,failed:0,uploaded_bytes:0},
    {date:'2026-12-26',success:95,failed:25,uploaded_bytes:1024},
  ];
  const html = render(days);
  assert.doesNotMatch(html, /day-track/);
  const items = [...html.matchAll(/<li[\s\S]*?<\/li>/g)].map(m => m[0]);
  assert.equal(items.length, 7);
  for (const d of days.slice(0, 6)) {
    const li = items[days.indexOf(d)];
    assert.equal((li.match(/<i /g) || []).length, 32);
    assert.equal((li.match(/class="ok"/g) || []).length, d.success);
    assert.equal((li.match(/class="bad"/g) || []).length, d.failed);
  }
  const scaled = items[6];
  assert.equal((scaled.match(/<i /g) || []).length, 32);
  assert.ok((scaled.match(/class="ok"/g) || []).length + (scaled.match(/class="bad"/g) || []).length <= 32);
  assert.match(scaled, /成功 95 次 · 失败或部分失败 25 次 · 上传 1.0 KiB · 每点约 3.8 次/);
});

test('仪表盘 KPI 矩阵按真实汇总渲染并转义最近成功任务名', () => {
  const {ctx, S} = fixture();
  S.overview.destinations = 2;
  S.overview.trend = [{date:'2026-12-22',success:3,failed:1,uploaded_bytes:1024}];
  S.overview.jobs.push(
    {id:1, name:'<img src=x>', enabled:true, kind:'mirror', created_at:1,
      last_success_at:Date.now()/1000 - 3600, devices:[{name:'mac',files:2,bytes:100}], inbox:{devices:{}}},
    {id:2, name:'停用任务', enabled:false, kind:'archive', created_at:1},
  );
  const html = ctx.viewDashboard();
  assert.match(html, /class="kpi-matrix"/);
  assert.match(html, /启用调度项/);
  assert.match(html, /中转待上传/);
  assert.match(html, /<small>个文件<\/small>/);
  assert.doesNotMatch(html, /<img src=x>/);
  assert.match(html, /&lt;img src=x&gt;/);
  const distBar = vm.runInContext('capacityBar([{name:"中转",weight:2,detail:"",basis:""},{name:"云端",weight:8,detail:"",basis:"",cloud:true}],null,null,"分布",true)', ctx);
  assert.doesNotMatch(distBar, /db-compare/);
  assert.match(distBar, /cloud-share/);
});

test('MCP 云盘下载默认关闭，密钥列表区分仅浏览和可下载', () => {
  const {ctx, S} = fixture();
  S.dests = [{id:1,name:'云端',root:'/盘'}];
  S.accessKeys = [false,true].map(download=>({
    name:'测试',suffix:'1234',grant:{
      mode:'managed',device_ids:[],permissions:[],
      cloud:{destination_id:1,roots:['/盘/视频'],...(download?{download}: {})}
    }
  }));
  const html = ctx.viewAccessKeys();
  assert.match(html, /<input type="checkbox" id="access-cloud-download">/);
  assert.match(html, /云盘仅浏览 · 云端/);
  assert.match(html, /云盘浏览和下载 · 云端/);
});

test('运行记录隐藏成功空跑，保留上传、清理和异常记录', () => {
  const {ctx} = fixture();
  const run = (id, status, stats = {}) => ({id, job_id:17, job_name:'多设备备份', status,
    started_at_text:'2027-01-01 12:00:00', trigger:'schedule', stats});
  const rows = [
    run(420, 'success', {uploaded:0, uploaded_bytes:0, deleted:0, local_deleted:0}),
    run(419, 'success', {uploaded:0, uploaded_bytes:0}),
    run(418, 'success', {uploaded:2, uploaded_bytes:1024}),
    run(417, 'success', {uploaded:0, uploaded_bytes:0, deleted:1}),
    run(416, 'failed', {uploaded:0, uploaded_bytes:0}),
    run(415, 'running'),
  ];
  const html = ctx.runsContentHtml(rows);
  assert.doesNotMatch(html, /#420|#419/);
  for (const id of [418,417,416,415]) assert.match(html, new RegExp(`#${id}`));
  assert.match(ctx.runsContentHtml([rows[0]]), /暂无符合显示条件的记录/);
  assert.doesNotMatch(ctx.runsContentHtml([]), /data-runs-table/);
});

test('云盘独立授权上传目录，覆盖默认关闭并转义上传目录名', () => {
  const {ctx,S} = fixture();
  S.accessKeys = [{name:'上传',suffix:'7654',grant:{mode:'managed',device_ids:[],permissions:[],
    cloud:{destination_id:1,roots:[],upload_roots:['/盘/<归档>']}}}];
  const html=ctx.viewAccessKeys();
  assert.match(html, /id="access-upload-roots"/);
  assert.match(html, /<input type="checkbox" id="access-cloud-overwrite">/);
  assert.match(html, /云盘仅上传/);
  assert.match(html, /允许上传（冲突另存）/);
  assert.match(html, /盘\/&lt;归档&gt;/);
  assert.doesNotMatch(html, /<归档>/);
});
