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
