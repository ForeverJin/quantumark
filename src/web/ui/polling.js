// 只在用户可见的页面增量刷新。录入中的表单和未变化的区域保留原 DOM。
function replaceSection(selector, html) {
  const element = document.querySelector(selector);
  if (!element) return;
  const next = document.createElement('template');
  next.innerHTML = html;
  const previous = [...element.childNodes];
  if (previous.length === next.content.childNodes.length &&
      previous.every((node,i) => node.isEqualNode(next.content.childNodes[i]))) return;
  const wrapper = element.querySelector('.table-wrap');
  const scrollLeft = wrapper?.scrollLeft;
  const scrollTop = wrapper?.scrollTop;
  const focus = document.activeElement;
  const oldFocus = element.contains(focus) ? focus : null;
  element.replaceChildren(next.content);
  if (wrapper) {
    const table = element.querySelector('.table-wrap');
    if (table) {
      table.scrollLeft = scrollLeft;
      table.scrollTop = scrollTop;
    }
  }
  if (oldFocus) {
    const replacement = oldFocus.id ? document.getElementById(oldFocus.id) :
      [...element.querySelectorAll('button, a')].find(node => node.isEqualNode(oldFocus));
    replacement?.focus({preventScroll:true});
  }
}

function runProgressHtml() {
  const jobs = S.overview?.jobs || [];
  const filter = S.runFilter;
  const selected = filter ? jobs.filter(j => String(j.id) === filter) : jobs;
  return liveProgress(selected) + deviceTransfers(selected, true);
}

function updateRunPanels() {
  replaceSection('[data-runs-content]', runsContentHtml(S.runsCache));
  replaceSection('[data-run-progress]', runProgressHtml());
  replaceSection('[data-run-push]', pushHistory());
}

// 手动刷新时复用正在编辑的输入控件，不持久化客户端路径、口令或其他临时输入。
function renderPreservingEdits() {
  const active = document.activeElement;
  const editing = document.querySelector('#qm-extensions [data-editing]')?.closest('section');
  const controls = [...document.querySelectorAll('.wrap input[id], .wrap textarea[id], .wrap select[id]')]
    .filter(el => !el.readOnly && el.type !== 'hidden' && (
      el.closest('.dm-form, #access-form:not([hidden])') ||
      (el.tagName === 'SELECT' ? el.selectedIndex !== Math.max(0, [...el.options].findIndex(o => o.defaultSelected))
        : el.type === 'checkbox' ? el.checked !== el.defaultChecked : el.value !== el.defaultValue)
    ));
  const accessOpen = document.querySelector('#access-form:not([hidden])');
  render();
  // 通知表单异步加载，保留正在编辑的整块区域及其事件监听器。
  if (editing) document.querySelector('#qm-extensions > section')?.replaceWith(editing);
  for (const el of controls) {
    const next = document.getElementById(el.id);
    if (!next || next === el || next.type !== el.type) continue;
    if (el.tagName === 'SELECT') {
      if (![...next.options].some(opt => opt.value === el.value)) continue;
      next.value = el.value;
    } else {
      next.replaceWith(el);
    }
  }
  if (accessOpen) {
    const form = document.getElementById('access-form');
    if (form) {
      form.hidden = false;
      const mode = document.getElementById('access-mode').value;
      form.querySelectorAll('[data-grant]').forEach(el => {
        el.hidden = !el.dataset.grant.split(' ').includes(mode);
      });
    }
  }
  document.querySelectorAll('[data-device-path]').forEach(updateDeviceAddress);
  if (active?.id) document.getElementById(active.id)?.focus({preventScroll:true});
}

document.addEventListener('input', event => {
  if (event.target.closest('#qm-extensions')) event.target.dataset.editing = 'true';
});

async function openLog(runId) {
  snapshotForms();
  clearInterval(S.log.timer);
  const log = S.log = {runId, offset:0, timer:null, text:''};
  syncUrl('runs');
  try {
    await Promise.all([loadRuns(), loadRunTransfers()]);
    if (S.log !== log || S.view !== 'runs') return;
    await pollLog();
  } catch (e) {
    if (S.csrf) toast(e.message, true);
  }
  if (S.log !== log || S.view !== 'runs' || !S.csrf) return;
  render();
  document.getElementById('log-box')?.closest('.panel')?.scrollIntoView({block:'start'});
  if (!log.done) log.timer = setInterval(pollLog, 3000);
}

async function pollLog() {
  const log = S.log;
  if (!log.runId || log.pending || S.view !== 'runs' || document.hidden) return;
  log.pending = true;
  try {
    const res = await api(`/runs/${log.runId}/log?offset=${log.offset}`);
    if (S.log !== log || S.view !== 'runs') return;
    log.offset = res.offset;
    if (res.text) {
      log.text += res.text;
      if (typeof syncLogDom === 'function') syncLogDom();
      else {
        const box = document.getElementById('log-box');
        if (box) box.append(document.createTextNode(res.text));
      }
    }
    const run = S.runsCache.find(r => String(r.id) === String(log.runId));
    if (res.eof && run && !['running','queued'].includes(run.status)) {
      clearInterval(log.timer);
      log.done = true;
      log.timer = null;
    }
  } catch (e) { /* 保留已经读到的内容，下轮重试。 */ }
  finally { log.pending = false; }
}

async function loadRuns() {
  const filter = S.runFilter;
  const q = filter ? `?job_id=${filter}&limit=100` : '?limit=100';
  const res = await api('/runs' + q);
  if (S.csrf && filter === S.runFilter) S.runsCache = res.items || [];
}

async function loadRunTransfers() {
  const [overview, devices] = await Promise.all([api('/overview?transfers=true'),api('/devices')]);
  if (!S.csrf || S.view !== 'runs') return;
  S.devices = devices;
  S.overview = overview;
}

async function refreshRunsIfActive() {
  if (!S.csrf || document.hidden || S.view !== 'runs' || S.busy.loadRuns || S.busy.refresh || S.busy.reloadRuns) return;
  S.busy.loadRuns = true;
  try {
    await Promise.all([loadRuns(), loadRunTransfers()]);
    if (S.view !== 'runs' || !S.csrf) return;
    updateRunPanels();
  } catch (e) { /* 保留上次结果，下次轮询再试。 */ }
  finally { S.busy.loadRuns = false; }
}

async function refreshDashboardIfActive() {
  if (!S.csrf || S.view !== 'dashboard' || document.hidden || S.busy.overview || S.busy.refresh) return;
  S.busy.overview = true;
  try {
    const ov = await api('/overview?transfers=true');
    if (!S.csrf || S.view !== 'dashboard' || S.busy.refresh) return;
    const last = S.overview;
    S.overview = ov;
    if (!document.querySelector('[data-dashboard]')) return;
    if (!!ov.jobs.length !== !!last?.jobs.length || ov.destinations !== last?.destinations) {
      await loadAll();
      if (S.csrf && S.view === 'dashboard') render();
      return;
    }
    if (JSON.stringify(last) !== JSON.stringify(ov)) {
      for (const [key,html] of Object.entries(dashboardParts())) {
        replaceSection(`[data-dashboard="${key}"]`,html);
      }
    }
  } catch (e) { /* 服务不可用时保留旧数据，401 由 api 处理。 */ }
  finally { S.busy.overview = false; }
}

async function refreshFileProgress() {
  if (!document.querySelector('[data-file-progress]')) return;
  const session = S.csrf;
  try {
    const rows = await api('/devices/progress');
    if (session !== S.csrf) return;
    for (const node of document.querySelectorAll('[data-file-progress]')) {
      node.innerHTML = fileProgressHtml(rows[node.dataset.fileProgress]);
    }
  } catch { /* 下轮重试，保留正在编辑的目录。 */ }
}

async function pollActiveView() {
  if (!S.csrf || document.hidden) return;
  const view = S.view;
  if (view === 'runs') await refreshRunsIfActive();
  else if (view === 'dashboard') await refreshDashboardIfActive();
  else if (view === 'devices' || view === 'jobs') await refreshFileProgress();
  if (!S.csrf || S.view !== view) return;
  replaceSection('.header-meta', serviceBadge());
  const until = S.overview?.cooldown_until;
  replaceSection('[data-cooldown]',until ? `<div class="warnbox">风控冷却至 ${esc(until)}</div>` : '');
  startRunsPolling();
}

function startRunsPolling() {
  clearTimeout(S.runsTimer);
  S.runsTimer = null;
  if (!S.csrf || document.hidden || !['runs','dashboard','devices','jobs'].includes(S.view)) return;
  if (['devices','jobs'].includes(S.view)) {
    if (document.querySelector('[data-file-progress]')) S.runsTimer = setTimeout(pollActiveView, 5000);
    return;
  }
  const active = S.overview?.jobs.some(j => j.running) || (S.view === 'runs' && S.runsCache.some(r => r.status === 'running'));
  S.runsTimer = setTimeout(pollActiveView, active ? 3000 : 20000);
}

document.addEventListener('visibilitychange', () => {
  clearTimeout(S.runsTimer);
  clearTimeout(S.transferRefresh);
  if (!S.csrf || document.hidden) return;
  if (['dashboard','runs','devices','jobs'].includes(S.view)) pollActiveView();
  if (S.view === 'runs' && !S.log.done) pollLog();
  if (S.view === 'restore' && S.restore.log.timer) pollRestoreLog();
});
