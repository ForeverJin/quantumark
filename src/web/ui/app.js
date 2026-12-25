// 备份管理器前端：原生 JS，无构建步骤。
// 约定：所有请求都带 X-QM-CSRF；401 统一回到登录页。

const S = {
  csrf: null,
  setupRequired: false,
  view: 'dashboard',
  jobs: [], taskFilter: {}, taskOpen: new Map(),
  dests: [],
  overview: null,
  policy: null,
  accessKeys: [],
  devices: {items: []}, deviceId: null, deviceEdit: null,
  jobForm: null,
  destForm: null,
  probe: null,
  selftest: null,
  createdToken: null,
  ageKey: null,
  runFilter: '',
  runsCache: [],
  runsTimer: null,
  log: { runId: null, offset: 0, timer: null, text: '' },
  preview: null,
  localPick: null,
  error: null,
  online: true,
  busy: Object.create(null),
  // 只留在内存里，绝不写入 sessionStorage / 日志。
  jobDraftSecrets: Object.create(null),
  destDraftSecrets: Object.create(null),
  // source: 全局入站源（投递目录 + 默认参数）；form: 新建/编辑备份计划的表单草稿
  inbound: { items: [], detail: null, focusJob: null, timer: null, source: null, form: null, plan: null, drafts: new Map() },
  restore: createDefaultRestoreState(),
  restoreSecrets: createDefaultRestoreSecrets(),
  restoreTimer: null,
};

function createDefaultRestoreState() {
  return {
    mode: 'direct',
    destination_id: '',
    address: '',
    root: '',
    user: '',
    inspect: null,
    inspectError: null,
    importConfig: true,
    applyPolicy: true,
    // 换机迁移：清单里每个任务在新机器上的源目录
    jobRemap: [],
    remapSources: true,
    remapMysql: true,
    saveMysqlPassword: true,
    planItems: [],
    nextItemId: 1,
    mysql: { host: '127.0.0.1', port: 3306, user: 'root', testResult: null, testError: null },
    remotePick: null,
    runs: [],
    enablePanel: null,
    log: { restoreId: null, offset: 0, timer: null, text: '' },
  };
}

function createDefaultRestoreSecrets() {
  return { token: '', password: '', mysql_password: '', age_identity: '' };
}

const app = document.getElementById('app');
const UI_STATE_KEY = 'quantumark_ui_state_v1';

function brandMark() {
  return `<span class="brand__mark" aria-hidden="true">
    <svg viewBox="0 0 36 36" fill="none">
      <path fill="#c39aff" d="M18 1 35 10 18 19 1 10Z"/>
      <path fill="#9260ec" d="M1 15 18 24 35 15V22L18 31 1 22Z"/>
      <path fill="#fff" d="m20 24 7-4 8 13h-9Z"/>
    </svg>
  </span>`;
}

function navIcon(name) {
  return `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${NAV_ICONS[name] || ''}</svg>`;
}

// ---------- 工具 ----------

function esc(v) {
  return String(v == null ? '' : v).replace(/[&<>"']/g, (c) => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;',
  })[c]);
}

function toast(msg, bad) {
  const t = document.getElementById('toast');
  t.textContent = msg;
  t.className = 'toast show' + (bad ? ' bad' : '');
  clearTimeout(S._toastTimer);
  S._toastTimer = setTimeout(() => { t.className = 'toast'; }, 3800);
}

function fmtBytes(n) {
  n = Number(n || 0);
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let i = 0, v = n;
  while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
  return i === 0 ? n + ' B' : v.toFixed(1) + ' ' + units[i];
}

function fmtTime(ts) {
  if (!ts) return '—';
  const d = new Date(ts * 1000);
  const p = (x) => String(x).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

function truncateText(value, max) {
  const text = String(value == null ? '' : value);
  const chars = [...text];
  return chars.length > max ? chars.slice(0, max).join('') + '…' : text;
}

function serviceBadge() {
  return S.online
    ? '<span class="badge ok">服务在线</span>'
    : '<span class="badge bad">服务离线</span>';
}

function jobBadge(job) {
  if (!job.running && job.enabled && job.waiting_for_push) return '<span class="badge">等待设备推送</span>';
  return statusBadge(job.last_run?.status, job.running);
}

function statusBadge(status, running) {
  if (running) return '<span class="badge run">运行中</span>';
  const map = {
    queued: ['warn', '排队中'],
    success: ['ok', '成功'],
    partial: ['warn', '部分失败'],
    failed: ['bad', '失败'],
    cancelled: ['', '已停止'],
    running: ['run', '运行中'],
  };
  const [cls, text] = map[status] || ['', '未运行'];
  return `<span class="badge ${cls}">${text}</span>`;
}

async function api(path, method = 'GET', body = null) {
  const headers = { 'Content-Type': 'application/json' };
  if (S.csrf) headers['X-QM-CSRF'] = S.csrf;
  let res;
  try {
    res = await fetch('/api' + path, {
      method,
      headers,
      body: body == null ? undefined : JSON.stringify(body),
    });
    S.online = true;
  } catch (e) {
    S.online = false;
    throw new Error('无法连接服务，请检查容器是否在线');
  }
  if (res.status === 401) {
    stopPolling();
    clearWorkspaceState();
    S.csrf = null;
    S.error = '会话已过期，请重新登录';
    renderAuth();
    throw new Error('未登录');
  }
  let data = {};
  try { data = await res.json(); } catch (e) { /* 空响应 */ }
  if (!res.ok) throw new Error(data.error || ('请求失败：HTTP ' + res.status));
  return data;
}

// ---------- 启动与登录 ----------

function readHashView() {
  const id = (location.hash || '').replace(/^#\/?/, '');
  return TABS.some(([view]) => view === id) ? id : null;
}

function syncHash() {
  const next = '#' + S.view;
  if (location.hash !== next) history.replaceState(null, '', next);
}

function clearStoredUiState() {
  try { sessionStorage.removeItem(UI_STATE_KEY); } catch (e) { /* 忽略 */ }
}

// 表单公开字段可以恢复；令牌、密码只在内存里保留。
const SECRET_FORM_KEYS = new Set(['token', 'password', 'mysql_password']);

function stripFormSecrets(value) {
  if (Array.isArray(value)) return value.map(stripFormSecrets);
  if (!value || typeof value !== 'object') return value;
  const out = {};
  Object.entries(value).forEach(([key, item]) => {
    if (!SECRET_FORM_KEYS.has(key)) out[key] = stripFormSecrets(item);
  });
  return out;
}

function jobFormPublic(form) {
  return form ? stripFormSecrets(form) : null;
}

function destFormPublic(form) {
  return form ? stripFormSecrets(form) : null;
}

function saveStoredUiState() {
  try {
    if (!S.jobForm && !S.destForm) {
      sessionStorage.removeItem(UI_STATE_KEY);
      return;
    }
    const data = {
      jobForm: jobFormPublic(S.jobForm),
      destForm: destFormPublic(S.destForm),
    };
    sessionStorage.setItem(UI_STATE_KEY, JSON.stringify(data));
  } catch (e) { /* 无痕模式或配额不足时不影响使用 */ }
}

function restoreStoredUiState() {
  try {
    const raw = sessionStorage.getItem(UI_STATE_KEY);
    if (!raw) return;
    const data = JSON.parse(raw);
    if (data.jobForm) S.jobForm = jobFormPublic(data.jobForm);
    if (data.destForm) S.destForm = destFormPublic(data.destForm);
  } catch (e) { clearStoredUiState(); }
}

function stopPolling() {
  clearInterval(S.log.timer);
  clearInterval(S.runsTimer);
  clearInterval(S.restoreTimer);
  if (S.restore && S.restore.log) clearInterval(S.restore.log.timer);
  S.log = { runId: null, offset: 0, timer: null, text: '' };
  S.runsTimer = null;
  S.restoreTimer = null;
  if (S.restore) S.restore.log = { restoreId: null, offset: 0, timer: null, text: '' };
}

function clearWorkspaceState() {
  S.view = 'dashboard';
  S.jobForm = null;
  S.destForm = null;
  S.jobs = []; S.taskFilter = {}; S.taskOpen.clear();
  S.devices = {items: []}; S.deviceId = S.deviceEdit = S.deviceLegacy = null;
  S.dests = [];
  S.overview = null;
  S.policy = null;
  S.accessKeys = [];
  S.runsCache = [];
  S.runFilter = '';
  S.pushDevice = S.pushFolder = null;
  S.preview = null;
  S.localPick = null;
  S.probe = null;
  S.selftest = null;
  S.createdToken = null;
  S.ageKey = null;
  S.error = null;
  S.busy = Object.create(null);
  S.inbound = { items: [], detail: null, focusJob: null, timer: null, source: null, form: null, plan: null, drafts: new Map() };
  S.restore = createDefaultRestoreState();
  S.restoreSecrets = createDefaultRestoreSecrets();
  clearJobDraftSecret();
  clearDestDraftSecret();
  clearStoredUiState();
}

function syncUrl(view) {
  S.view = view;
  history.replaceState(null, '', '#' + view);
}

async function boot() {
  try {
    const me = await (await fetch('/api/me')).json();
    if (me.logged_in) {
      S.csrf = me.csrf;
      S.view = readHashView() || 'dashboard';
      await loadAll();
      restoreStoredUiState();
      syncHash();
      if (S.view === 'runs') await loadRuns();
      if (S.view === 'inbound') await loadInbound();
      if (S.view === 'restore') await loadRestoreRuns();
      initRestoreDefaultMode();
      render();
      startRunsPolling();
    } else {
      S.setupRequired = !!me.needs_setup;
      renderAuth();
    }
  } catch (e) {
    // api() 在 401 时已经切回登录页，不要再用“加载失败”覆盖它。
    if (e.message === '未登录') return;
    app.className = '';
    app.innerHTML = `<div class="panel"><div class="errbox">加载失败：${esc(e.message)}</div></div>`;
  }
}

async function loadAll() {
  const [jobs, dests, overview, policy, keys, devices] = await Promise.all([
    api('/jobs'), api('/destinations'), api(S.view==='dashboard'?'/overview?transfers=true':'/overview'), api('/policy'), api('/access-keys'), api('/devices'),
  ]);
  S.devices = devices;
  S.jobs = jobs.items || [];
  S.dests = dests.items || [];
  S.overview = overview;
  S.policy = policy;
  S.accessKeys = keys.items || [];
}

function renderAuth() {
  app.className = '';
  const setup = S.setupRequired;
  document.title = setup ? '初始设置 · QuantumArk' : '登录 · QuantumArk';
  app.innerHTML = `
    <div class="auth-screen">
      <div class="auth-card">
        <div class="auth-brand">
          ${brandMark()}
          <div>
            <h1>QuantumArk</h1>
            <p>自托管备份控制台</p>
          </div>
        </div>
        <p>${setup ? '第一次启动，请先设置管理员密码。' : '登录后可管理备份计划、查看记录或恢复数据。'}</p>
        ${S.error ? `<div class="errbox">${esc(S.error)}</div>` : ''}
        ${setup ? `
          <label for="setup-code">设置码</label>
          <input id="setup-code" autocomplete="off" placeholder="从容器日志获取设置码">
          <div class="hint">设置码可在容器日志中查看：<span class="mono">docker compose logs quantumark</span></div>
          <label for="setup-password">管理员密码（至少 8 位）</label>
          <input id="setup-password" type="password" autocomplete="new-password" placeholder="设置管理员密码">
          <button class="primary auth-submit" data-act="setup">完成初始设置</button>
        ` : `
          <label for="login-password">管理员密码</label>
          <input id="login-password" type="password" autocomplete="current-password" placeholder="输入管理员密码">
          <button class="primary auth-submit" data-act="login">登录控制台</button>
        `}
        <div class="auth-footnote">传输路径 · CloudDrive2 → 115 云盘</div>
      </div>
    </div>`;
}

async function doLogin() {
  const password = document.getElementById('login-password').value;
  S.error = null;
  try {
    const res = await fetch('/api/login', {
      method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ password }),
    }).then(async (r) => ({ ok: r.ok, data: await r.json().catch(() => ({})) }));
    if (!res.ok) throw new Error(res.data.error || '登录失败');
    S.csrf = res.data.csrf;
    S.view = readHashView() || 'dashboard';
    await loadAll();
    syncHash();
    if (S.view === 'runs') await loadRuns();
    if (S.view === 'inbound') await loadInbound();
    if (S.view === 'restore') await loadRestoreRuns();
    initRestoreDefaultMode();
    render();
    startRunsPolling();
  } catch (e) {
    S.error = e.message;
    renderAuth();
  }
}

async function doSetup() {
  const code = document.getElementById('setup-code').value;
  const password = document.getElementById('setup-password').value;
  S.error = null;
  try {
    const res = await fetch('/api/setup', {
      method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ code, password }),
    }).then(async (r) => ({ ok: r.ok, data: await r.json().catch(() => ({})) }));
    if (!res.ok) throw new Error(res.data.error || '设置失败');
    S.csrf = res.data.csrf;
    S.setupRequired = false;
    S.view = readHashView() || 'dashboard';
    await loadAll();
    syncHash();
    if (S.view === 'runs') await loadRuns();
    if (S.view === 'inbound') await loadInbound();
    if (S.view === 'restore') await loadRestoreRuns();
    initRestoreDefaultMode();
    render();
    startRunsPolling();
  } catch (e) {
    S.error = e.message;
    renderAuth();
  }
}

// ---------- 外壳 ----------

const TABS = [
  ['dashboard', '仪表盘', '运行概览', '查看备份运行状态与最近任务'],
  ['devices', '设备管理', '设备管理', '选择设备，管理备份目录、推送周期与授权'],
  ['jobs', '任务管理', '任务管理', '按设备管理目录推送、本机备份和 NAS 上传计划'],
  ['runs', '运行记录', '运行记录', '追踪每次备份的结果与详细日志'],
  ['inbound', '多设备备份', '多设备备份', '从电脑接收文件，按计划备份到云端'],
  ['dests', '目的地', '目的地', '管理 CD2 连接与云端备份根路径'],
  ['restore', '灾难恢复', '灾难恢复', '本地数据丢失后，从云盘快速还原配置、目录、归档与 MySQL'],
  ['settings', '设置', '系统设置', '管理开放 API、限速策略和管理员密码'],
];

const NAV_ICONS = {
  arrow: '<path d="M6 18 18 6M7 6h11v11"/>',
  plus: '<path d="M5 12h14M12 5v14"/>',
  refresh: '<path d="M20.5 9a9 9 0 0 0-15-3L3 9m0-5v5h5m-4.5 6a9 9 0 0 0 15 3l2.5-3m0 5v-5h-5"/>',
  logout: '<path class="tint" d="M11 3H6a3 3 0 0 0-3 3v12a3 3 0 0 0 3 3h5"/><path d="M10 12h11m-4-4 4 4-4 4"/>',
  folder: '<path class="tint" d="M2 17V6a2 2 0 0 1 2-2h5l3 3h8a2 2 0 0 1 2 2v8a3 3 0 0 1-3 3H5a3 3 0 0 1-3-3Z"/><path d="M2 10h20"/>',
  activity: '<path d="M2 12h4l3-8 5 16 3-8h2"/><circle cx="20" cy="12" r="2" fill="currentColor" stroke="none"/>',
  cloud: '<path class="tint" d="M7 19a5 5 0 0 1-1-9.9 6.5 6.5 0 0 1 12.8.9 4.6 4.6 0 0 1-1.4 9Z"/><path d="M6 9a5 5 0 0 1 3 .3"/>',
  database: '<path class="tint" d="M4 6v12a8 3.5 0 0 0 16 0V6"/><ellipse cx="12" cy="6" rx="8" ry="3.5"/><path d="M4 12a8 3.5 0 0 0 16 0"/>',
  laptop: '<rect class="tint" x="4" y="4" width="16" height="12" rx="2"/><path d="m4 16-2 3q0 1 2 1h16q2 0 2-1l-2-3"/>',
  grid: '<rect x="3" y="3" width="7" height="7" rx="2"/><rect class="tint" x="14" y="3" width="7" height="7" rx="2"/><rect x="3" y="14" width="7" height="7" rx="2"/><rect x="14" y="14" width="7" height="7" rx="2"/>',
  dashboard: '<path class="tint" d="M3 17a10 10 0 1 1 18 0q-.6 1.5-2.5 1.5h-13Q3.6 18.5 3 17Z"/><path d="M12 14.5 17 9M6 12h.1M9 8h.1M13 7h.1"/><circle cx="12" cy="14.5" r="1.4" fill="currentColor"/>',
  jobs: '<path class="tint" d="m12 2 10 5-10 5L2 7Z"/><path d="m2 12 10 5 10-5M2 17l10 5 10-5"/>',
  runs: '<circle class="tint" cx="12" cy="12" r="9"/><path d="M12 6.5V12l4 2.5"/>',
  inbound: '<path d="M11 16H5a3 3 0 0 1-3-3V6a3 3 0 0 1 3-3h11a3 3 0 0 1 3 3M9 16v4m-3 0h6"/><rect class="tint" x="14" y="8" width="8" height="13" rx="2"/><path d="M17.5 18h1"/>',
  dests: '<path class="tint" d="M4 6q.5-2 3-2h10q2.5 0 3 2l2 9H2Z"/><rect x="2" y="13" width="20" height="7" rx="2.5"/><path d="M6 16.5h.1m3 0h.1"/>',
  restore: '<path d="M3 4v5h5M3 9a9.2 9.2 0 1 1 .4 7"/><path d="M12 8v8m-3-3 3 3 3-3"/>',
  settings: '<path class="tint" d="M10 2h4l.7 2.5 2.4 1.4 2.5-.6 2 3.5-1.8 1.9v2.6l1.8 1.9-2 3.5-2.5-.6-2.4 1.4L14 22h-4l-.7-2.5-2.4-1.4-2.5.6-2-3.5 1.8-1.9v-2.6L2.4 8.8l2-3.5 2.5.6 2.4-1.4Z"/><circle cx="12" cy="12" r="3.5"/>',
};

// 把当前 DOM 的未提交输入写回状态；render() 会重建整个页面，必须先快照。
function snapshotJobForm() {
  if (!S.jobForm) return;
  const val = (id) => {
    const el = document.getElementById(id);
    return el ? el.value : null;
  };
  const checked = (id) => {
    const el = document.getElementById(id);
    return el ? el.checked : null;
  };
  const name = val('f-name');
  if (name != null) S.jobForm.name = name;
  const kind = val('f-kind');
  if (kind) S.jobForm.kind = kind;
  const destination = val('f-dest');
  if (destination != null) S.jobForm.destination_id = Number(destination);
  const device = val('f-device');
  if (device != null) S.jobForm.mysqlDevice = device;
  const remote = val('f-remote');
  if (remote != null) S.jobForm.remote_dir = remote;
  const keep = val('f-keep');
  if (keep != null) S.jobForm.keep = keep === '' ? null : Number(keep);
  const enabled = checked('f-enabled');
  if (enabled != null) S.jobForm.enabled = enabled;
  if (document.getElementById('s-kind')) {
    const cron = readSchedule();
    S.jobForm.cron = cron;
    const mode = val('f-mode');
    const src = val('f-source');
    const include = val('f-include');
    const exclude = val('f-exclude');
    const host = val('f-host');
    const port = val('f-port');
    const user = val('f-user');
    const dbs = val('f-dbs');
    const extra = val('f-extra');
    const zstd = val('f-zstd');
    const age = val('f-age');
    const opts = Object.assign({}, S.jobForm.options || {});
    if (src != null) opts.source = src;
    if (include != null) opts.include = include.split(',').map((x) => x.trim()).filter(Boolean);
    if (exclude != null) opts.exclude = exclude.split(',').map((x) => x.trim()).filter(Boolean);
    if (mode != null) opts.mode = mode;
    if (host != null) opts.host = host;
    if (port != null) opts.port = Number(port || 3306);
    if (user != null) opts.user = user;
    if (dbs != null) opts.databases = dbs.split(',').map((x) => x.trim()).filter(Boolean);
    if (extra != null) opts.extra_args = extra.split(/\s+/).filter(Boolean);
    if (zstd != null) opts.zstd_level = Number(zstd || 3);
    if (age != null) opts.age_recipient = age.trim() || null;
    const syncDelete = checked('f-sync-del');
    if (syncDelete != null) opts.sync_delete = syncDelete;
    const deleteLocal = checked('f-del-local');
    if (deleteLocal != null) opts.delete_local = deleteLocal;
    const trash = val('f-trash');
    if (trash != null) opts.local_trash = trash.trim() || null;
    // 入站队列的 options 由「多设备备份」页构造，这里不提供开关；编辑时保持原值。
    S.jobForm.options = opts;
  }
  const pw = val('f-dbpass');
  if (pw) S.jobDraftSecrets.mysql_password = pw;
  saveStoredUiState();
}

function snapshotDestForm() {
  if (!S.destForm) return;
  const val = (id) => {
    const el = document.getElementById(id);
    return el ? el.value : null;
  };
  const name = val('d-name');
  if (name != null) S.destForm.name = name;
  const address = val('d-address');
  if (address != null) S.destForm.address = address;
  const root = val('d-root');
  if (root != null) S.destForm.root = root;
  const user = val('d-user');
  if (user != null) S.destForm.user = user;
  const token = val('d-token');
  if (token) S.destDraftSecrets.token = token;
  const password = val('d-pass');
  if (password) S.destDraftSecrets.password = password;
  saveStoredUiState();
}

function snapshotRestoreForm() {
  if (S.view !== 'restore') return;
  const val = (id) => {
    const el = document.getElementById(id);
    return el ? el.value : null;
  };
  const checked = (id) => {
    const el = document.getElementById(id);
    return el ? el.checked : null;
  };
  const r = S.restore;
  const destId = val('r-dest-id');
  if (destId != null) r.destination_id = destId;
  const addr = val('r-address');
  if (addr != null) r.address = addr;
  const root = val('r-root');
  if (root != null) r.root = root;
  const user = val('r-user');
  if (user != null) r.user = user;
  const tok = val('r-token');
  if (tok != null) S.restoreSecrets.token = tok;
  const pass = val('r-pass');
  if (pass != null) S.restoreSecrets.password = pass;

  const imp = checked('r-import-cfg');
  if (imp != null) r.importConfig = imp;
  const ap = checked('r-apply-policy');
  if (ap != null) r.applyPolicy = ap;
  const remapSrc = checked('r-remap-src');
  if (remapSrc != null) r.remapSources = remapSrc;
  const remapDb = checked('r-remap-mysql');
  if (remapDb != null) r.remapMysql = remapDb;
  const saveDbPw = checked('r-save-mysql-pw');
  if (saveDbPw != null) r.saveMysqlPassword = saveDbPw;

  const mh = val('r-mysql-host');
  if (mh != null) r.mysql.host = mh;
  const mp = val('r-mysql-port');
  if (mp != null) r.mysql.port = Number(mp || 3306);
  const mu = val('r-mysql-user');
  if (mu != null) r.mysql.user = mu;
  const mpw = val('r-mysql-pass');
  if (mpw != null) S.restoreSecrets.mysql_password = mpw;
  const ageKey = val('r-age-key');
  if (ageKey != null) S.restoreSecrets.age_identity = ageKey;

  r.planItems.forEach((it) => {
    const en = checked(`ri-en-${it.id}`);
    if (en != null) it.enabled = en;
    const tgt = val(`ri-target-${it.id}`);
    if (tgt != null) it.target_dir = tgt;
    const sub = val(`ri-sub-${it.id}`);
    if (sub != null) it.subdir = sub;
    const ow = checked(`ri-ow-${it.id}`);
    if (ow != null) it.overwrite_same_size = ow;
    const ver = val(`ri-ver-${it.id}`);
    if (ver != null) {
      it.remote_file = ver;
      it.encrypted = ver.endsWith('.age');
    }
    const db = val(`ri-db-${it.id}`);
    if (db != null) it.database = db;
    const cdb = checked(`ri-cdb-${it.id}`);
    if (cdb != null) it.create_database = cdb;
  });

  // 恢复项目标目录可能刚被改过，所以放在 planItems 之后算。
  // 输入框里的值和自动推导的一样时不算手动覆盖，继续保持跟随恢复项目标目录。
  r.jobRemap.forEach((j, i) => {
    const v = val(`rj-src-${i}`);
    if (v == null) return;
    j.sourceOverride = v.trim() === remapSourceFor(r, j).trim() ? '' : v;
  });
}

function snapshotForms() {
  snapshotJobForm();
  snapshotDestForm();
  snapshotRestoreForm();
  snapshotInboundForm();
  snapshotInboundPlanForm();
}

function clearJobDraftSecret() {
  S.jobDraftSecrets = Object.create(null);
}

function clearDestDraftSecret() {
  S.destDraftSecrets = Object.create(null);
}

function render() {
  if (!S.csrf) {
    renderAuth();
    return;
  }
  saveStoredUiState();
  app.className = '';
  const current = TABS.find(([id]) => id === S.view) || TABS[0];
  const [, , title, description] = current;
  const activeView = S.view === 'inbound' ? 'devices' : S.view;
  const tabs = TABS.filter(([id]) => id !== 'inbound').map(([id, navLabel]) =>
    `${id === 'dests' ? '<div class="nav-label">配置与恢复</div>' : ''}
    <button class="${activeView === id ? 'active' : ''}" data-act="tab" data-view="${id}" aria-current="${activeView === id ? 'page' : 'false'}">
      ${navIcon(id==='devices'?'inbound':id)}<span>${navLabel}</span>
    </button>`
  ).join('');
  const cooldown = S.overview && S.overview.cooldown_until;
  const jobCount = taskCount(S.overview?.jobs || S.jobs);
  syncHash();
  let inner = '';
  if (S.view === 'dashboard') inner = viewDashboard();
  else if (S.view === 'devices') inner = viewDevices();
  else if (S.view === 'jobs') inner = viewJobs();
  else if (S.view === 'runs') inner = viewRuns();
  else if (S.view === 'inbound') inner = viewInbound();
  else if (S.view === 'dests') inner = viewDests();
  else if (S.view === 'restore') inner = viewRestore();
  else inner = viewSettings();

  app.innerHTML = `
    <div class="app-shell">
      <aside class="sidebar">
        <div class="brand">
          ${brandMark()}
          <div class="brand__name">QuantumArk</div>
        </div>
        <nav class="sidebar-nav" aria-label="主导航">
          <div class="nav-label">工作台</div>
          ${tabs}
        </nav>
        <div class="sidebar-footer">
          <div class="sidebar-footer__row">${navIcon('cloud')} CD2 → 115</div>
          <div class="sidebar-footer__row">QuantumArk <span>v${esc(S.overview?.version || '—')}</span></div>
        </div>
      </aside>
      <div class="main-shell">
        <header class="main-header">
          <div class="breadcrumb">${navIcon('grid')} 工作台 <span>/</span> <strong>${current[1]}</strong></div>
          <div class="compact-brand">${brandMark()} QuantumArk</div>
          <span class="spacer"></span>
          <div class="header-meta">${serviceBadge()}</div>
          <button class="header-button icon-only" data-act="refresh" aria-label="刷新数据" title="刷新数据">
            ${navIcon('refresh')}
          </button>
          <button class="header-button" data-act="logout" aria-label="退出登录" title="退出登录">
            ${navIcon('logout')}
            <span>退出登录</span>
          </button>
        </header>
        <main class="wrap">
          ${cooldown ? `<div class="warnbox">风控冷却至 ${esc(cooldown)}</div>` : ''}
          ${S.view === 'dashboard' ? '' : `<div class="page-head">
            <div>
              <h2>${title}</h2>
              <p>${description}</p>
            </div>
            <div class="page-head__meta">
              <span class="badge">${jobCount} 个任务</span>
              ${S.overview && S.overview.destinations != null ? `<span class="badge">${S.overview.destinations} 个目的地</span>` : ''}
            </div>
          </div>`}
          ${inner}
        </main>
      </div>
    </div>`;
  const nav = app.querySelector('.sidebar-nav');
  const active = nav.querySelector('.active');
  if (nav.scrollWidth > nav.clientWidth && active) {
    nav.scrollLeft = active.offsetLeft - (nav.clientWidth - active.offsetWidth) / 2;
  }
  document.title = `${title} · QuantumArk`;
  // 首次中转统计异步完成，先快速回读一次，长扫描由常规轮询接手。
  clearTimeout(S.transferRefresh);
  if (S.view === 'dashboard' && S.overview?.jobs.some(j => j.inbox === null)) {
    S.transferRefresh = setTimeout(refreshDashboardIfActive, 800);
  }

}

// ---------- 仪表盘 ----------

function capacityDiff(local, cloud, compressed = false) {
  if (local == null || cloud == null) return '';
  if (local === cloud) return '容量相同';
  if (cloud > local) return '云端多 ' + fmtBytes(cloud - local);
  if (!compressed) return '本地多 ' + fmtBytes(local - cloud);
  return '节省 ' + ((local - cloud) / local * 100).toFixed(1) + '%';
}

function capacityBar(entries, local, cloud, title, fixedOrder = false) {
  if (!entries.length) {
    return `<div class="db-track db-empty" role="img" aria-label="${esc(title)}，暂无数据"></div>`;
  }
  // 浅灰表示较小一侧，深灰表示差额。分隔线保留每台设备或每个库的悬停区域。
  const max = Math.max(local || 0, cloud || 0);
  const fill = !max ? 0 : local == null || cloud == null ? null : Math.min(local, cloud) / max * 100;
  const total = entries.reduce((sum, e) => sum + e.weight, 0);
  if (!fixedOrder) entries.sort((a, b) => b.weight - a.weight);
  const segments = entries.map(e => {
    const share = total ? e.weight / total * 100 : 100 / entries.length;
    const percent = share > 0 && share < 0.1 ? '<0.1%' : share.toFixed(1) + '%';
    const detail = total ? e.detail + '\n' + e.basis + '占比 ' + percent : e.detail;
    return `<button type="button" class="db-segment${e.cloud ? ' cloud-share' : ''}" style="flex-grow:${share}" aria-label="${esc(e.name + ' · ' + detail)}">
      <span class="db-tip" aria-hidden="true"><strong>${esc(e.name)}</strong><small>${esc(detail)}</small></span>
    </button>`;
  }).join('');
  const ratio = fill == null ? '' : `--fill:${fill}%`;
  return `<div class="db-track${fill == null ? '' : ' db-compare'}" style="--segment-limit:${100 / entries.length}%;${ratio}" role="group" aria-label="${esc(title)}">${segments}</div>`;
}

function capacityRow({ href, icon, title, entries, local, cloud, summary, localLabel, cloudLabel }) {
  const labels = entries.length ? `<div class="capacity-values">
    <span>本地 ${esc(localLabel ?? fmtBytes(local))}</span><span>云端 ${esc(cloudLabel ?? fmtBytes(cloud))}</span>
  </div>` : '';
  return `<div class="capacity-row">
    <a href="#${href}">${navIcon(icon)}${title}</a>
    <div class="capacity-scale">${capacityBar(entries, local, cloud, title)}${labels}</div>
    <span>${esc(summary)}</span>
  </div>`;
}

function deviceTransfers(jobs) {
  const plans = jobs.filter(j => Array.isArray(j.devices));
  if (!plans.length) return '';
  const size = (files,bytes) => `${Number(files).toLocaleString()} 个 · ${fmtBytes(bytes)}`;
  function row(job, d) {
    const info = Object.hasOwn(job.transfer || {}, d.name) ? job.transfer[d.name] : {};
    const queue = job.inbox;
    const pending = Object.hasOwn(queue?.devices || {}, d.name) ? queue.devices[d.name] : { files:0, bytes:0 };
    const available = queue && !queue.unavailable;
    const online = info.enabled===false ? '已暂停' : info.paired===false ? '待授权'
      : info.online==null ? '' : info.online ? '在线' : '离线';
    const report = info.reported_at || d.source?.at_text;
    const push = info.sent!=null ? size(info.sent,info.sent_bytes)
      : report ? '已上报' : pending.files ? '已到达 NAS' : '暂无回执';
    const processing = job.running && job.last_run?.status === 'running';
    const waiting = !queue ? '统计中' : queue.unavailable ? '目录不可用'
      : queue.incomplete ? '统计不完整' : pending.quarantined ? `${pending.quarantined} 个隔离`
      : pending.failed ? `${pending.failed} 个失败` : pending.files ? (processing?'计划执行中':job.running?'已排队':!job.enabled?'定时已暂停':'等待上传')
      : d.files ? '队列已清空' : '等待推送';
    const warning = queue?.unavailable || queue?.incomplete || pending.failed;
    const local = d.source ? '本地 ' + fmtBytes(d.source.bytes) : '本地未上报';
    const comparison = d.source ? size(d.source.files,d.source.bytes) + ' · ' + capacityDiff(d.source.bytes,d.bytes) : local;
    const cloud = size(d.files,d.bytes);
    const nas = available ? size(pending.files,pending.bytes) : '—';
    // 两端可能包含同一文件的不同版本，条形图仅表示容量分布。
    const total = pending.bytes + d.bytes;
    const bar = available && !queue.incomplete && total ? capacityBar([
      {name:'fnOS 待上传',detail:nas,weight:pending.bytes,basis:'容量'},
      {name:'115 已备份',detail:cloud,weight:d.bytes,basis:'容量',cloud:true},
    ].filter(v=>v.weight),null,null,d.name+' · 中转与云端容量分布',true) : '';
    return `<div class="transfer-line">
      <div class="transfer-name"><strong>${esc(d.name || '根目录文件')}</strong> <small>${online}</small>
        <small title="${esc(comparison)}">${esc(local)}</small></div>
      <div data-caption="设备 → fnOS" class="${info.failed?'transfer-error':''}">${esc(push)}
        <small>${esc(report || '—')}</small>${info.failed?`<small class="transfer-error">${info.failed} 个目录推送失败</small>`:''}</div>
      <div data-caption="fnOS 待上传">${nas}
        <small class="${warning?'transfer-error':''}">${waiting}</small></div>
      <div data-caption="115 已备份">${cloud}
        <small>${esc(info.uploaded_at || (d.files?'已有索引':'尚无上传记录'))}</small></div>
      ${bar?`<div class="transfer-scale">${bar}</div>`:''}
    </div>`;
  }
  return `<section class="transfers">
    <div class="dashboard-heading"><h2>设备传输</h2><a href="#runs">推送与上传记录 →</a></div>
    ${plans.map(job=>{
      const rows = [...job.devices];
      const known = new Set(rows.map(d=>d.name));
      for (const name of Object.keys(job.inbox?.devices || {})) {
        if (!known.has(name)) rows.push({name,files:0,bytes:0});
      }
      const busy = job.running || S.busy['run-'+job.id];
      const activeLabel = job.last_run?.status==='running'?'计划执行中':'已排队';
      const next = !job.enabled ? '定时已暂停' : job.next_run ? '下次 '+job.next_run : '仅手动';
      return `<div class="transfer-plan">
        <div class="transfer-head">
          <strong>${esc(job.name)}</strong><small>${esc(next)}</small>
          <button class="small primary" data-act="run-job" data-upload="1" data-id="${job.id}"
            title="立即执行整个 NAS 上传计划，处理所有设备的中转文件" ${busy?'disabled':''}>${busy?(job.running?activeLabel:'提交中'):'立即上传'}</button>
        </div>
        ${!rows.length && job.inbox?.unavailable ? '<p class="hint transfer-error">中转目录不可用，请检查挂载与权限。</p>' :
          rows.length ? `<div class="transfer-columns"><span>设备</span><span>设备 → fnOS · 最近推送</span><span>fnOS 待上传</span><span>115 已备份</span></div>
          ${rows.map(d=>row(job,d)).join('')}` : '<p class="hint">暂无设备投递。</p>'}
        <div class="transfer-foot"><span>fnOS → 115 · 上传计划内全部设备 · 云端按索引统计</span>
          <span>${job.inbox?.at?'中转统计 '+esc(job.inbox.at):job.waiting_for_push?'等待设备推送':'正在统计中转目录'}</span></div>
      </div>`;
    }).join('')}</section>`;
}

function localCapacity(jobs) {
  const tasks = jobs.filter(j => j.local_backup);
  const count = tasks.length;
  const sources = tasks.filter(j => Number.isFinite(j.local_backup.source_bytes));
  const uploads = tasks.filter(j => Number.isFinite(j.local_backup.cloud_bytes));
  const local = sources.reduce((sum, j) => sum + j.local_backup.source_bytes, 0);
  const cloud = uploads.reduce((sum, j) => sum + j.local_backup.cloud_bytes, 0);
  const complete = sources.length === count && uploads.length === count;
  const bySource = complete && local > 0;
  const entries = tasks.map(j => {
    const { source_bytes: src, cloud_bytes: dst, files, history_bytes, at_text } = j.local_backup;
    const archive = j.kind === 'archive';
    const detail = [
      src == null ? '本地待采集' : (archive ? '压缩前 tar ' : '本地扫描 ') + fmtBytes(src),
      dst == null ? '等待首次归档' : archive ? '最新归档 ' + fmtBytes(dst)
        : `云端 ${fmtBytes(dst)} · ${files.toLocaleString()} 个文件`,
      capacityDiff(src, dst, archive),
      archive ? `历史合计 ${fmtBytes(history_bytes)} · ${files} 份` : '',
      at_text ? '最近成功 ' + at_text : '',
    ].filter(Boolean).join('\n');
    return { name: j.name + (archive ? ' · 目录归档' : ' · 目录镜像'), detail,
      weight: bySource ? src : dst || 0, basis: bySource ? '本地' : '云端' };
  });
  const summary = !count ? '未建目录任务' : !sources.length ? `${count} 个任务`
    : !complete ? `${sources.length}/${count} 项已采集`
    : capacityDiff(local, cloud, tasks.every(j => j.kind === 'archive'));
  return capacityRow({ href: 'jobs', icon: 'folder', title: '本机备份', entries,
    local: complete ? local : null, cloud, summary,
    localLabel: complete ? null : sources.length ? '部分 ' + fmtBytes(local) : '待采集',
    cloudLabel: uploads.length === count ? null : uploads.length ? '部分 ' + fmtBytes(cloud) : '待上传' });
}

function mysqlCapacity(jobs) {
  const tasks = jobs.filter(j => j.kind === 'mysql' && (j.mode || 'dump') === 'dump');
  const entries = tasks.flatMap(j => Object.entries(j.mysql_sizes || {}).map(([name, bytes]) => {
    const uploaded = j.mysql_uploaded?.[name];
    const history = j.mysql_history;
    const detail = ['源库 ' + fmtBytes(bytes), uploaded != null ? '本次导出 ' + fmtBytes(uploaded) : '',
      capacityDiff(bytes, uploaded, true),
      j.mysql_uploaded_bytes != null ? '任务本次上传 ' + fmtBytes(j.mysql_uploaded_bytes) : '',
      j.mysql_uploaded_bytes != null ? `任务共 ${Object.keys(j.mysql_sizes).length} 个库` : '',
      history ? `任务累计 ${fmtBytes(history.bytes)} · ${history.files} 个文件` : '',
      j.mysql_sizes_at_text ? '采集 ' + j.mysql_sizes_at_text : ''].filter(Boolean).join('\n');
    return { name: name + ' · ' + j.name, weight: bytes, basis: '源库', detail };
  }));
  const local = entries.reduce((sum, e) => sum + e.weight, 0);
  const complete = tasks.every(j => Number.isFinite(j.mysql_uploaded_bytes));
  const cloud = complete ? tasks.reduce((sum, j) => sum + j.mysql_uploaded_bytes, 0) : null;
  const summary = !tasks.length ? '未建导出任务' : !entries.length ? '待采集'
    : !complete ? '待完整导出' : capacityDiff(local, cloud, true);
  return capacityRow({ href: 'jobs', icon: 'database', title: 'MySQL 备份', entries, local, cloud, summary,
    localLabel: tasks.some(j => !Object.keys(j.mysql_sizes || {}).length) ? '部分 ' + fmtBytes(local) : null,
    cloudLabel: complete ? null : '待统计' });
}

function backupArt() {
  // 等距投影的存储层和数据轨迹。
  return `<svg class="backup-art" viewBox="0 0 520 260" fill="none" aria-hidden="true">
    <defs>
      <pattern id="dots" width="5" height="5" patternUnits="userSpaceOnUse"><circle cx="1" cy="1" r=".8" fill="#c09aff"/></pattern>
      <g id="layer" stroke-linejoin="miter">
        <path d="M-111 0v12l111 53 111-53V0L0 53Z" fill="#352052" stroke="#9362ef" stroke-width="2"/>
        <path d="M-111 0 0-53 111 0 0 53Z" fill="#1b102e" stroke="#c09aff" stroke-width="1.6"/>
        <path d="M-94 0 0-45 94 0 0 45Z" fill="url(#dots)" opacity=".56"/>
        <path d="m-98 12 39 19" stroke="#dfcaff" stroke-width="3"/>
        <path d="m82 20 6-3m6-3 6-3" stroke="white" stroke-width="3"/>
      </g>
    </defs>
    <path d="M68 84H500M68 160H500M173 6V254M395 6V254M284 0V260" stroke="#694d8a" stroke-dasharray="3 6"/>
    <g transform="translate(284 84)">
      <use href="#layer" y="76"/><use href="#layer" y="38"/><use href="#layer"/>
      <path d="M-34 3 0-14 34 3M0-11v29" stroke="#fff" stroke-linejoin="round" stroke-width="8"/>
    </g>
    <path d="M113 51h16m-8-8v16m291 121h16m-8-8v16m25-147h10m-5-5v10M98 210h10m-5-5v10" stroke="#fff"/>
  </svg>`;
}

function taskCount(jobs) {
  return S.devices.items.reduce((total,d)=>total+d.folders.length, jobs.length);
}

function viewDashboard() {
  const jobs = S.overview ? S.overview.jobs : [];
  const running = jobs.filter((j) => j.running).length;
  const dataDir = S.overview ? S.overview.data_dir : '';
  const ready = S.dests.length > 0;
  const metrics = [
    ['jobs', 'jobs', '备份任务', taskCount(jobs)],
    ['runs', 'activity', '正在运行', running],
    ['dests', 'cloud', '目的地', S.overview?.destinations ?? 0],
  ];
  const cards = `
    <div class="dashboard-heading"><h1>运行概览</h1>
      <span>${navIcon('folder')}数据目录 <code>${esc(dataDir || '—')}</code></span>
    </div>
    <div class="dashboard-metrics">
      ${metrics.map(([view, icon, label, count]) =>
        `<a href="#${view}"><i>${navIcon(icon)}</i><span>${label}</span>
          <strong>${count}</strong>${navIcon('arrow')}</a>`).join('')}
    </div>`;
  const capacity = S.overview ? `
    <section class="capacity-rows"><h2>容量分布</h2>
      ${localCapacity(jobs)}${mysqlCapacity(jobs)}
    </section>` : '';

  if (!jobs.length) {
    return cards + `<section class="welcome">
      ${backupArt()}
      <div class="welcome-copy">
        <div class="prompt" aria-hidden="true">~/quantumark / setup</div>
        <h2>${ready ? '创建第一个备份任务' : '初始化备份'}</h2>
        <p>${ready ? '目的地已就绪。选择要备份的目录或数据库，设置运行时间。' : '连接云端目的地，设置目录或数据库备份计划。'}</p>
        <div class="welcome-actions">
          <button data-act="begin-backup" data-view="${ready ? 'jobs' : 'dests'}">${navIcon('plus')}${ready ? '新建任务' : '配置目的地'}</button>
          <button data-act="tab" data-view="restore">${navIcon('restore')}从云端恢复</button>
        </div>
      </div>
    </section>` + capacity;
  }
  const rows = jobs.map((j) => {
    const last = j.last_run;
    return `<tr>
      <td>${esc(j.name)}<div class="sortcell">${esc(j.kind)} · ${esc(j.remote_dir)}</div></td>
      <td>${jobBadge(j)}</td>
      <td data-label="上次运行">${last ? esc(last.started_at_text) : '—'}</td>
      <td data-label="上次上传">${last && last.stats ? `${esc(last.stats.uploaded || 0)} 个 / ${fmtBytes(last.stats.uploaded_bytes)}` : '—'}</td>
      <td data-label="下次运行">${esc(!j.enabled ? '已停用' : (j.next_run || (j.cron ? j.cron : '仅手动')))}</td>
      <td><div class="row-actions">
        ${j.running
          ? `<button class="small danger" data-act="stop-job" data-id="${j.id}" ${S.busy['stop-' + j.id] ? 'disabled' : ''}>停止</button>`
          : `<button class="small primary" data-act="run-job" data-id="${j.id}" ${S.busy['run-' + j.id] ? 'disabled' : ''}>立即运行</button>`}
        ${last ? `<button class="small" data-act="open-log" data-run="${last.id}">日志</button>` : ''}
      </div></td>
    </tr>`;
  }).join('');
  return cards + deviceTransfers(jobs) + capacity + `<section class="dashboard-jobs">
    <div class="dashboard-heading"><h2>最近任务</h2><a href="#jobs">管理任务 →</a></div>
    <div class="table-wrap"><table><thead><tr><th>任务</th><th>状态</th><th>上次运行</th><th>上次上传</th><th>下次</th><th></th></tr></thead>
    <tbody>${rows}</tbody></table></div></section>`;
}

// ---------- 任务 ----------

function optionSummary(job) {
  const o = job.options || {};
  if (job.kind === 'mirror') {
    if (o.inbound) {
      return [`多设备备份（队列）`, `投递 ${esc(o.source || '')}`, '上传后清空本地'].join(' · ');
    }
    const parts = [`源 ${esc(o.source || '')}`, o.sync_delete ? '同步删除云端' : '只增不删'];
    if (o.delete_local) parts.push(o.local_trash ? '上传后移到回收目录' : '上传后删本地');
    return parts.join(' · ');
  }
  if (job.kind === 'archive') {
    return [`源 ${esc(o.source || '')}`, o.age_recipient ? '加密' : '不加密', `保留 ${esc(job.keep || '不限')}`].join(' · ');
  }
  if (job.kind === 'mysql') {
    const mode = o.mode || 'dump';
    if (mode === 'dump') {
      const dbs = (o.databases || []).length ? o.databases.join(',') : '全部库';
      return [`连库导出 ${esc(o.host || '')}:${esc(o.port || 3306)}`, esc(dbs),
        o.age_recipient ? '加密' : '不加密', `保留 ${esc(job.keep || '不限')}`].join(' · ');
    }
    const parts = [`${mode === 'mirror' ? '同步数据目录' : '打包数据目录'} ${esc(o.source || '')}`];
    if (mode === 'archive') {
      parts.push(o.age_recipient ? '加密' : '不加密', `保留 ${esc(job.keep || '不限')}`);
    }
    return parts.join(' · ');
  }
  return '';
}

// 设备与目录。旧的计划和任务仍可通过深链接访问。
const devicePlatforms = { windows: 'Windows', macos: 'macOS', linux: 'Linux' };
const deviceTimes = [
  ['', '跟随设备'], ['*/15 * * * *', '每 15 分钟'], ['*/30 * * * *', '每 30 分钟'],
  ['0 * * * *', '每小时'], ['0 */2 * * *', '每 2 小时'], ['0 4 * * *', '每天 04:00'], ['manual', '仅手动']
];
const deviceTime = value => deviceTimes.find(([v]) => v === value)?.[1] || value;
function deviceTiming(current, scope = 'device') {
  return `<div><label for="dm-time">电脑推送周期</label><select id="dm-time">${deviceTimes.slice(scope==='global'?1:0)
    .map(([v, label]) => `<option value="${v}" ${current === v ? 'selected' : ''}>${!v&&scope==='device'?'跟随全局 · '+esc(deviceTime(S.devices.schedule)):label}</option>`).join('')}</select></div>`;
}
function dmButton(action, text, id = '', cls = '') {
  return `<button class="small ${cls}" data-act="device" data-op="${action}" data-id="${esc(id)}">${text}</button>`;
}
function dmBar(title, buttons) {
  return `<div class="dm-bar"><h2>${title}</h2><div class="row-actions">${buttons}</div></div>`;
}
function dmDevice() { return S.devices.items.find(d => d.id === S.deviceId); }
function dmSize(n) { return n == null ? '—' : fmtBytes(n); }
function dmStatus(d) {
  if (!d.enabled) return '已暂停';
  if (!d.paired) return '待安装';
  if (!d.seen) return '等待连接';
  return d.online ? '在线' : '离线';
}
function macShortcutGuide(d) {
  const filename = `quantumark-${d.id}.qm-managed.py`;
  return `<div class="panel dm-form mac-guide">${dmBar('第五步 · 安装 QuantumArk 备份',dmButton('cancel','完成'))}
    <p><a href="/api/mac-shortcut" download="QuantumArk 备份.shortcut">下载「QuantumArk 备份」快捷指令</a>，双击添加，在详情中固定到菜单栏。需要 Python 3.9+，请在快捷指令的高级设置中允许运行脚本。</p>
    <details><summary>无法导入？手动添加一个「运行 Shell 脚本」操作</summary>
      <p>新建「QuantumArk 备份」，选择 zsh 并粘贴以下命令。</p>
      <textarea readonly rows="6" id="dm-shortcut" aria-label="快捷指令命令">${esc(S.macCommand || '')}</textarea>
      <button data-act="copy" data-target="dm-shortcut">复制命令</button>
    </details>
    <h3>第六步 · 测试连接和首次推送</h3>
    <p>首次运行选择 <code>${filename}</code>，核对服务、共享、授权范围和运行方式。安装完成后删除含密钥的下载脚本。选择「立即备份全部目录」，在运行记录核对投递结果。首次连接请在 Finder 保存 SMB 密码。</p>
    <p>通过「查看备份状态」停止定时或卸载。更新和重新授权时先卸载，再运行快捷指令选择新文件。在网页撤销密钥可立即阻止后续领取。</p>
  </div>`;
}

function macShare() {
  const share = (S.devices.share || '').replaceAll('\\','/');
  return share.startsWith('//') && !share.includes('@') ? 'smb:' + share : '';
}

function dmEditor(d, plans) {
  const mode = S.deviceEdit;
  const cancel = dmButton('cancel','取消');
  if (mode === 'defaults') return `<div class="panel dm-form">${dmBar('全局默认周期',cancel)}
    ${deviceTiming(S.devices.schedule,'global')}<p class="hint">只影响跟随全局的设备。NAS 上传时间仍由上传计划决定。</p>
    ${dmButton('save-default','保存','','primary')}</div>`;
  if (mode === 'new') {
    if (!plans.length) return `<div class="panel"><h2>先设置 NAS 备份位置</h2>
      <p>所有电脑可以共用同一份上传计划。</p><button data-act="tab" data-view="inbound">设置备份位置</button> ${cancel}</div>`;
    const old = S.deviceLegacy;
    return `<div class="panel dm-form">${dmBar(old ? '接入已有设备' : '第一步 · 添加设备', cancel)}
      ${old ? '<p>旧脚本中的目录不会自动导入。请补录原目录，安装新脚本前先停用旧定时任务。</p>' : ''}
      <div class="grid2">
      ${field('设备名 · 对应云端文件夹','dm-name',old?.name,'office-pc')}
      <div><label for="dm-os">操作系统</label><select id="dm-os">${Object.entries(devicePlatforms).map(([v,t])=>`<option value="${v}">${t}</option>`).join('')}</select></div>
      ${plans.length===1 ? `<input type="hidden" id="dm-job" value="${plans[0].id}">` : `<div><label for="dm-job">NAS 上传计划</label><select id="dm-job">${plans.map(j=>`<option value="${j.id}" ${j.id===(old?.job||S.devicePlan)?'selected':''}>${esc(j.name)} · ${esc(j.remote_dir)}</option>`).join('')}</select></div>`}
      ${deviceTiming('')}</div>
      ${dmButton('create','下一步 · 添加目录','','primary')}</div>`;
  }
  if (!d) return '';
  if (mode === 'edit') return `<div class="panel dm-form">${dmBar('设备设置',cancel)}
    <div class="grid2">${field('显示名称','dm-label',d.label)}${deviceTiming(d.schedule)}</div>
    <p class="hint">修改显示名称不会改变云端路径。暂停只停止分发新推送。</p>
    <div class="row-actions">${dmButton('save','保存','','primary')}${dmButton('toggle',d.enabled?'暂停设备':'启用设备')}
    ${d.paired?dmButton('revoke','撤销脚本授权','','danger'):''}${dmButton('remove','解除管理','','danger')}</div></div>`;
  if (mode === 'folder') {
    const f = d.folders.find(f => f.id === S.folderId);
    return `<div class="panel dm-form">${dmBar(f?'编辑目录':d.platform==='macos'?'第二步 · 添加备份目录':'添加备份目录',cancel)}
      <div class="grid2">${field('目录名称','dm-label',f?.label,'例如 工作文件')}${deviceTiming(f?.schedule || '','folder')}</div>
      <label for="dm-source">电脑上的完整路径</label><input id="dm-source" class="mono" value="${esc(f?.source)}" ${f?'readonly':''} placeholder="${d.platform==='windows'?'D:\\Work':'/home/user/docs'}">
      <label for="dm-exclude">排除文件名或目录名 · 可选，每行一个，精确匹配</label>
      <textarea rows="2" id="dm-exclude" placeholder="node_modules">${esc(f?.exclude?.join('\n'))}</textarea>
      <p class="hint">${f?'更换路径请新建条目，核对后再移除旧目录。':'每次添加一个目录，保留完整层级。已安装的电脑只执行授权范围内的目录。'}</p>
      ${dmButton('save-folder','保存目录',f?.id,'primary')}</div>`;
  }
  if (mode === 'shortcut') {
    if (!S.macCommand) fetch('/api/mac-command').then(r => {
      if (!r.ok) throw new Error();
      return r.text();
    }).then(command => {
      S.macCommand = command;
      const box = document.getElementById('dm-shortcut');
      if (box) box.value = command;
    }).catch(() => toast('读取快捷指令命令失败', true));
    return macShortcutGuide(d);
  }
  if (mode === 'install') {
    const win = d.platform === 'windows';
    const mac = d.platform === 'macos';
    return `<div class="panel dm-form">${dmBar(mac?'第三步 · 配置 SMB 共享':'下载设备脚本',cancel)}
      ${field(win?'SMB 共享根路径':mac?'Mac 共享地址或挂载点':'共享挂载点','dm-mount',win?S.devices.share:mac?macShare():clientMount(d.platform))}
      ${mac?'<p class="hint">建议填写 smb://主机/共享名/中转子目录，快捷指令可自动连接共享。不要包含账号和密码。若填写 /Volumes/共享名，需先自行挂载。</p>':''}
      <label for="dm-roots">电脑允许备份的范围 · 每行一个目录</label>
      <textarea id="dm-roots" rows="3">${esc(d.folders.map(f=>f.source).join('\n'))}</textarea>
      <p class="hint">授权包含子目录。例如计划备份 Work 下的多个项目，可只授权 Work。以后添加同级项目无需重装，扩大授权范围需重新安装。</p>
      ${mac?`<label for="dm-mode">第四步 · 选择运行方式（安装时确认）</label><select id="dm-mode"><option>仅手动</option><option>仅自动</option><option>自动和手动</option></select><p>自动模式每 5 分钟查询到期任务。仅手动模式不安装定时任务。</p>
        ${d.paired?'<p class="hint">换密钥前请从「查看备份状态」卸载。旧预览版请执行 --uninstall。已安装新版脚本可直接查看命令。</p>'+dmButton('shortcut','查看快捷指令命令'):''}`:`
      <p>请将脚本保存在备份范围之外，停用旧版定时任务。${win?'双击下载的 .cmd':'执行下方安装命令'}，核对授权后输入 YES。脚本包含独立凭据，请勿分享。</p>
      ${!win?`<p><code>python3 quantumark-${d.id}.qm-managed.py --install</code></p>`:''}
      <p class="hint">如需重装，请先用旧脚本执行 <code>${win?'-Uninstall':'--uninstall'}</code>。每 5 分钟检查一次，撤销授权后将无法领取任务。</p>`}
      ${dmButton('download',d.paired?'更换密钥并下载':mac?'下载并设置快捷指令':'下载脚本','','primary')}</div>`;
  }
  return '';
}
function viewDevices() {
  const plans = S.jobs.filter(j=>j.options?.inbound);
  const local = S.jobs.filter(j=>!j.options?.inbound);
  const all = S.overview?.jobs || [];
  const d = dmDevice();
  const back = dmButton('back','← 全部设备');
  if (S.deviceId === 'local') return dmBar('fnos · 本机',back) + viewJobs(local);
  if (!d) {
    const old = all.flatMap(j=>(j.devices||[]).map(v=>({...v,job:j.id,plan:j.name})))
      .filter(v=>!S.devices.items.some(m=>m.job===v.job && m.name===v.name));
    const rows = S.devices.items.map(m=>{
      const cloud = all.find(j=>j.id===m.job)?.devices?.find(v=>v.name===m.name);
      return `<button class="dm-line" data-act="device" data-op="open" data-id="${m.id}">
        ${navIcon('laptop')}<span><strong>${esc(m.label)}</strong><small>${devicePlatforms[m.platform]} · ${m.folders.length} 个目录</small></span>
        <span>${dmSize(cloud?.source?.bytes)} / ${dmSize(cloud?.bytes)}<small>本地 / 云端</small></span>
        <span>${dmStatus(m)}<small>${esc(m.seen||'尚未上报')}</small></span>${navIcon('arrow')}</button>`;
    }).join('');
    return dmBar('我的设备',dmButton('defaults','默认周期')+dmButton('new','＋ 添加设备','','primary')) + dmEditor(null, plans) + `
      <div class="dm-list"><button class="dm-line" data-act="device" data-op="open" data-id="local">
        ${navIcon('jobs')}<span><strong>fnos</strong><small>本机 · ${local.length} 个任务</small></span>
        <span>目录与数据库<small>镜像 / 归档 / MySQL</small></span><span>本机运行<small>直接读取</small></span>${navIcon('arrow')}</button>
        ${rows}
        ${old.map(v=>`<div class="dm-line">${navIcon('laptop')}<span><strong>${esc(v.name)}</strong><small>${esc(v.plan)}</small></span>
          <span>${dmSize(v.bytes)}<small>云端</small></span>${dmButton('legacy','接入目录管理',v.job+':'+v.name)}</div>`).join('')}
      </div>
      <div class="row-actions"><button class="small" data-act="tab" data-view="inbound">NAS 上传计划与中转设置</button>
      <button class="small" data-act="tab" data-view="jobs">全部任务</button></div>`;
  }
  const job = plans.find(j=>j.id===d.job);
  const controls = back + dmButton('edit','设备设置') + dmButton('install',d.paired?'重新下载脚本':'下载脚本','',d.folders.length&&!d.paired?'primary':'');
  return dmBar(esc(d.label), controls) + `
    <p class="hint">${devicePlatforms[d.platform]} · ${dmStatus(d)} · 上报 ${esc(d.seen||'—')} · 默认${esc(deviceTime(d.schedule||S.devices.schedule))}</p>
    <p class="mono dm-path">${esc(job?.remote_dir)}/${esc(d.name)}</p>
    ${dmEditor(d,plans)}
    ${dmBar('备份目录',dmButton('folder','＋ 添加目录','','primary'))}
    ${folderList(d,d.folders)}
    <p>NAS 上传 · ${esc(job?.name)} · ${esc(job?.enabled?describeCronExpr(job.cron):'已停用')}</p>
      <div class="row-actions"><button class="small" data-act="run-job" data-id="${d.job}">上传整个计划</button>
      ${dmButton('runs','计划运行记录')}<button class="small" data-act="inbound-open" data-id="${d.job}">计划设置</button></div>`;
}

function folderStatus(d, f) {
  if (!d.enabled || !f.enabled) return ['paused', '已暂停', ''];
  if (!d.paired) return ['pending', '待安装', 'warn'];
  if (f.requested) return ['pending', '等待领取', 'warn'];
  if (f.ok == null) return ['idle', '未推送', ''];
  return f.ok ? ['success', '已推送', 'ok'] : ['failed', '推送失败', 'bad'];
}

function folderList(d, folders) {
  if (!folders.length) return '<p class="hint">先添加备份目录，再下载一次设备脚本。</p>';
  const rows = folders.map(f => {
    const [,status,cls] = folderStatus(d, f);
    const name = esc(f.label);
    const period = deviceTime(f.schedule || d.schedule || S.devices.schedule);
    return `<div class="folder-row">
      <label><input type="checkbox" data-folder value="${esc(f.id)}" ${f.enabled?'':'data-paused'}>
        <span><strong>${name}</strong><small class="mono">${esc(f.source)}</small></span></label>
      <span title="${f.schedule?'单独设置':'跟随设备'}">${esc(period)}<small>本地 ${dmSize(f.bytes)} · 云端 ${dmSize(f.cloud)}</small></span>
      <span><span class="badge ${cls}">${status}</span><small>${esc(f.last_text||'—')}</small></span>
      <div class="row-actions">
        ${d.paired&&d.enabled&&f.enabled&&!f.requested?dmButton('run','下次推送',f.id):''}
        ${dmButton('toggle_folder',f.enabled?'暂停':'启用',f.id)}${dmButton('folder','编辑',f.id)}
        ${dmButton('history','记录',f.id)}${dmButton('remove_folder','移除',f.id,'danger')}
      </div>
    </div>`;
  }).join('');
  return `<div class="folder-list" data-device="${d.id}">
    <div class="row-actions folder-tools">
      <label><input type="checkbox" data-all> 全选当前列表</label>
      ${S.view==='jobs'?dmButton('folder','＋ 添加目录'):''}
      <div class="row-actions" data-batch hidden>
        <span data-count></span>
        <select aria-label="批量推送周期">${deviceTimes.map(([v,label])=>`<option value="${v}">${label}</option>`).join('')}</select>
        ${dmButton('batch','应用周期','schedule')}${dmButton('batch','暂停','pause')}${dmButton('batch','启用','enable')}
        ${d.paired&&d.enabled?dmButton('batch','下次推送','run'):''}
      </div>
    </div>${rows}</div>`;
}

function updateSelection(input) {
  const list = input.closest('.folder-list');
  const all = list.querySelector('[data-all]');
  const boxes = [...list.querySelectorAll('[data-folder]')];
  if (input === all) boxes.forEach(box => box.checked = all.checked);
  const selected = boxes.filter(box => box.checked);
  all.checked = selected.length === boxes.length;
  all.indeterminate = !!selected.length && !all.checked;
  list.querySelector('[data-batch]').hidden = !selected.length;
  list.querySelector('[data-count]').textContent = `已选 ${selected.length} 个`;
  const run = list.querySelector('[data-op="batch"][data-id="run"]');
  if (run) {
    run.disabled = selected.some(box => box.hasAttribute('data-paused'));
    run.title = run.disabled ? '请先启用选中的暂停目录' : '';
  }
}

function taskGroups() {
  const devices = S.devices.items;
  const filter = S.taskFilter;
  if (filter.device && !['local','nas'].includes(filter.device) && !devices.some(d=>String(d.id)===filter.device)) filter.device = '';
  const select = (key, label, options) => `<select data-task-filter="${key}" aria-label="${label}">
    <option value="">${label}</option>${options.map(([v,t])=>`<option value="${v}" ${filter[key]===v?'selected':''}>${esc(t)}</option>`).join('')}</select>`;
  const active = Object.values(filter).some(Boolean);
  const groups = [];
  let count = 0;
  function group(key, title, items, body) {
    if (!items.length || (filter.device && filter.device !== key)) return;
    count += items.length;
    const open = S.taskOpen.get(key) ?? active;
    const failed = items.filter(item => item.ok===false || !item.waiting_for_push && ['failed','partial'].includes(item.last_run?.status)).length;
    groups.push(`<details class="task-group" data-group="${key}" ${open?'open':''}>
      <summary>${esc(title)} <span>${items.length} 个任务</span>${failed?` <span class="badge bad">上次失败 ${failed}</span>`:''}</summary>${body(items)}</details>`);
  }
  const match = (type,status) => (!filter.type || filter.type===type) && (!filter.status || filter.status===status);
  const jobs = S.jobs.filter(j => {
    const status = j.running ? 'running' : !j.enabled ? 'paused' : j.waiting_for_push ? 'pending' : j.last_run?.status || 'idle';
    return match(j.options?.inbound?'inbound':j.kind, status==='partial'?'failed':status==='queued'?'pending':status);
  });
  group('local','fnos · 本机',jobs.filter(j=>!j.options?.inbound),jobTable);
  for (const d of devices) {
    const folders = d.folders.filter(f=>match('folder',folderStatus(d,f)[0]));
    group(String(d.id), `${d.label} · ${devicePlatforms[d.platform]} · ${dmStatus(d)}`, folders, items=>folderList(d,items));
  }
  group('nas','NAS 上传计划',jobs.filter(j=>j.options?.inbound),jobTable);
  return `<div class="row-actions task-filters">
    ${select('device','全部设备',[['local','fnos · 本机'],...devices.map(d=>[String(d.id),d.label]),['nas','NAS 上传计划']])}
    ${select('type','全部类型',[['folder','电脑目录'],['mirror','本机镜像'],['archive','本机归档'],['mysql','MySQL'],['inbound','NAS 上传']])}
    ${select('status','全部状态',[['running','运行中'],['pending','等待中'],['success','成功'],['failed','失败或部分失败'],['paused','已暂停'],['idle','未运行'],['cancelled','已停止']])}
    ${active?`<span>匹配 ${count} 个任务</span>`:''}
  </div>
  ${devices.length?'<p class="hint">已推送表示电脑已完成中转投递。上传到云端的结果请查看 NAS 上传计划。</p>':''}
  ${groups.join('') || `<p class="hint">${active?'没有符合条件的任务。':'还没有任务。'}</p>`}`;
}

async function deviceAction(elm) {
  const {op,id} = elm.dataset;
  const list = elm.closest('.folder-list');
  const d = list ? S.devices.items.find(item=>item.id===Number(list.dataset.device)) : dmDevice();
  if (list && !d) return toast('设备已变更，请刷新',true);
  if (op==='history') {
    S.pushDevice=d.id;
    S.pushFolder=id;
    S.runFilter=String(d.job);
    return actions.tab({dataset:{view:'runs'}});
  }
  if (list && S.view==='jobs') {
    snapshotForms();
    if (op==='folder') {
      S.deviceId=d.id;
      syncUrl('devices');
    }
  }
  const val = key=>document.getElementById('dm-'+key).value.trim();
  const url = '/devices/' + d?.id;
  if (op==='runs') { S.pushDevice=d.id; S.pushFolder=null; S.runFilter=String(d.job); return actions.tab({dataset:{view:'runs'}}); }
  elm.disabled = true;
  try {
    if (['new','defaults','legacy','open','back','cancel','edit','folder','install','shortcut'].includes(op)) {
      if (op==='open') S.deviceId=id==='local'?id:Number(id);
      if (op==='back') S.deviceId=null;
      S.devicePlan=null;
      S.deviceLegacy=op==='legacy'?{job:Number(id.split(':')[0]),name:id.split(':')[1]}:null;
      S.deviceEdit=['cancel','open','back'].includes(op)?null:op==='legacy'?'new':op;
      S.folderId=id;
      render();
      document.querySelector('.dm-form')?.scrollIntoView({block:'nearest'});
      return;
    }
    if (op==='save-default') await api('/devices/default','PUT',val('time'));
    else if (op==='create') {
      const data = {job:Number(val('job')),name:val('name'),platform:val('os'),schedule:val('time')};
      const result=await api('/devices','POST',data);
      S.deviceId=result.id;
      S.folderId=null;
    } else if (op==='download') {
      if (d.paired&&!confirm('下载新脚本会立即撤销旧密钥。确认继续？')) return;
      if (location.protocol!=='https:'&&!confirm('HTTP 会明文传输设备密钥。仅在可信网络中继续。')) return;
      const secret=Array.from(crypto.getRandomValues(new Uint8Array(32)), b=>b.toString(16).padStart(2,'0')).join('');
      const res=await api(url+'/install','POST',{secret,mount:val('mount'),roots:val('roots').split(/\r?\n/).map(x=>x.trim()).filter(Boolean)});
      const credentials=[location.origin+'/api/device-sync/'+d.id,secret];
      if (d.platform==='macos') credentials.push(val('mode'));
      const pair=JSON.stringify(credentials);
      const hex=Array.from(new TextEncoder().encode(pair), b=>b.toString(16).padStart(2,'0')).join('');
      const script=res.script.replace('__PAIR__',hex);
      const link=document.createElement('a');
      link.download='quantumark-'+d.id+'.qm-managed.'+(d.platform==='windows'?'cmd':'py');
      link.href=URL.createObjectURL(new Blob([script],{type:'application/octet-stream'}));
      link.click();
      setTimeout(()=>URL.revokeObjectURL(link.href),10000);
    } else {
      const prompts={remove:'解除管理并撤销脚本？NAS 上传计划、历史登记和云端文件保留。',revoke:'撤销当前设备脚本密钥？',remove_folder:'停止此目录的后续推送？保留已投递文件和云端备份。'};
      if (prompts[op]&&!confirm(prompts[op])) return;
      let body={op,id};
      if (op==='batch') {
        const ids = [...list.querySelectorAll('[data-folder]:checked')].map(box=>box.value);
        if (!ids.length) return;
        const action = id==='schedule' ? {schedule:list.querySelector('select').value} : id;
        body={op,ids,action};
      }
      if (op==='save') body={op:'edit',label:val('label'),schedule:val('time')};
      if (op==='save-folder') body={op:'save_folder',id:id||null,label:val('label'),source:val('source'),schedule:val('time'),exclude:val('exclude').split(/\r?\n/).map(x=>x.trim()).filter(Boolean)};
      await api(url,'POST',body);
      if (op==='remove') S.deviceId=null;
    }
    const shortcut = op==='download' && d.platform==='macos';
    S.deviceEdit=op==='create'?'folder':shortcut?'shortcut':null;
    await loadAll();
    render();
    if (shortcut) document.getElementById('dm-shortcut')?.closest('.panel')?.scrollIntoView({block:'center'});
    else if (op==='download') toast('已下载，请在电脑端确认授权并安装');
    if (op==='batch' && id!=='run') toast('所选目录已更新');
    if (op==='run' || (op==='batch' && id==='run')) toast('电脑将在下次轮询时领取推送请求');
  } catch(e) { toast(e.message,true); }
  finally { elm.disabled=false; }
}

function jobTable(jobs) {
  const rows = jobs.map((j) => {
    // 入站队列的 options 由「多设备备份」页构造：这里不给通用镜像表单入口，
    // 否则用户能在里面把 delete_local 关掉，让队列永远排不空。
    const isInbound = !!(j.options && j.options.inbound);
    const editBtn = isInbound
      ? `<button class="small" data-act="inbound-open" data-id="${j.id}" title="在「多设备备份」页编辑">编辑</button>`
      : `<button class="small" data-act="edit-job" data-id="${j.id}">编辑</button>`;
    return `<tr>
      <td>${esc(j.name)}${j.enabled || j.cron ? '' : ' <span class="badge">已停用</span>'}
        <div class="sortcell">${j.api_app ? `API · ${esc(j.api_app)} · ` : ''}${optionSummary(j)}</div></td>
      <td data-label="目的地">${esc(j.destination_name)}<div class="sortcell mono">${esc(j.remote_dir)}</div></td>
      <td data-label="定时" title="${esc(j.cron || '')}">
        <span>${esc(describeCronExpr(j.cron))}</span>
        ${j.cron ? `<div class="sortcell">${j.enabled ? '下次 ' + esc(j.next_run || '—') : '定时已暂停'}</div>` : ''}
      </td>
      <td data-label="状态">${jobBadge(j)}</td>
      <td><div class="row-actions">
        ${j.running
          ? `<button class="small danger" data-act="stop-job" data-id="${j.id}" ${S.busy['stop-' + j.id] ? 'disabled' : ''}>停止</button>`
          : `<button class="small primary" data-act="run-job" data-id="${j.id}" ${S.busy['run-' + j.id] ? 'disabled' : ''}>运行</button>`}
        ${j.cron ? `<button class="small" data-act="job-schedule" data-id="${j.id}" data-enabled="${!j.enabled}"
          ${S.busy['schedule-' + j.id] ? 'disabled' : ''}>${j.enabled ? '暂停定时' : '恢复定时'}</button>` : ''}
        ${j.kind === 'mirror' && !isInbound ? `<button class="small" data-act="dry-run" data-id="${j.id}" ${S.busy['dry-' + j.id] ? 'disabled' : ''}>预览</button>` : ''}
        ${isInbound ? '' : `<button class="small" data-act="reset-index" data-id="${j.id}" ${S.busy['reset-' + j.id] ? 'disabled' : ''}>重置索引</button>`}
        ${editBtn}
        <button class="small danger" data-act="del-job" data-id="${j.id}" ${S.busy['del-' + j.id] ? 'disabled' : ''}>删除</button>
      </div></td>
    </tr>`;
  }).join('');

  return jobs.length ? `<div class="table-wrap records"><table><thead><tr><th>任务</th><th>目的地</th><th>定时</th><th>状态</th><th></th></tr></thead><tbody>${rows}</tbody></table></div>`
        : '<p class="hint">还没有任务。</p>';
}

function viewJobs(local = null) {
  return `
    <div class="panel">
      <div class="inline" style="justify-content:space-between">
        <h2 style="margin:0">${local ? '目录与数据库' : '全部任务'}</h2>
        <button class="primary" data-act="new-job" ${S.dests.length ? '' : 'disabled title="先创建目的地"'}>${local?'添加目录或数据库':'新建任务'}</button>
      </div>
      ${!S.dests.length ? '<div class="warnbox">还没有目的地。<button class="small" data-act="tab" data-view="dests">去配置目的地</button></div>' : ''}
      ${local ? jobTable(local) : taskGroups()}
    </div>
    ${S.jobForm ? viewJobForm() : ''}
    ${S.preview ? viewPreview() : ''}
    ${S.localPick ? viewLocalPicker() : ''}`;
}

// ---------- 定时设置 ----------

const DOW_LABELS = [
  ['1', '周一'], ['2', '周二'], ['3', '周三'], ['4', '周四'],
  ['5', '周五'], ['6', '周六'], ['0', '周日'],
];

function pad2(n) {
  return String(n).padStart(2, '0');
}

function clampInt(v, min, max) {
  const n = Number(v);
  if (!Number.isFinite(n)) return min;
  return Math.min(max, Math.max(min, Math.trunc(n)));
}

// 把 cron 解析成表单状态
function parseCronToState(cron) {
  const raw = (cron || '').trim();
  if (!raw) return { kind: 'manual' };
  let m = raw.match(/^(\d+)\s+(\d+)\s+\*\s+\*\s+\*$/);
  if (m) return { kind: 'daily', minute: +m[1], hour: +m[2] };
  m = raw.match(/^(\d+)\s+(\d+)\s+\*\s+\*\s+([\d,]+)$/);
  if (m) {
    const days = m[3].split(',').map(Number).filter((d) => d >= 0 && d <= 7).map((d) => (d === 7 ? 0 : d));
    return { kind: 'weekly', minute: +m[1], hour: +m[2], days: days.length ? days : [1] };
  }
  m = raw.match(/^(\d+)\s+(\d+)\s+(\d+)\s+\*\s+\*$/);
  if (m) return { kind: 'monthly', minute: +m[1], hour: +m[2], dom: +m[3] };
  m = raw.match(/^(\d+)\s+\*\s+\*\s+\*\s+\*$/);
  if (m) return { kind: 'hourly', minute: +m[1] };
  return { kind: 'custom', raw };
}

// cron → 中文说明
function describeCronExpr(cron) {
  const st = parseCronToState(cron);
  const hhmm = `${pad2(st.hour || 0)}:${pad2(st.minute || 0)}`;
  switch (st.kind) {
    case 'manual':
      return '不定时（只手动运行）';
    case 'hourly':
      return `每小时第 ${st.minute} 分`;
    case 'daily':
      return `每天 ${hhmm}`;
    case 'weekly':
      return `每周${st.days.map((d) => (DOW_LABELS.find((x) => +x[0] === d) || [, '?'])[1]).join('、')} ${hhmm}`;
    case 'monthly':
      return `每月 ${st.dom} 号 ${hhmm}`;
    default:
      return `自定义：${st.raw}`;
  }
}

// 从表单读回 cron
function readSchedule() {
  const kind = (document.getElementById('s-kind') || {}).value || 'manual';
  const timeVal = (document.getElementById('s-time') || {}).value || '03:00';
  const [hh, mm] = timeVal.split(':').map(Number);
  const hour = clampInt(hh, 0, 23);
  const minute = clampInt(mm, 0, 59);
  if (kind === 'manual') return '';
  if (kind === 'hourly') {
    const m = clampInt((document.getElementById('s-min') || {}).value ?? 0, 0, 59);
    return `${m} * * * *`;
  }
  if (kind === 'daily') return `${minute} ${hour} * * *`;
  if (kind === 'weekly') {
    const days = [...document.querySelectorAll('#s-dows input[data-dow]')]
      .filter((x) => x.checked)
      .map((x) => x.dataset.dow);
    return `${minute} ${hour} * * ${days.length ? days.join(',') : '1'}`;
  }
  if (kind === 'monthly') {
    const dom = clampInt((document.getElementById('s-dom') || {}).value ?? 1, 1, 31);
    return `${minute} ${hour} ${dom} * *`;
  }
  return ((document.getElementById('s-cron') || {}).value || '').trim();
}

function renderSchedule(cron) {
  const st = parseCronToState(cron);
  const kind = st.kind;
  const time = `${pad2(st.hour ?? 3)}:${pad2(st.minute ?? 0)}`;
  let extra = '';
  if (kind === 'daily' || kind === 'weekly' || kind === 'monthly') {
    extra += `<div><label>时间</label><input id="s-time" type="time" value="${time}"></div>`;
  }
  if (kind === 'weekly') {
    const days = new Set(st.days || [1]);
    extra += `<div><label>星期</label><div class="inline" style="flex-wrap:wrap">` +
      DOW_LABELS.map(([v, label]) =>
        `<label class="check" style="margin:0"><input type="checkbox" data-dow="${v}" ${days.has(+v) ? 'checked' : ''}> ${label}</label>`
      ).join('') + `</div></div>`;
  }
  if (kind === 'monthly') {
    extra += `<div><label>每月几号</label><input id="s-dom" type="number" min="1" max="31" value="${st.dom ?? 1}"></div>`;
  }
  if (kind === 'hourly') {
    extra += `<div><label>每小时的几分</label><input id="s-min" type="number" min="0" max="59" value="${st.minute ?? 0}"></div>`;
  }
  if (kind === 'custom') {
    extra += `<div><label>cron 表达式（分 时 日 月 周）</label>
      <input id="s-cron" class="mono" value="${esc(st.raw || '')}" placeholder="17 4 * * *"></div>`;
  }
  return `
    <div class="grid2">
      <div><label>什么时候运行</label>
        <select id="s-kind">
          <option value="manual" ${kind === 'manual' ? 'selected' : ''}>不定时（只手动运行）</option>
          <option value="hourly" ${kind === 'hourly' ? 'selected' : ''}>每小时</option>
          <option value="daily" ${kind === 'daily' ? 'selected' : ''}>每天</option>
          <option value="weekly" ${kind === 'weekly' ? 'selected' : ''}>每周</option>
          <option value="monthly" ${kind === 'monthly' ? 'selected' : ''}>每月</option>
          <option value="custom" ${kind === 'custom' ? 'selected' : ''}>自定义 cron</option>
        </select></div>
      ${extra}
    </div>
    <p class="hint" id="s-preview">${esc(describeCronExpr(cron))}</p>`;
}

function updateSchedulePreview() {
  const el = document.getElementById('s-preview');
  if (el) el.textContent = describeCronExpr(readSchedule());
}

function field(label, id, value, placeholder, type) {
  return `<div><label for="${id}">${label}</label><input id="${id}" type="${type || 'text'}" value="${esc(value ?? '')}" placeholder="${esc(placeholder || '')}"></div>`;
}

// 设备名只用于新任务的路径建议，已有任务始终沿用保存的远端目录。
function mysqlRemote(f) {
  const dest = S.dests.find(d => d.id === Number(f.destination_id));
  const device = (f.mysqlDevice || '').trim();
  const port = Number(f.options.port ?? 3306);
  if (!dest || !device || /[\\/:*?"<>|\x00-\x1f]/.test(device) || device.endsWith('.') ||
      device.toLowerCase() === 'quantumark' || !Number.isInteger(port) || port < 1 || port > 65535) return '';
  const root = dest.root.replace(/\/+$/, '');
  const base = root.endsWith('/backup') ? root : root + '/backup';
  return `${base}/${device}/mysql/${port}`;
}

function updateMysqlRemote() {
  const f = S.jobForm;
  const remote = document.getElementById('f-remote');
  if (!remote || f?.kind !== 'mysql' || f.id || f.customRemote) return;
  f.mysqlDevice = document.getElementById('f-device').value;
  f.destination_id = Number(document.getElementById('f-dest').value);
  f.options.port = Number(document.getElementById('f-port').value || 3306);
  remote.value = f.remote_dir = mysqlRemote(f);
}

function localRemote(destId, name) {
  const dest = S.dests.find(d => d.id === Number(destId));
  if (!dest) return '';
  const segment = name.trim().replace(/[\\/:*?"<>|]/g, '_').replace(/[. ]+$/, '');
  return inboundRemoteRoot(dest) + '/fnos/' + segment;
}

function viewJobForm() {
  const f = S.jobForm;
  const editing = !!f.id;
  const newMysql = !editing && f.kind === 'mysql';
  const autoMysql = newMysql && !f.customRemote;
  if (autoMysql) f.remote_dir = mysqlRemote(f);
  else if (f.fromLocal && !f.customRemote && !editing) f.remote_dir = localRemote(f.destination_id, f.name);
  const destOptions = S.dests.map((d) =>
    `<option value="${d.id}" ${String(d.id) === String(f.destination_id) ? 'selected' : ''}>${esc(d.name)} (${esc(d.address)})</option>`
  ).join('');
  let kindFields = '';

  if (f.kind === 'mirror') {
    kindFields = `
      <div class="grid2">
        <div><label for="f-source">源目录（容器内路径）</label>
          <div class="inline"><input id="f-source" value="${esc(f.options.source)}" placeholder="点浏览，从 /host 下选；SMB 投递目录可直接填 /upload">
          <button class="small" data-act="pick-local" aria-label="浏览源目录">浏览</button>
          <button class="small" data-act="use-upload" title="SMB 投递目录">用 /upload</button></div></div>
        <div><label for="f-include">包含规则（glob，逗号分隔，留空=全部）</label>
          <input id="f-include" value="${esc((f.options.include || []).join(','))}" placeholder="*.mkv,*.jpg"></div>
      </div>
      <label for="f-exclude">排除规则（glob，逗号分隔）</label>
      <input id="f-exclude" value="${esc((f.options.exclude || []).join(','))}">
      <label class="check"><input type="checkbox" id="f-sync-del" ${f.options.sync_delete ? 'checked' : ''}>
        源端删除后，云端也删除（进 115 回收站）</label>
      <label class="check"><input type="checkbox" id="f-del-local" ${f.options.delete_local ? 'checked' : ''}>
        上传校验通过后删除本地文件（本地不留存；源目录必须以可写方式挂载，例如 /upload）</label>
      ${f.options.delete_local ? `<div class="warnbox">投递队列模式：共享目录只作为待传队列，成功上传后会被清空。请关闭「同步删除」，并确认源目录才是权威副本。</div>` : ''}
      <label for="f-trash">删本地时先移到（可选，留空=直接删除；必须在源目录之外）</label>
      <input id="f-trash" value="${esc(f.options.local_trash || '')}" placeholder="/upload/.trash">`;
  } else if (f.kind === 'archive') {
    kindFields = `
      <div class="grid2">
        <div><label for="f-source">源目录（容器内路径）</label>
          <div class="inline"><input id="f-source" value="${esc(f.options.source)}" placeholder="点浏览，从 /host 下选；SMB 投递目录可直接填 /upload">
          <button class="small" data-act="pick-local" aria-label="浏览源目录">浏览</button>
          <button class="small" data-act="use-upload" title="SMB 投递目录">用 /upload</button></div></div>
        <div><label>zstd 压缩级别（1-19）</label>
          <input id="f-zstd" type="number" min="1" max="19" value="${esc(f.options.zstd_level || 3)}"></div>
      </div>
      <label for="f-exclude">排除规则（glob，逗号分隔）</label>
      <input id="f-exclude" value="${esc((f.options.exclude || []).join(','))}">
      ${ageFields(f.options)}`;
  } else {
    const mode = f.options.mode || 'dump';
    const dumpFields = `
      <div class="grid2">
        ${field('数据库地址', 'f-host', f.options.host, '192.168.8.139')}
        ${field('用户名', 'f-user', f.options.user, 'admin')}
        <div><label for="f-dbpass">密码（留空=不修改）</label>
          <input id="f-dbpass" type="password" value="${esc(S.jobDraftSecrets.mysql_password || '')}" autocomplete="new-password" placeholder="${f.has_secret ? '已设置，留空不改' : '数据库密码'}"></div>
      </div>
      <label>库名（逗号分隔，留空=所有非系统库）</label>
      <input id="f-dbs" value="${esc((f.options.databases || []).join(','))}" placeholder="inventory_db,ominscope">
      <div class="grid2">
        <div><label>zstd 压缩级别（1-19）</label>
          <input id="f-zstd" type="number" min="1" max="19" value="${esc(f.options.zstd_level || 3)}"></div>
        <div><label>额外参数（可选，空格分隔）</label>
          <input id="f-extra" value="${esc((f.options.extra_args || []).join(' '))}" placeholder="--skip-triggers"></div>
      </div>
      ${ageFields(f.options)}
      <p class="hint">用 mariadb-dump 导出（兼容 MySQL 8.x），带 --single-transaction：不锁表、不用停库。</p>`;
    const filesFields = `
      <div class="grid2">
        <div><label for="f-source">数据目录（容器内路径）</label>
          <div class="inline"><input id="f-source" value="${esc(f.options.source)}" placeholder="点浏览，从 /host 下选 datadir">
          <button class="small" data-act="pick-local">浏览</button></div></div>
        <div></div>
      </div>
      <label>排除规则（glob，逗号分隔；默认已含 ibtmp1、#innodb_temp、*.pid、*.sock、*.err）</label>
      <input id="f-exclude" value="${esc((f.options.exclude || []).join(','))}">
      ${mode === 'archive' ? `<div class="grid2"><div><label>zstd 压缩级别（1-19）</label>
          <input id="f-zstd" type="number" min="1" max="19" value="${esc(f.options.zstd_level || 3)}"></div></div>
        ${ageFields(f.options)}` : ''}
      <div class="warnbox">文件级备份：数据库运行中拷贝可能不一致，建议停库或用文件系统快照。一般优先用「连数据库导出」。</div>`;
    kindFields = `
      <div class="grid2">
        <div><label>备份方式</label>
          <select id="f-mode">
            <option value="dump" ${mode === 'dump' ? 'selected' : ''}>连数据库导出（推荐）</option>
            <option value="archive" ${mode === 'archive' ? 'selected' : ''}>打包数据目录</option>
            <option value="mirror" ${mode === 'mirror' ? 'selected' : ''}>按文件同步数据目录</option>
          </select></div>
        <div></div>
      </div>
      ${mode === 'dump' ? dumpFields : filesFields}`;
  }

  return `<div class="panel">
    <h2>${editing ? '编辑任务' : '新建任务'}</h2>
    ${S.error ? `<div class="errbox">${esc(S.error)}</div>` : ''}
    <div class="grid2">
      ${field('任务名称', 'f-name', f.name, '例如：媒体库同步')}
      <div><label>类型</label>
        <select id="f-kind" ${editing ? 'disabled' : ''}>
          <option value="mirror" ${f.kind === 'mirror' ? 'selected' : ''}>目录镜像（增量）</option>
          <option value="archive" ${f.kind === 'archive' ? 'selected' : ''}>目录归档（打包）</option>
          <option value="mysql" ${f.kind === 'mysql' ? 'selected' : ''}>MySQL 备份</option>
        </select></div>
      <div><label>目的地</label><select id="f-dest">${destOptions || '<option value="">（先配置目的地）</option>'}</select></div>
      ${autoMysql ? field('设备名（用于云端目录）', 'f-device', f.mysqlDevice || '', '例如 fnos') : ''}
      ${f.kind === 'mysql' && (autoMysql || (f.options.mode || 'dump') === 'dump')
        ? field(f.options.mode && f.options.mode !== 'dump' ? '实例端口（仅用于目录）' : '数据库端口', 'f-port', f.options.port ?? 3306, '3306', 'number') : ''}
      <div><label for="f-remote">远端目录</label>
        <input id="f-remote" value="${esc(f.remote_dir)}" ${autoMysql ? 'readonly' : ''} placeholder="${autoMysql ? '填写设备名后自动生成' : '/115open/backup/media'}">
        ${newMysql ? `<label class="check"><input id="f-custom-remote" type="checkbox" ${f.customRemote ? 'checked' : ''}> 自定义远端目录</label>` : ''}
      </div>
      ${f.kind === 'archive' || (f.kind === 'mysql' && (f.options.mode || 'dump') !== 'mirror')
        ? field('保留份数（留空=不限）', 'f-keep', f.keep, '7', 'number')
        : ''}
    </div>
    ${renderSchedule(f.cron || '')}
    <div class="sep"></div>
    ${kindFields}
    <label class="check"><input type="checkbox" id="f-enabled" ${f.enabled ? 'checked' : ''}> 启用（定时任务只跑启用的）</label>
    <div style="margin-top:16px" class="row-actions">
      <button class="primary" data-act="save-job" ${!S.dests.length || S.busy.saveJob ? 'disabled' : ''}>${S.busy.saveJob ? '保存中…' : '保存'}</button>
      <button data-act="cancel-job" ${S.busy.saveJob ? 'disabled' : ''}>取消</button>
    </div>
    <p class="hint">定时时区跟随容器的 TZ；需要更复杂的规则时选"自定义 cron"直接写 5 段表达式。远端目录必须在目的地根路径之下。</p>
  </div>`;
}

function viewPreview() {
  const p = S.preview;
  const sample = (p.sample || []).map((r) => `<div class="mono">${esc(r)}</div>`).join('');
  return `<div class="panel">
    <div class="inline" style="justify-content:space-between">
      <div>
        <h2 style="margin:0">预览结果</h2>
        <div class="hint">${esc(p.jobName || '')}</div>
      </div>
      <button class="small" data-act="close-preview">关闭</button>
    </div>
    <div class="kv">
      <div>扫描文件</div><div>${esc(p.scanned)}</div>
      <div>需要上传</div><div>${esc(p.candidates)}</div>
      <div>未变化</div><div>${esc(p.unchanged)}</div>
      <div>按规则排除</div><div>${esc(p.excluded)}</div>
      <div>跳过符号链接</div><div>${esc(p.symlinks)}</div>
      <div>首次运行</div><div>${p.first_run ? '是（运行时会先读一次云端目录做认领）' : '否'}</div>
    </div>
    ${sample ? `<h3>样例</h3><div class="preview-list">${sample}</div>` : ''}
  </div>`;
}

function ageFields(options) {
  return `
    <label>age 公钥（留空=不加密）</label>
    <div class="inline">
      <input id="f-age" value="${esc(options.age_recipient || '')}" placeholder="age1...">
      <button class="small" data-act="keygen">生成密钥对</button>
    </div>
    ${S.ageKey ? `<div class="warnbox" style="margin-top:8px">
      <div>已生成密钥对。<b>私钥只显示这一次</b>，请立刻保存到安全位置（容器不保存私钥）：</div>
      <div class="copybox"><input id="age-identity" value="${esc(S.ageKey.identity)}" readonly>
        <button class="small" data-act="copy" data-target="age-identity">复制</button></div>
      <div class="hint">公钥已填入上面的输入框。</div>
    </div>` : ''}`;
}

function readJobForm() {
  const f = S.jobForm;
  const val = (id) => (document.getElementById(id) || {}).value || '';
  const checked = (id) => !!(document.getElementById(id) || {}).checked;
  const list = (id) => val(id).split(',').map((s) => s.trim()).filter(Boolean);
  const kind = val('f-kind') || f.kind;
  let options = {};
  if (kind === 'mirror') {
    options = {
      source: val('f-source'),
      include: list('f-include'),
      exclude: list('f-exclude'),
      sync_delete: checked('f-sync-del'),
      skip_adopt: false,
      delete_local: checked('f-del-local'),
      local_trash: val('f-trash').trim() || null,
      // 入站队列只从「多设备备份」页编辑；这里原样保留，避免通用表单把它改坏。
      inbound: (f.options && f.options.inbound) || null,
    };
  } else if (kind === 'archive') {
    options = {
      source: val('f-source'),
      exclude: list('f-exclude'),
      zstd_level: Number(val('f-zstd') || 3),
      age_recipient: val('f-age').trim() || null,
    };
  } else {
    // 切换备份方式时，另一组的输入框可能不在页面上：用之前的值兜底
    const prev = f.options || {};
    const val2 = (id, key) => {
      const el = document.getElementById(id);
      return el ? el.value : (prev[key] == null ? '' : String(prev[key]));
    };
    const list2 = (id, key) => {
      const el = document.getElementById(id);
      if (el) return el.value.split(',').map((x) => x.trim()).filter(Boolean);
      return Array.isArray(prev[key]) ? prev[key] : [];
    };
    options = {
      mode: val2('f-mode', 'mode') || 'dump',
      host: val2('f-host', 'host'),
      port: Number(val2('f-port', 'port') || 3306),
      user: val2('f-user', 'user'),
      databases: list2('f-dbs', 'databases'),
      extra_args: (() => {
        const el = document.getElementById('f-extra');
        if (el) return el.value.split(/\s+/).filter(Boolean);
        return Array.isArray(prev.extra_args) ? prev.extra_args : [];
      })(),
      source: val2('f-source', 'source'),
      exclude: list2('f-exclude', 'exclude'),
      zstd_level: Number(val2('f-zstd', 'zstd_level') || 3),
      age_recipient: val2('f-age', 'age_recipient') || null,
    };
  }
  const body = {
    name: val('f-name'),
    enabled: checked('f-enabled'),
    kind,
    destination_id: Number(val('f-dest') || 0),
    remote_dir: val('f-remote'),
    cron: readSchedule() || null,
    keep: val('f-keep') ? Number(val('f-keep')) : null,
    options,
  };
  if (kind === 'mysql') {
    const pw = document.getElementById('f-dbpass');
    const value = pw && pw.value ? pw.value : S.jobDraftSecrets.mysql_password;
    if (value) body.mysql_password = value;
  }
  return body;
}

// ---------- 运行记录 ----------

function runsRowsHtml(rows) {
  return rows.map((r) => `<tr>
      <td class="mono">#${r.id}</td>
      <td data-label="任务">${esc(r.job_name || ('任务 ' + r.job_id))}</td>
      <td data-label="状态">${statusBadge(r.status, r.status === 'running')}</td>
      <td data-label="开始">${esc(r.started_at_text)}</td>
      <td data-label="上传">${r.stats ? `${esc(r.stats.uploaded || 0)} 个 / ${fmtBytes(r.stats.uploaded_bytes)}` : '—'}</td>
      <td data-label="触发">${esc(r.trigger === 'manual' ? '手动' : r.trigger?.startsWith('api-') ? '开放 API' : '定时')}</td>
      <td data-label="说明" class="error-cell" title="${esc(r.error || '')}">${esc(truncateText(r.error || '', 80))}</td>
      <td><button class="small" data-act="open-log" data-run="${r.id}">日志</button></td>
    </tr>`).join('');
}

function runsContentHtml(rows) {
  const runningHint = rows.some((r) => r.status === 'running')
    ? '<p class="hint">存在运行中的任务，记录会自动刷新。</p>'
    : '';
  if (!rows.length) return runningHint + '<p class="hint">还没有运行记录。</p>';
  return runningHint + `<div class="table-wrap records" data-runs-table><table><thead><tr><th>#</th><th>任务</th><th>状态</th><th>开始</th><th>上传</th><th>触发</th><th>说明</th><th></th></tr></thead><tbody>${runsRowsHtml(rows)}</tbody></table></div>`;
}

function updateRunsContent() {
  const content = document.querySelector('[data-runs-content]');
  if (!content) return false;
  content.innerHTML = runsContentHtml(S.runsCache || []);
  return true;
}

// 一轮 NAS 上传可能包含多个设备。电脑端推送回执单独筛选。
function pushHistory() {
  const devices = S.devices.items;
  if (!devices.length) return '';
  const device = devices.find(d=>d.id===S.pushDevice);
  const folder = device?.folders.find(f=>f.id===S.pushFolder);
  const rows = (device?[device]:devices).flatMap(d=>d.folders.filter(f=>!folder||f===folder)
    .flatMap(f=>f.history.map(r=>({...r,device:d.label,folder:f.label}))))
    .sort((a,b)=>b.at.localeCompare(a.at)).slice(0,100);
  return `<div class="panel" id="push-records">
    <div class="dm-bar"><h2>电脑推送记录</h2><div class="row-actions">
      <select aria-label="按设备筛选推送" id="push-device"><option value="">全部设备</option>
      ${devices.map(d=>`<option value="${d.id}" ${d===device?'selected':''}>${esc(d.label)}</option>`).join('')}</select>
      <select aria-label="按目录筛选推送" id="push-folder" ${device?'':'disabled'}><option value="">全部目录</option>
      ${(device?.folders||[]).map(f=>`<option value="${f.id}" ${f===folder?'selected':''}>${esc(f.label)}</option>`).join('')}</select>
    </div></div>
    <p class="hint">每个目录保留最近 20 次结果。已推送表示电脑已完成本轮检查和中转投递，上传云端请看下方 NAS 运行记录。</p>
    ${rows.length?`<div class="table-wrap"><table><thead><tr><th>上报时间</th><th>设备</th><th>目录</th><th>状态</th><th>本地容量</th><th>本次推送</th></tr></thead>
    <tbody>${rows.map(r=>`<tr><td>${esc(r.at)}</td><td>${esc(r.device)}</td><td>${esc(r.folder)}</td><td>${r.ok?'已推送':'推送失败'}</td><td>${r.ok?r.files+' 个 · '+fmtBytes(r.bytes):'—'}</td><td>${r.sent==null?'—':r.sent+' 个 · '+fmtBytes(r.sent_bytes)}</td></tr>`).join('')}</tbody></table></div>`:'<p class="hint">暂无推送记录。</p>'}
    </div>`;
}

function viewRuns() {
  const rows = S.runsCache || [];
  const jobOptions = ['<option value="">全部任务</option>']
    .concat(S.jobs.map((j) => `<option value="${j.id}" ${String(S.runFilter) === String(j.id) ? 'selected' : ''}>${esc(j.name)}</option>`))
    .join('');
  return `
    ${pushHistory()}
    <div class="panel" data-runs-panel>
      <div class="inline" style="justify-content:space-between">
        <h2 style="margin:0">NAS 运行记录</h2>
        <div class="inline">
          <label class="visually-hidden" for="run-filter">按任务筛选运行记录</label>
          <select id="run-filter" style="width:200px">${jobOptions}</select>
          <button class="small" data-act="reload-runs" ${S.busy.reloadRuns ? 'disabled' : ''}>${S.busy.reloadRuns ? '刷新中…' : '刷新'}</button>
        </div>
      </div>
      <div data-runs-content>${runsContentHtml(rows)}</div>
    </div>
    ${S.log.runId ? viewLogPanel() : ''}`;
}

function viewLogPanel() {
  return `<div class="panel">
    <div class="inline" style="justify-content:space-between">
      <h2 style="margin:0">运行 #${S.log.runId} 日志</h2>
      <div class="row-actions">
        <button class="small" data-act="reload-log" ${S.busy.reloadLog ? 'disabled' : ''}>${S.busy.reloadLog ? '刷新中…' : '刷新'}</button>
        <button class="small" data-act="close-log">关闭</button>
      </div>
    </div>
    <div class="log" id="log-box">${esc(S.log.text || '')}</div>
  </div>`;
}

async function openLog(runId) {
  snapshotForms();
  clearInterval(S.log.timer);
  S.log = { runId, offset: 0, timer: null, text: '' };
  S.view = 'runs';
  syncUrl('runs');
  try {
    await loadRuns();
    await pollLog();
  } catch (e) {
    if (S.csrf) toast(e.message, true);
  }
  render();
  // 同一个全局 timer 只轮询当前打开的日志，切换日志时先清掉旧的。
  if (S.log.runId && S.csrf) S.log.timer = setInterval(pollLog, 3000);
}

async function pollLog() {
  if (!S.log.runId) return;
  try {
    const res = await api(`/runs/${S.log.runId}/log?offset=${S.log.offset}`);
    if (!S.log.runId) return;
    S.log.offset = res.offset;
    if (res.text) S.log.text += res.text;
    const box = document.getElementById('log-box');
    if (box) {
      const atBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 32;
      box.textContent = S.log.text;
      if (atBottom) box.scrollTop = box.scrollHeight;
    }
  } catch (e) {
    S.online = false;
  }
}

async function loadRuns() {
  const q = S.runFilter ? `?job_id=${S.runFilter}&limit=100` : '?limit=100';
  const res = await api('/runs' + q);
  S.runsCache = res.items || [];
}

async function refreshRunsIfActive() {
  if (S.view !== 'runs' || S.busy.loadRuns) return;
  S.busy.loadRuns = true;
  try {
    await loadRuns();
    // 只替换记录区域，保留筛选框焦点和页面位置。
    if (S.view === 'runs' && !updateRunsContent()) render();
  } catch (e) { /* 自动刷新失败时保留旧数据，避免打断操作 */ }
  finally { S.busy.loadRuns = false; }
}

async function refreshDashboardIfActive() {
  if (!S.csrf || S.view !== 'dashboard' || document.hidden || S.busy.overview || S.busy.refresh) return;
  S.busy.overview = true;
  try {
    const ov = await api('/overview?transfers=true');
    if (S.view === 'dashboard' && JSON.stringify(ov) !== JSON.stringify(S.overview)) {
      S.overview = ov;
      render();
    }
  } catch (e) { /* 后台刷新失败保留当前页面，会话过期由 api() 统一处理 */ }
  finally { S.busy.overview = false; }
}

function startRunsPolling() {
  if (S.runsTimer) return;
  S.runsTimer = setInterval(() => {
    refreshRunsIfActive();
    refreshDashboardIfActive();
  }, 5000);
}

// ---------- 目的地 ----------

async function loadInbound() {
  if (S.busy.loadInbound) return;
  S.busy.loadInbound = true;
  try {
    const [list, src] = await Promise.all([api('/inbound'), api('/inbound/source')]);
    S.inbound.items = list.items || [];
    S.inbound.source = src;
    if (S.inbound.focusJob) {
      try {
        S.inbound.detail = await api('/inbound/' + S.inbound.focusJob);
      } catch (e) {
        S.inbound.detail = null;
      }
    }
  } catch (e) {
    S.inbound.items = [];
    S.inbound.source = null;
  } finally {
    S.busy.loadInbound = false;
  }
}

// 入站源表单里的默认参数（新建备份计划时用它预填）
function inboundDefaults() {
  const s = S.inbound.source && S.inbound.source.source;
  const d = (s && s.defaults) || {};
  return {
    isolate_after: d.isolate_after == null ? 3 : d.isolate_after,
    budget_bytes: d.budget_bytes == null ? 0 : d.budget_bytes,
    reserve_bytes: d.reserve_bytes == null ? 5368709120 : d.reserve_bytes,
    pressure_batch: d.pressure_batch == null ? 8 : d.pressure_batch,
  };
}

function readInboundSourceForm() {
  const val = (id) => ((document.getElementById(id) || {}).value || '');
  const num = (id, fallback) => {
    const raw = val(id);
    const n = Number(raw);
    return raw === '' || Number.isNaN(n) ? fallback : n;
  };
  return {
    path: val('ib-path').trim(),
    defaults: {
      isolate_after: num('ib-isolate', 3),
      budget_bytes: num('ib-budget', 0),
      reserve_bytes: num('ib-reserve', 5368709120),
      pressure_batch: num('ib-batch', 8),
    },
  };
}

function inboundRemoteRoot(dest) {
  const root = dest.root.replace(/\/+$/, '');
  return root.endsWith('/backup') ? root : root + '/backup';
}

function suggestRemote() {
  const f = S.inbound.form;
  if (!f?.autoRemote || f.id) return;
  const dest = S.dests.find(d => d.id === Number(document.getElementById('iq-dest').value));
  if (!dest) return;
  f.remote_dir = inboundRemoteRoot(dest);
  document.getElementById('iq-remote').value = f.remote_dir;
}

function snapshotInboundForm() {
  if (!S.inbound.form) return;
  // 表单没渲染时（切到了别的页签）什么都不读：否则会把别处的 #s-kind 当成自己的调度。
  if (!document.getElementById('iq-name')) return;
  const f = S.inbound.form;
  const val = (id) => {
    const el = document.getElementById(id);
    return el ? el.value : null;
  };
  f.advanced = document.getElementById('iq-advanced')?.open;
  const name = val('iq-name');
  if (name != null) f.name = name;
  const dest = val('iq-dest');
  if (dest != null) f.destination_id = Number(dest);
  const remote = val('iq-remote');
  if (remote != null) f.remote_dir = remote;
  const subdir = val('iq-subdir');
  if (subdir != null) f.subdir = subdir;
  const exclude = val('iq-exclude');
  if (exclude != null) f.exclude = exclude.split(',').map((s) => s.trim()).filter(Boolean);
  const enabled = document.getElementById('iq-enabled');
  if (enabled) f.enabled = enabled.checked;
  if (document.getElementById('s-kind')) f.cron = readSchedule();
  const num = (id, fallback) => {
    const raw = val(id);
    const n = Number(raw);
    return raw == null || raw === '' || Number.isNaN(n) ? fallback : n;
  };
  f.inbound = {
    isolate_after: num('iq-isolate', 3),
    budget_bytes: num('iq-budget', 0),
    reserve_bytes: num('iq-reserve', 5368709120),
    pressure_batch: num('iq-batch', 8),
  };
}

// 转移脚本面板的输入草稿：只存在页面内存里，绝不落库/上云。
// 表单没渲染时（切到了别的页签）什么都不读，避免把别的页签的输入当成自己的。
function snapshotInboundPlanForm() {
  if (!S.inbound.plan) return;
  const device = document.getElementById('ip-device');
  const mount = document.getElementById('ip-mount');
  const sources = document.getElementById('ip-sources');
  if (!device || !mount || !sources) return;
  S.inbound.plan.device = device.value;
  S.inbound.plan.mount = mount.value;
  S.inbound.plan.sources = sources.value;
}

function readInboundQueueForm() {
  snapshotInboundForm();
  const f = S.inbound.form || {};
  const inbound = f.inbound || inboundDefaults();
  return {
    id: f.id || null,
    name: (f.name || '').trim(),
    enabled: f.enabled !== false,
    destination_id: Number(f.destination_id || 0),
    remote_dir: (f.remote_dir || '').trim(),
    cron: (f.cron || '').trim() || null,
    subdir: (f.subdir || '').trim() || null,
    exclude: (f.exclude || []).length ? f.exclude : null,
    inbound,
  };
}

function fmtBytes(n) {
  n = Number(n || 0);
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let i = 0;
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
  return (i === 0 ? n : n.toFixed(1)) + ' ' + units[i];
}

function inboundBadge(pressure, quarantined, pending) {
  if (pressure) return '<span class="badge bad">队列受压</span>';
  if (pending > 0) return '<span class="badge warn">待确认删除</span>';
  if (quarantined > 0) return '<span class="badge warn">有隔离文件</span>';
  return '<span class="badge ok">正常</span>';
}

function viewInboundSource() {
  const s = S.inbound.source;
  const src = s && s.source;
  const w = (s && s.writable) || {};
  const ready = w.exists && w.writable;
  const d = inboundDefaults();
  if (!src) {
    return `<div class="panel">
      <h2 style="margin:0 0 8px">投递目录</h2>
      <div class="warnbox">${ready ? '保存后即可创建备份计划。' : '接收存储未就绪，请检查部署挂载和写入权限。' + esc(w.reason || '')}</div>
      <div class="grid2">
        <div><label for="ib-path">投递目录（容器内路径）</label>
          <div class="inline"><input id="ib-path" class="mono" value="${esc(w.path || '/upload')}" placeholder="/upload">
          <button class="small" data-act="inbound-pick">浏览</button></div></div>
        <div></div>
      </div>
      <div style="margin-top:14px"><button class="primary" data-act="inbound-save-source" ${S.busy.saveInboundSource ? 'disabled' : ''}>
        ${S.busy.saveInboundSource ? '保存中…' : '保存投递目录'}</button></div>
      <p class="hint">这个目录必须<b>可写</b>：文件上传成功后会被删掉，队列才能排空。</p>
    </div>`;
  }
  return `<div class="panel">
    <div class="inline">
      <h2 style="margin:0">接收存储</h2>
      ${ready ? '<span class="badge ok">已就绪</span>' : '<span class="badge bad">请检查挂载和权限</span>'}
      ${ready ? '' : `<span class="mono">${esc(src.path)}</span>`}
    </div>
    <details class="ib-settings" ${!ready || S.localPick?.target === 'inbound-source' ? 'open' : ''}>
    <summary>存储与默认参数</summary>
    <div class="grid2" style="margin:6px 0 12px">
      <div><label for="ib-path">投递目录（容器内路径）</label>
        <div class="inline"><input id="ib-path" class="mono" value="${esc(src.path)}">
        <button class="small" data-act="inbound-pick">浏览</button></div></div>
      <div></div>
    </div>
    ${!w.writable && w.reason ? `<div class="warnbox">${esc(w.reason)}</div>` : ''}
    <p class="hint">所有队列共享这个目录；每个队列用自己的子目录（按名称派生），互不干扰。
      队列任务会把下面的默认值拷贝一份，改这里不影响已建队列。</p>
    <div class="grid2">
      <div><label for="ib-isolate">连续失败几轮后隔离</label>
        <input id="ib-isolate" type="number" min="1" max="20" value="${esc(d.isolate_after)}"></div>
      <div><label for="ib-budget">单轮上传预算（字节，0=不限）</label>
        <input id="ib-budget" type="number" min="0" value="${esc(d.budget_bytes)}"></div>
      <div><label for="ib-reserve">磁盘保留空间（字节）</label>
        <input id="ib-reserve" type="number" min="0" value="${esc(d.reserve_bytes)}"></div>
      <div><label for="ib-batch">受压时单批文件数</label>
        <input id="ib-batch" type="number" min="1" max="512" value="${esc(d.pressure_batch)}"></div>
    </div>
    <div style="margin-top:14px"><button class="primary" data-act="inbound-save-source" ${S.busy.saveInboundSource ? 'disabled' : ''}>
      ${S.busy.saveInboundSource ? '保存中…' : '保存默认参数'}</button>
      <button class="small danger" data-act="inbound-clear-source">清除设置</button></div>
    </details>
  </div>`;
}

function viewInboundQueueForm() {
  const f = S.inbound.form;
  if (!f) return '';
  const destOptions = S.dests.map((d) =>
    `<option value="${d.id}" ${String(d.id) === String(f.destination_id) ? 'selected' : ''}>${esc(d.name)} (${esc(d.address)})</option>`
  ).join('');
  const ib = f.inbound || inboundDefaults();
  return `<div class="panel">
    <h2>${f.id ? '编辑备份计划' : '新建备份计划'}</h2>
    ${S.error ? `<div class="errbox">${esc(S.error)}</div>` : ''}
    <div class="grid2">
      ${field('计划名称', 'iq-name', f.name, '例如：jin-nas')}
      <div><label for="iq-dest">目的地</label><select id="iq-dest">${destOptions || '<option value="">（先配置目的地）</option>'}</select></div>
      ${field('远端目录', 'iq-remote', f.remote_dir, '/115open/backup')}
    </div>
    <p class="hint">云端目录下直接按设备名存放。多个计划共用同一云端目录时，请使用不同的设备名。</p>
    ${renderSchedule(f.cron || '')}
    <details class="ib-settings" id="iq-advanced" ${f.advanced ? 'open' : ''}>
    <summary>高级设置</summary>
    ${field('共享子目录（留空按计划名生成）', 'iq-subdir', f.subdir, '自动生成')}
    <label for="iq-exclude">排除规则（glob，逗号分隔；留空=默认规则）</label>
    <input id="iq-exclude" value="${esc((f.exclude || []).join(','))}" placeholder="留空使用默认排除（含 *.part / *.tmp / qm_push.*）">
    <div class="grid2" style="margin-top:12px">
      <div><label for="iq-isolate">连续失败几轮后隔离</label>
        <input id="iq-isolate" type="number" min="1" max="20" value="${esc(ib.isolate_after)}"></div>
      <div><label for="iq-budget">单轮上传预算（字节，0=不限）</label>
        <input id="iq-budget" type="number" min="0" value="${esc(ib.budget_bytes)}"></div>
      <div><label for="iq-reserve">磁盘保留空间（字节）</label>
        <input id="iq-reserve" type="number" min="0" value="${esc(ib.reserve_bytes)}"></div>
      <div><label for="iq-batch">受压时单批文件数</label>
        <input id="iq-batch" type="number" min="1" max="512" value="${esc(ib.pressure_batch)}"></div>
    </div>
    </details>
    <label class="check" style="margin-top:10px"><input type="checkbox" id="iq-enabled" ${f.enabled !== false ? 'checked' : ''}> 启用（定时任务只跑启用的）</label>
    <div class="warnbox">上传成功后自动清理共享中的副本，电脑原文件保留。云端只保留最新版本。</div>
    <div style="margin-top:16px" class="row-actions">
      <button class="primary" data-act="inbound-save-queue" ${!S.dests.length || S.busy.saveInbound ? 'disabled' : ''}>
        ${S.busy.saveInbound ? '保存中…' : !f.id || S.inbound.plan ? '保存并填写设备' : '保存'}</button>
      <button data-act="inbound-cancel-queue" ${S.busy.saveInbound ? 'disabled' : ''}>取消</button>
    </div>
  </div>`;
}

function defaultInboundJob(dest) {
  const name = '多设备备份';
  return {
    name, enabled: true, destination_id: dest.id, cron: '0 * * * *',
    remote_dir: inboundRemoteRoot(dest),
  };
}

function inboundSteps(step) {
  return `<ol class="ib-steps" aria-label="备份设置进度">
    ${['备份位置', '设备与目录', '下载与执行'].map((label, i) =>
      `<li ${step === i ? 'aria-current="step"' : ''}>${step > i ? '✓' : i + 1} ${label}</li>`).join('')}
  </ol>`;
}

function viewInbound() {
  const items = S.inbound.items || [];
  const src = S.inbound.source && S.inbound.source.source;
  const sourcePanel = viewInboundSource();
  const formPanel = viewInboundQueueForm();
  const newBtn = src && S.inbound.source.writable?.exists && S.inbound.source.writable.writable && !S.inbound.form
    ? `<button class="small" data-act="inbound-new-queue" ${S.dests.length ? '' : 'disabled title="先配置目的地"'}>另建独立计划</button>`
    : '';
  const picker = S.localPick && S.localPick.target === 'inbound-source' ? viewLocalPicker() : '';

  const p = S.inbound.plan;
  if (formPanel) return (!items.length || p || !S.inbound.form.id ? inboundSteps(0) : '') + formPanel;
  if (p) {
    const job = items.find(it => it.job_id === p.jobId);
    if (job) return inboundSteps(p.result ? 2 : 1) + viewInboundPlan(job);
  }
  if (!items.length) {
    const start = inboundSteps(0) + sourcePanel + picker;
    if (!newBtn) return start;
    if (!S.dests.length) {
      if (S.destForm) return start + viewDestForm(true);
      return start + `<div class="panel"><h2>连接云端存储</h2>
        <p>先填写 CD2 地址、根路径和凭据。保存后将在这里继续设置备份位置。</p>
        <button class="primary" data-act="new-dest">配置 CD2 目的地</button></div>`;
    }
    const destinations = S.dests.map(d => {
      const path = esc(defaultInboundJob(d).remote_dir);
      return S.dests.length === 1 ? path : `<option value="${d.id}" ${S.inbound.firstDest === d.id ? 'selected' : ''}>${esc(d.name)} · ${path}</option>`;
    }).join('');
    return start + `<div class="panel">
      <h2>确认备份位置</h2>
      <label>云端目录</label>
      ${S.dests.length === 1 ? `<div class="mono">${destinations}</div>` : `<select id="ib-first-dest" aria-label="选择目的地">${destinations}</select>`}
      <p>每小时整点上传，云端目录下按设备名分开存放，例如 <span class="mono">pc-test/D/</span>。</p>
      <p class="hint">请先通过 SMB 共享中转目录。上传后清理共享副本，电脑原文件保留，云端只保留最新版本。</p>
      <div class="row-actions">
        <button class="primary" data-act="inbound-save-queue" data-default="1" ${S.busy.saveInbound ? 'disabled' : ''}>下一步 · 创建计划并添加设备</button>
      </div>
      <details class="ib-settings"><summary>自定义云端目录或上传时间</summary>
        <button data-act="inbound-new-queue" ${S.busy.saveInbound ? 'disabled' : ''}>自定义计划</button>
      </details>
    </div>`;
  }
  const cards = items.map((it) => {
    const focused = S.inbound.focusJob === it.job_id;
    const devices = it.devices || [];
    const schedule = it.enabled ? (it.cron === '0 * * * *' ? '每小时整点' : describeCronExpr(it.cron)) : '已暂停';
    const st = it.stats || {};
    const snapshot = it.scan_at && !it.running && !st.scan_incomplete &&
      (st.scanned === 0 || st.initial_backlog > 0 || st.skipped === st.scanned);
    return `<div class="panel">
      <div class="inline" style="justify-content:space-between">
        <div class="inline">
          <h2 style="margin:0">计划 · ${esc(it.name)}</h2>
          ${it.waiting_for_push && it.enabled && !it.running ? '<span class="badge">等待设备推送</span>' :
            st.scan_incomplete ? '<span class="badge bad">扫描不完整</span>' :
            it.last_run && !it.running && it.last_run.status !== 'success' ? '<span class="badge warn">上轮未全部成功</span>' :
            inboundBadge(it.pressure, it.quarantined, it.pending_deletions)}
          ${it.running ? '<span class="badge run">运行中</span>' : ''}
          ${!it.enabled ? '<span class="badge warn">已停用</span>' : ''}
        </div>
        <div class="row-actions">
          <button class="small primary" data-act="inbound-plan-open" data-id="${it.job_id}">${S.inbound.drafts.has(it.job_id) ? '继续设置脚本' : '旧版固定脚本'}</button>
          <button class="small" data-act="inbound-focus" data-id="${it.job_id}">${focused ? '收起' : '设备管理'}</button>
          <button class="small" data-act="inbound-edit" data-id="${it.job_id}">计划设置</button>
          <button class="small" data-act="inbound-run" data-id="${it.job_id}" ${it.running ? 'disabled' : ''}>立即上传本计划</button>
        </div>
      </div>
      <p class="hint">NAS 上传 · ${esc(schedule)}　云端目录 · ${esc(it.remote_dir)}</p>
      ${devices.length ? `<div class="table-wrap"><table>
        <thead><tr><th>设备名</th><th>最近成功上传</th><th>所属计划</th></tr></thead>
        <tbody>${devices.map(d => `<tr><td><strong>${esc(d.name)}</strong></td>
          <td>${esc(d.last_success || '暂无成功记录')}</td><td>${esc(it.name)}</td></tr>`).join('')}</tbody>
      </table></div>` : '<p>在电脑上运行下载的脚本，再等待定时上传或点击「立即上传本计划」。NAS 扫描后会自动显示设备。</p>'}
      ${it.quarantined || it.pending_deletions ? `<p class="warnbox">隔离 ${it.quarantined} 个 · 待确认删除 ${it.pending_deletions} 条，请在「设备管理」处理。</p>` : ''}
      ${it.pressure ? '<div class="warnbox">中转目录剩余空间不足，请检查磁盘空间。</div>' : ''}
      <details class="ib-settings"><summary>运行统计与路径</summary>
      <div class="kv">
        <div><span>源目录</span><span class="mono">${esc(it.source)}</span></div>
        <div><span>远端目录</span><span class="mono">${esc(it.remote_dir)}</span></div>
        <div><span>本轮剩余估算</span><span>${snapshot ? `${it.backlog_files} 个 · ${fmtBytes(it.backlog_bytes)}` : '—'}</span></div>
        <div><span>扫描 / 待处理 / 已上传</span><span>${snapshot ? `${st.scanned} / ${st.initial_backlog} / ${st.uploaded}` : '—'}</span></div>
        <div><span>扫描时暂缓</span><span>${snapshot ? st.settling + ' 个' : '—'}</span></div>
        <div><span>扫描时间</span><span>${esc(it.scan_at || '—')}</span></div>
        <div><span>扫描时可用空间</span><span>${st.free_bytes == null ? '—' : fmtBytes(st.free_bytes)}</span></div>
        <div><span>隔离</span><span>${it.quarantined} 个</span></div>
        <div><span>待确认删除</span><span>${it.pending_deletions} 条</span></div>
        <div><span>最近运行</span><span>${it.last_run ? esc(it.last_run.started_at_text || '') + ' · ' + esc(it.last_run.status || '') : '尚未运行'}</span></div>
      </div>
      <p class="hint">剩余量按本轮扫描的待处理文件扣除已上传文件估算，含暂缓和隔离项。扫描后的新投递将在下轮统计。</p>
      </details>
      ${focused ? `<div id="ib-detail">${viewInboundDetail()}</div>` : ''}
    </div>`;
  }).join('');
  const more = newBtn ? `<details class="panel ib-settings">
    <summary>高级设置 · 多个备份计划</summary>
    <p class="hint">添加电脑请在「设备管理」中点击「添加设备」。只有需要单独的云端目录或上传时间时才需要另建计划。</p>
    ${newBtn}
  </details>` : '';
  return newBtn ? cards + more + sourcePanel + picker : sourcePanel + picker + cards;
}

function viewInboundDetail() {
  const d = S.inbound.detail;
  if (!d) return '<p class="hint">正在加载详情…</p>';
  const devices = (d.devices || []).map((dv) => `<tr>
    <td class="mono">${esc(dv.name)}</td>
    <td>${dv.trusted ? '<span class="badge ok">允许自动删除</span>' : '<span class="badge warn">人工审批</span>'}</td>
    <td>${esc(dv.last_seen || '—')}</td>
    <td>${esc(dv.last_success || '暂无记录')}</td>
    <td>${dv.failed ? `<span class="badge warn">${dv.failed} 项异常 · ${dv.isolated} 隔离</span>` : '无失败记录'}</td>
    <td class="row-actions">
      <button class="small" data-act="receipt-key" data-id="${d.job.id}" data-name="${esc(dv.name)}">${dv.receipts_enabled ? '重置回执密钥' : '启用回执'}</button>
      ${dv.receipts_enabled ? `<button class="small" data-act="receipt-revoke" data-id="${d.job.id}" data-name="${esc(dv.name)}">撤销回执</button>` : ''}
    </td>
    <td class="row-actions">
      <button class="small" data-act="inbound-trust" data-id="${d.job.id}" data-name="${esc(dv.name)}" data-trusted="${dv.trusted ? '0' : '1'}">
        ${dv.trusted ? '撤销自动删除' : '允许自动删除云端文件'}
      </button>
    </td>
  </tr>`).join('');
  const failures = (d.failures || []).map((f) => `<tr>
    <td class="mono">${esc(f.rel)}</td>
    <td>${esc(f.device || '—')}</td>
    <td>${f.attempts}</td>
    <td>${f.quarantined ? '<span class="badge bad">已隔离</span>' : '<span class="badge warn">重试中</span>'}</td>
    <td class="sortcell">${esc(f.last_error || '')}</td>
    <td><button class="small" data-act="inbound-release" data-id="${d.job.id}" data-rel="${esc(f.rel)}">放行</button></td>
  </tr>`).join('');
  const dels = (d.deletions || []).filter((x) => x.status === 'pending_confirm' || x.status === 'pending' || x.status === 'failed').map((x) => `<tr>
    <td class="mono">${esc(x.rel)}</td>
    <td>${esc(x.device || '—')}</td>
    <td>${esc(x.status)}</td>
    <td class="sortcell">${esc(x.reason || '')}</td>
    <td class="row-actions">
      ${x.status === 'pending_confirm' ? `<button class="small" data-act="inbound-confirm" data-id="${d.job.id}" data-entry="${x.id}">仅确认本次删除</button>
      <button class="small" data-act="inbound-reject" data-id="${d.job.id}" data-entry="${x.id}">拒绝</button>` : ''}
    </td>
  </tr>`).join('');

  const planBtn = `<div class="inline" style="justify-content:space-between;align-items:center;margin:8px 0">
    <h3 style="margin:0">设备</h3>
    <button class="small" data-act="receipt-key" data-id="${d.job.id}">生成只读回执</button>

  </div>`;


  return `<div style="margin-top:16px">
    ${planBtn}
    <p class="hint">回执仅允许查询本设备的备份状态。下载的配置含密钥，请放在备份源与共享之外。推送时使用 <code>--receipt-config 文件路径</code>，Windows 使用 <code>-ReceiptConfig 文件路径</code>。删除权限需单独确认。</p>

    ${devices ? `<div class="table-wrap"><table>
      <thead><tr><th>设备</th><th>删除权限</th><th>最近可见</th><th>最近成功上传</th><th>失败记录</th><th>只读回执</th><th>删除授权</th></tr></thead>
      <tbody>${devices}</tbody></table></div>` : '<p class="hint">还没有设备推送过文件。设备名取投递目录的第一层子目录名。</p>'}
    <h3 style="margin:16px 0 8px">失败与隔离</h3>
    <p class="hint">多数是上传途中被改写的文件：内容（大小/时间）一变下一轮会自动放行；连续失败达到阈值才需要人工放行。</p>
    ${failures ? `<div class="table-wrap"><table>
      <thead><tr><th>文件</th><th>设备</th><th>失败轮数</th><th>状态</th><th>最后错误</th><th></th></tr></thead>
      <tbody>${failures}</tbody></table></div>` : '<p class="hint">没有失败记录。</p>'}
    <h3 style="margin:16px 0 8px">删除请求</h3>
    <p class="hint">脚本写的删除标记先落库、再执行；本地仍有同名文件的请求会被忽略（可能是新版本）。跨设备的请求必须人工确认。</p>
    ${dels ? `<div class="table-wrap"><table>
      <thead><tr><th>路径</th><th>设备</th><th>状态</th><th>原因</th><th></th></tr></thead>
      <tbody>${dels}</tbody></table></div>` : '<p class="hint">没有待处理的删除请求。</p>'}
  </div>`;
}

function clientMount(platform) {
  if (platform === 'windows') return S.inbound.source?.smb_share || '';
  return platform === 'macos' ? '/Volumes/quantumark-inbox' : '/mnt/quantumark-inbox';
}

function newDevicePlan(jobId) {
  const platform = /Win/.test(navigator.platform) ? 'windows' : /Mac/.test(navigator.platform) ? 'macos' : 'linux';
  return { jobId, platform, minutes: 30, mount: clientMount(platform), device: '', sources: '' };
}

function clientFile(p) {
  return `quantumark-${p.jobId}-${p.result.device}.${p.platform === 'windows' ? 'cmd' : 'py'}`;
}

function viewInboundPlan(job) {
  const p = S.inbound.plan;
  const jobId = job.job_id;
  const win = p.platform === 'windows';
  const r = p.result;
  const commands = r && r.commands && r.commands.length
    ? `<div class="table-wrap" style="margin-top:10px"><table>
        <thead><tr><th>源目录</th><th>共享内子目录</th><th>共享目标路径</th><th>云端路径</th></tr></thead>
        <tbody>${r.commands.map((c) => `<tr>
          <td class="mono">${esc(c.src)}</td>
          <td class="mono">${esc(c.subdir)}</td>
          <td class="mono">${esc(c.local_dest)}</td>
          <td class="mono">${esc(c.remote_prefix)}</td>
        </tr>`).join('')}</tbody></table></div>`
    : '';
  const warnings = r && r.warnings && r.warnings.length
    ? `<div class="warnbox" style="margin-top:10px">${r.warnings.map((w) => `<div>${esc(w)}</div>`).join('')}</div>`
    : '';
  const run = r ? (win ? '.\\' : 'python3 ') + clientFile(p) : '';
  const install = win ? ' -Install' : ' --install';
  const remove = win ? ' -Uninstall' : ' --uninstall';
  return `<div class="panel ib-device" id="ip-panel">
    <div class="inline" style="justify-content:space-between">
      <h2 style="margin:0">${r ? '核对路径并下载脚本' : '填写设备与备份目录'}</h2>
      <button class="small" data-act="inbound-plan-pause" ${p.busy ? 'disabled' : ''}>暂存并返回计划</button>
    </div>
    <p>所属计划 · <strong>${esc(job.name)}</strong>　云端目录 · <span class="mono">${esc(job.remote_dir)}</span></p>
    ${!job.enabled || !job.cron ? '<p class="warnbox">计划未启用定时上传，请修改计划或手动运行。</p>' : ''}
    ${!r ? `<p>请将 NAS 上的中转目录通过 SMB 共享给这台电脑。默认目录是部署目录下的 inbox，${win ? '填写共享根路径' : '先挂载共享，再填写挂载点'}，无需拼接计划名和设备名。</p>
    <p class="hint" id="ip-device-hint">每台电脑使用唯一的设备名，可用英文字母、数字、点、短横线和下划线。</p>
    <fieldset ${p.busy ? 'disabled' : ''}>
    <div class="grid2">
      <div><label for="ip-os">操作系统</label><select id="ip-os">
        ${[['windows','Windows'],['macos','macOS'],['linux','Linux']].map(([v, t]) =>
          `<option value="${v}" ${p.platform === v ? 'selected' : ''}>${t}</option>`).join('')}
      </select></div>
      <div><label for="ip-device">设备名</label>
        <input id="ip-device" aria-describedby="ip-device-hint" value="${esc(p.device)}" placeholder="office-pc"></div>
      <div><label for="ip-mount">${win ? 'SMB 共享根路径' : '电脑上的 SMB 挂载点'}</label>
        <input id="ip-mount" class="mono" value="${esc(p.mount)}" placeholder="${win ? '\\\\nas\\inbox' : clientMount(p.platform)}"></div>
      <div><label for="ip-minutes">执行方式</label><select id="ip-minutes">
        <option value="0" ${!p.minutes ? 'selected' : ''}>手动执行</option>
        ${[15,30,60,120].map(n => `<option value="${n}" ${n === p.minutes ? 'selected' : ''}>每 ${n} 分钟</option>`).join('')}
      </select></div>
    </div>
    <label for="ip-sources">电脑上的备份目录（每行一个，保留完整层级）</label>
    <textarea id="ip-sources" rows="3" class="mono" placeholder="${win ? 'D:\\Photos&#10;E:\\Documents' : '/home/user/photos'}">${esc(p.sources)}</textarea>
    <p class="hint">草稿只在当前网页中保留，刷新或关闭后需要重填。</p>
    <div class="row-actions">
      <button data-act="inbound-edit" data-id="${jobId}">上一步 · 修改计划</button>
      <button class="primary" data-act="inbound-plan-generate" data-id="${jobId}">${p.busy ? '生成中…' : '下一步 · 核对路径'}</button>
    </div>
    </fieldset>
    ${p.error ? `<div class="errbox">${esc(p.error)}</div>` : ''}` : `<div id="ip-output">
      <p>${esc(p.device)} · ${esc(p.mount)}</p>
      ${commands}${warnings}
      <p class="hint">请将脚本保存到备份目录以外。${win ? '确认能访问共享后，双击 .cmd 即可推送一次，窗口会保留运行结果。' : '挂载共享并确认已安装 Python 3，在脚本所在目录打开终端。'}</p>
      <button class="primary" data-act="inbound-download">下载脚本 · ${esc(clientFile(p))}</button>
      ${win && !p.minutes ? '' : `<p>${p.minutes ? `${win ? '在脚本所在目录打开 PowerShell，执行以下命令' : ''}注册系统定时任务，每 ${p.minutes} 分钟推送一次` : '手动推送一次'}</p>
      <div class="inline">
        <input id="ip-command" class="mono" aria-label="执行命令" readonly value="${esc(p.minutes ? run + install : run)}">
        <button data-act="copy" data-target="ip-command">复制命令</button>
      </div>`}
      ${p.minutes ? `<details class="ib-settings"><summary>手动推送和取消定时</summary>
        <p>推送一次　<code>${esc(run)}</code></p>
        <p>取消定时任务　<code>${esc(run + remove)}</code></p>
      </details>` : ''}
      <p class="hint">电脑推送到共享后，回到「${esc(job.name)}」点击「立即上传本计划」或等待定时上传。</p>
      <div class="row-actions">
        <button data-act="inbound-plan-back">上一步 · 修改设备</button>
        <button data-act="inbound-plan-close">完成并返回设备列表</button>
      </div>
    </div>`}
  </div>`;
}

function viewDests() {
  const rows = S.dests.map((d) => `<tr>
      <td>${esc(d.name)}</td>
      <td data-label="CD2 地址" class="mono">${esc(d.address)}</td>
      <td data-label="根路径 / 清单" class="mono">${esc(d.root)}<div class="sortcell">${d.manifest_synced_at_text ? '清单已同步：' + esc(d.manifest_synced_at_text) : '清单尚未同步'}</div>
        <div class="sortcell mono">${esc(d.manifest_remote_path || (d.root.replace(/\/+$/, '') + '/quantumark/config/quantumark-manifest.json'))}</div>
        ${d.manifest_cleanup_hint ? `<div class="sortcell">${esc(d.manifest_cleanup_hint)}</div>` : ''}</td>
      <td data-label="凭据">${esc(d.secret_masked)}</td>
      <td><div class="row-actions">
        <button class="small" data-act="probe" data-id="${d.id}" ${S.busy['probe-' + d.id] ? 'disabled' : ''}>${S.busy['probe-' + d.id] ? '测试中…' : '测试连接'}</button>
        <button class="small" data-act="selftest" data-id="${d.id}" ${S.busy['selftest-' + d.id] ? 'disabled' : ''}>${S.busy['selftest-' + d.id] ? '自检中…' : '自检'}</button>
        <button class="small" data-act="sync-manifest" data-id="${d.id}" ${S.busy['sync-' + d.id] ? 'disabled' : ''}>${S.busy['sync-' + d.id] ? '同步中…' : '同步清单'}</button>
        <button class="small" data-act="edit-dest" data-id="${d.id}">编辑</button>
        <button class="small danger" data-act="del-dest" data-id="${d.id}" ${S.busy['del-dest-' + d.id] ? 'disabled' : ''}>删除</button>
      </div></td>
    </tr>`).join('');

  return `
    <div class="panel">
      <div class="inline" style="justify-content:space-between">
        <h2 style="margin:0">目的地</h2>
        <button class="primary" data-act="new-dest">新增目的地</button>
      </div>
      ${S.dests.length ? `<div class="table-wrap records"><table><thead><tr><th>名称</th><th>CD2 地址</th><th>根路径 / 清单</th><th>凭据</th><th></th></tr></thead><tbody>${rows}</tbody></table></div>`
        : '<p class="hint">还没有目的地。添加 CloudDrive2 地址和 API Token，即可连接云盘。</p>'}
      <p class="hint">说明：备份管理器只认识 CD2 的地址和令牌，115 的读写都由 CD2 完成。点「同步清单」会把脱敏后的任务配置写入 <span class="mono">&lt;根路径&gt;/quantumark/config/quantumark-manifest.json</span>（不含密码与令牌），备份成功后也会按变更自动同步。根路径建议填备份根目录，例如 <span class="mono">/115open/backup</span>，清单与所有备份都在这里。清单请勿改名或删除，误删后点一次「同步清单」或下次同步会自动重建。</p>
      <p class="hint"><span class="mono">&lt;根路径&gt;/quantumark/</span> 是 QuantumArk 保留目录：勿把用户备份放进去，也勿改名或删除其中内容（含 <span class="mono">config/</span>）。</p>
    </div>
    ${S.destForm ? viewDestForm() : ''}
    ${S.probe ? viewProbe() : ''}
    ${S.selftest ? viewSelftest() : ''}
    ${S.createdToken ? viewCreatedToken() : ''}`;
}

function viewDestForm(inbound = false) {
  const f = S.destForm;
  return `<div class="panel">
    <h2>${f.id ? '编辑目的地' : '新增目的地'}</h2>
    ${S.error ? `<div class="errbox">${esc(S.error)}</div>` : ''}
    <div class="grid2">
      ${field('名称', 'd-name', f.name, 'nas-cd2')}
      ${field('CD2 地址', 'd-address', f.address, 'http://192.168.8.114:19798')}
      ${field('根路径', 'd-root', f.root, '/115open/backup')}
    </div>
    <p class="hint">根路径建议填<strong>备份根目录</strong>，例如 <span class="mono">/115open/backup</span>：配置清单会写到 <span class="mono">&lt;根路径&gt;/quantumark/config/quantumark-manifest.json</span>，与所有备份同处一处。改根路径前请确认该目的地所有任务的远端目录都在新根路径之下（保存时会校验）；旧根路径下的清单不会被自动删除，会在改完后下一次同步时按记录清理或提示手工删除。</p>
    <div class="sep"></div>
    <label for="d-token">API Token（推荐）</label>
    <input id="d-token" type="password" value="${esc(S.destDraftSecrets.token || '')}" autocomplete="new-password" placeholder="${f.id && f.has_secret ? '已设置，留空不修改' : '在 CD2 网页 → 令牌管理里创建'}">
    <p class="hint">需要的权限：列目录、读取（恢复与自检需要）、建文件夹、建文件、写入、改名、删除、查看传输任务（空间信息可选）；建议把令牌根目录限制到 <span class="mono">/115open</span>。</p>
    <div class="sep"></div>
    <h3>或者用 CD2 账号密码（可选）</h3>
    <div class="grid2">
      ${field('CD2 账号', 'd-user', f.user, '登录 CD2 网页的账号')}
      <div><label for="d-pass">CD2 密码</label><input id="d-pass" type="password" value="${esc(S.destDraftSecrets.password || '')}" autocomplete="new-password" placeholder="仅在没填 Token 时使用"></div>
    </div>
    ${inbound ? '' : `<div class="row-actions" style="margin-top:10px">
      <button class="small" data-act="make-token" ${S.busy.makeToken ? 'disabled' : ''}>${S.busy.makeToken ? '生成中…' : '用账号密码生成最小权限 Token'}</button>
    </div>`}
    <div style="margin-top:16px" class="row-actions">
      <button class="primary" data-act="save-dest" ${S.busy.saveDest ? 'disabled' : ''}>${S.busy.saveDest ? '保存中…' : inbound ? '保存并继续' : '保存'}</button>
      ${inbound ? '' : `<button data-act="probe-form" ${S.busy.probeForm ? 'disabled' : ''}>${S.busy.probeForm ? '测试中…' : '测试连接'}</button>`}
      <button data-act="cancel-dest" ${S.busy.saveDest ? 'disabled' : ''}>取消</button>
    </div>
  </div>`;
}

function readDestForm() {
  const val = (id) => (document.getElementById(id) || {}).value || '';
  const f = S.destForm;
  return {
    id: f.id,
    name: val('d-name'),
    address: val('d-address'),
    root: val('d-root'),
    token: val('d-token') || S.destDraftSecrets.token || undefined,
    user: val('d-user') || undefined,
    password: val('d-pass') || S.destDraftSecrets.password || undefined,
  };
}

function viewProbe() {
  const p = S.probe;
  if (p.error) return `<div class="panel"><h2>连接测试</h2><div class="errbox">${esc(p.error)}</div></div>`;
  const r = p.report || {};
  const missing = (p.missing_permissions || []);
  const perms = r.permissions ? `
    <div class="kv">
      <div>列目录</div><div>${r.permissions.list ? '✅' : '❌'}</div>
      <div>读取/下载</div><div>${r.permissions.read ? '✅' : '⚠️（灾难恢复需要）'}</div>
      <div>建文件夹</div><div>${r.permissions.create_folder ? '✅' : '❌'}</div>
      <div>建文件</div><div>${r.permissions.create_file ? '✅' : '❌'}</div>
      <div>改名</div><div>${r.permissions.rename ? '✅' : '❌'}</div>
      <div>删除</div><div>${r.permissions.delete ? '✅' : '❌'}</div>
      <div>查看传输任务</div><div>${r.permissions.transfer_tasks ? '✅' : '❌'}</div>
    </div>` : '<p class="hint">用 CD2 账号密码鉴权时无法查询令牌权限。</p>';
  return `<div class="panel">
    <h2>连接测试</h2>
    <div class="okbox">CD2 已连接：${esc(r.product || 'CloudDrive')} ${esc(r.version || '')}（CloudAPI ${esc(r.cloud_api_version || '?')}）</div>
    ${r.root_exists ? `<div class="okbox" style="margin-top:8px">根路径 ${esc(r.root_path)} 存在</div>`
      : `<div class="warnbox" style="margin-top:8px">根路径 ${esc(r.root_path)} 不存在或不是目录，先检查 CD2 里 115 的路径</div>`}
    ${missing.length ? `<div class="warnbox" style="margin-top:8px">缺少权限：${esc(missing.join('、'))}</div>` : ''}
    ${r.token_root ? `<p class="hint">令牌被限制在：<span class="mono">${esc(r.token_root)}</span></p>` : ''}
    ${r.token_info_error ? `<p class="hint">查不到令牌权限清单（不影响备份）：${esc(r.token_info_error)}</p>` : ''}
    ${r.space ? `<p class="hint">115 空间：已用 ${fmtBytes(r.space.used)} / 共 ${fmtBytes(r.space.total)}，剩余 ${fmtBytes(r.space.free)}</p>` : ''}
    <div class="sep"></div>
    ${perms}
  </div>`;
}

function viewSelftest() {
  const r = S.selftest;
  if (r.error) return `<div class="panel"><div class="inline" style="justify-content:space-between"><h2 style="margin:0">自检</h2><button class="small" data-act="close-selftest">关闭</button></div><div class="errbox">${esc(r.error)}</div></div>`;
  const rows = (r.steps || []).map((st) => `<div class="kv" style="margin:6px 0">
      <div>${st.ok ? '✅' : '❌'} ${esc(st.name)}</div>
      <div class="mono">${esc(st.detail)}</div>
    </div>`).join('');
  return `<div class="panel">
    <div class="inline" style="justify-content:space-between">
      <h2 style="margin:0">自检</h2>
      <button class="small" data-act="close-selftest">关闭</button>
    </div>
    ${r.ok ? '<div class="okbox">全部通过：CD2 API → CD2 → 115 整条链路正常</div>'
           : '<div class="errbox">有步骤没通过，见下面明细</div>'}
    ${rows}
    <p class="hint">自检会在根路径下建一个 _selftest 目录，传一个 64 KiB 随机文件，读回比对后删掉。</p>
  </div>`;
}

function viewCreatedToken() {
  return `<div class="panel">
    <h2>已生成令牌</h2>
    <div class="warnbox">令牌只显示这一次，请立刻复制并填入上面的 Token 输入框。</div>
    <div class="copybox"><input id="new-token" class="mono" value="${esc(S.createdToken)}" readonly>
      <button class="small" data-act="copy" data-target="new-token">复制</button></div>
    <div style="margin-top:10px"><button class="small" data-act="use-new-token">填入表单</button></div>
  </div>`;
}

// ---------- 灾难恢复 ----------

function initRestoreDefaultMode() {
  const r = S.restore;
  if (S.dests.length && !r.address && !r.destination_id) {
    r.mode = 'dest';
    r.destination_id = String(S.dests[0].id);
  } else if (!S.dests.length) {
    r.mode = 'direct';
    r.destination_id = '';
  }
}

function restoreConnPayload() {
  const r = S.restore;
  if (r.mode === 'dest' && r.destination_id) {
    return { destination_id: Number(r.destination_id) };
  }
  return {
    address: (r.address || '').trim(),
    root: (r.root || '').trim(),
    token: (S.restoreSecrets.token || '').trim() || undefined,
    user: (r.user || '').trim() || undefined,
    password: S.restoreSecrets.password || undefined,
  };
}

function restoreKindLabel(kind) {
  return ({
    mirror: '目录镜像',
    archive: '目录归档',
    mysql_dump: 'MySQL 逻辑转储',
    mysql_archive: 'MySQL 数据目录归档',
    mysql_mirror: 'MySQL 数据目录镜像',
  })[kind] || kind;
}

function buildPlanFromInspect(res) {
  const r = S.restore;
  r.planItems = [];
  r.nextItemId = 1;
  r.importConfig = !!res.manifest_found;
  r.applyPolicy = true;
  r.mysql.testResult = null;
  r.mysql.testError = null;
  let mysqlSeeded = false;

  (res.inspected_jobs || []).forEach((ij) => {
    const job = ij.job || {};
    const opts = job.options || {};
    if (ij.mode === 'mirror' || ij.mode === 'mysql_mirror') {
      r.planItems.push({
        id: r.nextItemId++,
        enabled: !!ij.remote_exists,
        kind: ij.mode,
        label: job.name || '目录镜像',
        jobName: job.name || '',
        remote_dir: job.remote_dir || '',
        subdir: '',
        target_dir: ij.suggested_target_dir || '',
        writable: !!(ij.target_writable && ij.target_writable.writable),
        writable_reason: (ij.target_writable && ij.target_writable.reason) || '',
        target_note: ij.target_note || '',
        overwrite_same_size: false,
        remote_exists: !!ij.remote_exists,
        encrypted: false,
        fromManifest: true,
      });
    } else if (ij.mode === 'archive' || ij.mode === 'mysql_archive') {
      const vers = ij.versions || [];
      const first = vers[0] || null;
      r.planItems.push({
        id: r.nextItemId++,
        enabled: !!first,
        kind: ij.mode,
        label: job.name || '归档',
        jobName: job.name || '',
        remote_dir: job.remote_dir || '',
        remote_file: first ? first.path : '',
        versions: vers,
        target_dir: ij.suggested_target_dir || '',
        writable: !!(ij.target_writable && ij.target_writable.writable),
        writable_reason: (ij.target_writable && ij.target_writable.reason) || '',
        target_note: ij.target_note || '',
        remote_exists: vers.length > 0,
        encrypted: !!(first && first.encrypted),
        fromManifest: true,
      });
    } else if (ij.mode === 'mysql_dump') {
      if (!mysqlSeeded) {
        if (opts.host) r.mysql.host = opts.host;
        if (opts.port) r.mysql.port = Number(opts.port);
        if (opts.user) r.mysql.user = opts.user;
        mysqlSeeded = true;
      }
      (ij.databases || []).forEach((db) => {
        const vers = db.versions || [];
        const first = vers[0] || null;
        if (!first) return;
        r.planItems.push({
          id: r.nextItemId++,
          enabled: true,
          kind: 'mysql_dump',
          label: `${job.name || 'MySQL'} / ${db.database}`,
          jobName: job.name || '',
          sourceDb: db.database,
          database: db.database,
          create_database: true,
          remote_file: first.path,
          versions: vers,
          remote_exists: true,
          encrypted: !!first.encrypted,
          fromManifest: true,
        });
      });
    }
  });

  r.jobRemap = ((res.manifest && res.manifest.jobs) || []).map((job) => {
    const opts = job.options || {};
    const mode = job.kind === 'mysql' ? (opts.mode || 'dump') : '';
    const dump = job.kind === 'mysql' && mode === 'dump';
    const fileBased = job.kind === 'mirror' || job.kind === 'archive' || (job.kind === 'mysql' && !dump);
    return {
      name: job.name,
      fileBased,
      dump,
      // 归档包里自带原目录名，解压后内容在「解压目录/原目录名」下
      archiveStyle: job.kind === 'archive' || (job.kind === 'mysql' && mode === 'archive'),
      kindLabel: job.kind === 'mysql'
        ? restoreKindLabel(dump ? 'mysql_dump' : 'mysql_' + mode)
        : restoreKindLabel(job.kind),
      origSource: fileBased ? (opts.source || '') : '',
      sourceOverride: '',
    };
  });
}

// 换机迁移时某个任务的新源目录：手动填过用手动值，否则跟随对应恢复项目的标目录。
function remapSourceFor(r, j) {
  if (j.sourceOverride) return j.sourceOverride;
  const linked = r.planItems.find((it) => it.fromManifest && it.jobName === j.name && typeof it.target_dir === 'string');
  const target = linked && linked.target_dir ? linked.target_dir.replace(/\/+$/, '') : '';
  if (!target) return j.origSource;
  if (j.archiveStyle && j.origSource) {
    return target + '/' + j.origSource.replace(/\/+$/, '').split('/').pop();
  }
  return target;
}

function viewRestore() {
  const r = S.restore;
  const hasDests = S.dests.length > 0;
  const destOpts = S.dests.map((d) =>
    `<option value="${d.id}" ${String(r.destination_id) === String(d.id) ? 'selected' : ''}>${esc(d.name)} (${esc(d.address)} · ${esc(d.root)})</option>`
  ).join('');

  const connBody = r.mode === 'dest' && hasDests ? `
    <label for="r-dest-id">选择已保存的目的地</label>
    <select id="r-dest-id">${destOpts}</select>
    <p class="hint">会直接使用该目的地已保存的 CD2 凭据和根路径。</p>
  ` : `
    <div class="grid2">
      ${field('CD2 地址', 'r-address', r.address, 'http://192.168.8.114:19798')}
      ${field('云端根路径（建议填备份根目录，如 /115open/backup）', 'r-root', r.root, '/115open/backup')}
    </div>
    <label for="r-token">CD2 API Token（推荐，需包含列目录与读取权限）</label>
    <input id="r-token" type="password" value="${esc(S.restoreSecrets.token || '')}" autocomplete="new-password" placeholder="填 API Token（或留空改填下方 CD2 账号密码）">
    <div class="grid2" style="margin-top:8px">
      ${field('或 CD2 账号（可选）', 'r-user', r.user, '仅未填 Token 时使用')}
      <div><label for="r-pass">CD2 密码（可选）</label><input id="r-pass" type="password" value="${esc(S.restoreSecrets.password || '')}" autocomplete="new-password" placeholder="仅在本次恢复期间驻留内存"></div>
    </div>
  `;

  const inspectBox = r.inspectError ? `<div class="errbox" style="margin-top:12px">${esc(r.inspectError)}</div>` : (r.inspect ? viewRestoreInspectStatus(r.inspect) : '');

  return `
    <div class="panel">
      <h2>1. 连接云盘</h2>
      <p class="hint">本地数据（含 <span class="mono">/data</span>）全部丢失时，在新部署的实例上只需填 CD2 连接信息即可自动扫描云端配置清单与历史备份，所有凭据仅在内存使用、不落盘。</p>
      ${hasDests ? `<div class="seg-tabs">
        <button class="${r.mode === 'dest' ? 'active' : ''}" data-act="restore-mode" data-mode="dest">使用已保存目的地</button>
        <button class="${r.mode === 'direct' ? 'active' : ''}" data-act="restore-mode" data-mode="direct">直接填写 CD2 连接（裸机恢复）</button>
      </div>` : ''}
      ${connBody}
      <div class="row-actions" style="margin-top:14px">
        <button class="primary" data-act="restore-inspect" ${S.busy.restoreInspect ? 'disabled' : ''}>${S.busy.restoreInspect ? '正在连接并扫描…' : '连接并扫描云端备份'}</button>
        ${r.inspect ? `<button data-act="restore-browse-remote" ${S.busy.restoreBrowse ? 'disabled' : ''}>${r.remotePick ? '刷新云端目录' : '手动浏览云端目录'}</button>` : ''}
      </div>
      ${inspectBox}
    </div>
    ${r.inspect ? viewRestorePlan() : ''}
    ${S.localPick && S.localPick.target === 'restore-item' ? viewLocalPicker() : ''}
    ${viewRestoreRuns()}
  `;
}

function viewRestoreInspectStatus(ins) {
  const rep = ins.probe || {};
  const miss = ins.missing_restore_permissions || [];
  const m = ins.manifest;
  const checked = (ins.manifest_checked || []).map((p) => `<span class="mono">${esc(p)}</span>`).join('、');
  const legacy = ins.manifest_source === 'legacy' || ins.manifest_legacy_hit;
  const err = ins.manifest_error;
  const scanWarn = ins.scan_aborted
    ? `<div class="warnbox" style="margin-top:8px">扫描剩余任务时遇到风控/限流，已提前停止（${esc(ins.scan_error || '')}）。已扫描到的结果仍可选择恢复，未扫描的任务请稍后重试或手动浏览。</div>`
    : (ins.scan_error ? `<div class="warnbox" style="margin-top:8px">扫描任务时有错误：${esc(ins.scan_error)}</div>` : '');
  return `
    <div class="okbox" style="margin-top:12px">
      已连接 ${esc(rep.product || 'CloudDrive')} ${esc(rep.version || '')}，根路径 <span class="mono">${esc(ins.root)}</span> 正常。
    </div>
    ${miss.length ? `<div class="warnbox" style="margin-top:8px">令牌缺少恢复所需权限：<strong>${esc(miss.join('、'))}</strong>。请先在 CD2 网页 → 令牌管理里勾选对应权限，否则下载会失败。</div>` : ''}
    ${ins.manifest_found && m
      ? `<div class="okbox" style="margin-top:8px">已发现云端配置清单（${esc(ins.manifest_path)}${legacy ? '，旧位置，下次同步清单后迁移' : ''}，更新时间 ${esc(fmtTime(m.updated_at))}，包含 ${(m.jobs || []).length} 个备份任务）。</div>`
      : `<div class="warnbox" style="margin-top:8px">未找到配置清单。已检查：${checked || esc(ins.manifest_path)}。${err ? `失败原因：${esc(err)}。` : ''}
        可能原因：旧备份或尚未同步过清单；若备份根目录是当前根路径的子目录（如 <span class="mono">${esc((ins.root || '').replace(/\/+$/, ''))}/backup</span>），请把「云端根路径」改成那个备份根目录后重试（清单与备份都在那里）。也可点击上方「手动浏览云端目录」直接选择需要恢复的目录、归档包或 MySQL 转储。</div>`}
    ${scanWarn}
  `;
}

function viewRestoreRemap(r) {
  const fileJobs = r.jobRemap.filter((j) => j.fileBased);
  const hasDump = r.jobRemap.some((j) => j.dump);
  if (!fileJobs.length && !hasDump) return '';
  const rows = r.jobRemap.map((j, i) => {
    if (!j.fileBased) return '';
    const value = remapSourceFor(r, j);
    const strip = (s) => String(s || '').trim().replace(/\/+$/, '');
    const changed = strip(value) !== strip(j.origSource);
    return `<tr>
      <td>${esc(j.name)}<div class="sortcell">${esc(j.kindLabel)}</div></td>
      <td class="mono">${esc(j.origSource || '—')}</td>
      <td>
        <input id="rj-src-${i}" class="mono" value="${esc(value)}" ${r.remapSources ? '' : 'disabled'} placeholder="${esc(j.origSource)}">
        ${changed ? '<div class="sortcell">恢复后改为这个位置</div>' : ''}
        ${j.archiveStyle ? '<div class="sortcell">归档解压后带原目录名，默认指向「解压目录/原目录名」</div>' : ''}
      </td>
    </tr>`;
  }).join('');
  return `
    <div class="sep"></div>
    <h3>换机迁移：把还原后的任务指向新位置</h3>
    <label class="check"><input type="checkbox" id="r-remap-src" ${r.remapSources ? 'checked' : ''} ${fileJobs.length ? '' : 'disabled'}>
      文件类任务的源目录改为新位置（默认跟随各恢复项的目标目录，可手动改）</label>
    ${fileJobs.length ? `<div class="table-wrap" style="margin-top:8px"><table><thead><tr><th>任务</th><th>原源目录</th><th>新源目录</th></tr></thead><tbody>${rows}</tbody></table></div>` : ''}
    ${hasDump ? `
      <label class="check" style="margin-top:10px"><input type="checkbox" id="r-remap-mysql" ${r.remapMysql ? 'checked' : ''}>
        「连库导出」任务改为连接下方填写的数据库（地址 / 端口 / 用户名）</label>
      <label class="check"><input type="checkbox" id="r-save-mysql-pw" ${r.saveMysqlPassword ? 'checked' : ''} ${r.remapMysql ? '' : 'disabled'}>
        把下方填写的数据库密码加密保存到这些任务（之后启用备份不用再填）</label>` : ''}
    <p class="hint">只改本次新导入的任务，本地已有的同名任务保持不动。目录镜像的数据恢复到任务的新源目录后，会同步回填该任务的文件索引，启用备份时不必再读一遍云端目录做认领。</p>
  `;
}

function viewRestorePlan() {
  const r = S.restore;
  const ins = r.inspect;
  const selected = r.planItems.filter((it) => it.enabled);
  const remapMysqlJobs = !!(ins.manifest_found && r.importConfig && r.remapMysql && r.jobRemap.some((j) => j.dump));
  const needMysql = selected.some((it) => it.kind === 'mysql_dump') || remapMysqlJobs;
  const needAge = selected.some((it) => it.encrypted || (it.remote_file && it.remote_file.endsWith('.age')));
  const hasUnwritable = selected.some((it) => it.kind !== 'mysql_dump' && !it.writable);

  const manifestCfg = ins.manifest_found ? `
    <div style="margin-bottom:14px">
      <label class="check"><input type="checkbox" id="r-import-cfg" ${r.importConfig ? 'checked' : ''}>
        <strong>同时还原 QuantumArk 目的地与备份任务配置</strong>（还原后的任务默认停用定时调度，确认数据恢复完成再启用）</label>
      <label class="check"><input type="checkbox" id="r-apply-policy" ${r.applyPolicy ? 'checked' : ''} ${r.importConfig ? '' : 'disabled'}>
        同步还原云端清单中的限速与风控策略</label>
    </div>
    ${r.importConfig ? viewRestoreRemap(r) + '<div class="sep"></div>' : ''}
  ` : '';

  const listHtml = r.planItems.length
    ? `<div class="restore-list">${r.planItems.map(viewRestoreItem).join('')}</div>`
    : '<p class="hint">当前恢复清单为空。点击下方「手动浏览云端目录」添加要恢复的目录、归档或 MySQL 数据库。</p>';

  const saveDbPw = remapMysqlJobs && r.saveMysqlPassword;
  const mysqlPanel = needMysql ? `
    <div class="sep"></div>
    <h3>目标 MySQL / MariaDB 连接${remapMysqlJobs && !selected.some((it) => it.kind === 'mysql_dump') ? '（写入还原后的「连库导出」任务）' : '（用于导入逻辑转储）'}</h3>
    <div class="grid2">
      ${field('数据库地址', 'r-mysql-host', r.mysql.host, '127.0.0.1')}
      ${field('端口', 'r-mysql-port', r.mysql.port, '3306', 'number')}
      ${field('用户名', 'r-mysql-user', r.mysql.user, 'root')}
      <div><label for="r-mysql-pass">数据库密码${saveDbPw ? '（将加密保存到还原后的任务）' : '（不保存）'}</label><input id="r-mysql-pass" type="password" value="${esc(S.restoreSecrets.mysql_password || '')}" autocomplete="new-password" placeholder="输入目标数据库密码"></div>
    </div>
    <div class="row-actions" style="margin-top:10px">
      <button class="small" data-act="restore-test-mysql" ${S.busy.testMysql ? 'disabled' : ''}>${S.busy.testMysql ? '测试中…' : '测试 MySQL 连接'}</button>
    </div>
    ${r.mysql.testError ? `<div class="errbox" style="margin-top:8px">${esc(r.mysql.testError)}</div>` : ''}
    ${r.mysql.testResult ? `<div class="okbox" style="margin-top:8px">已连通 MySQL ${esc(r.mysql.testResult.version)}。当前已有库：${esc((r.mysql.testResult.existing_databases || []).join(', ') || '（无业务库）')}</div>` : ''}
  ` : '';

  const agePanel = needAge ? `
    <div class="sep"></div>
    <h3>age 解密私钥（选中项包含 .age 加密文件）</h3>
    <label for="r-age-key">粘贴私钥内容（含 AGE-SECRET-KEY-1... 行，仅本次解密使用，结束后立即清除）</label>
    <textarea id="r-age-key" rows="3" class="mono" placeholder="AGE-SECRET-KEY-1...">${esc(S.restoreSecrets.age_identity || '')}</textarea>
  ` : '';

  const summaryParts = [];
  if (ins.manifest_found && r.importConfig) summaryParts.push('还原任务配置');
  if (selected.length) summaryParts.push(`恢复 ${selected.length} 个数据项`);

  return `
    <div class="panel">
      <div class="inline" style="justify-content:space-between;flex-wrap:wrap;gap:8px">
        <h2 style="margin:0">2. 选择恢复项与目标</h2>
        <div class="row-actions">
          ${r.planItems.length ? '<button class="small" data-act="restore-select-all">全选</button><button class="small" data-act="restore-select-none">全不选</button>' : ''}
          <button class="small" data-act="restore-browse-remote" ${S.busy.restoreBrowse ? 'disabled' : ''}>${S.busy.restoreBrowse ? '加载中…' : (r.remotePick ? '收起云端浏览器' : '从云端手动添加路径…')}</button>
        </div>
      </div>
      ${manifestCfg}
      ${r.remotePick ? viewRemoteBrowser() : ''}
      ${listHtml}
      ${mysqlPanel}
      ${agePanel}
      <div class="sep"></div>
      ${hasUnwritable ? '<div class="warnbox" style="margin-bottom:10px">有选中的文件恢复项指向不可写目录（如只读 /host），请先点「浏览」改选可写目录（如 /restore），或按需在 docker-compose.yml 挂载可写路径。</div>' : ''}
      <div class="inline" style="justify-content:space-between;flex-wrap:wrap;gap:10px">
        <div class="hint" style="margin:0">${summaryParts.length ? '即将执行：' + esc(summaryParts.join(' + ')) : '请至少勾选一项要恢复的内容'}</div>
        <button class="primary" data-act="restore-start" ${S.busy.restoreStart || !summaryParts.length ? 'disabled' : ''}>${S.busy.restoreStart ? '正在启动…' : '开始灾难恢复'}</button>
      </div>
    </div>
  `;
}

// 换机迁移设置：没勾的部分不发，后端只改本次新导入的任务。
function buildImportRemap(r) {
  const hasDump = r.jobRemap.some((j) => j.dump);
  const useDb = r.remapMysql && hasDump;
  return {
    sources: r.remapSources
      ? r.jobRemap
        .filter((j) => j.fileBased)
        .map((j) => ({ name: j.name, source: remapSourceFor(r, j).trim() }))
        .filter((s) => s.source)
      : [],
    mysql_host: useDb ? ((r.mysql.host || '').trim() || null) : null,
    mysql_port: useDb ? Number(r.mysql.port || 3306) : null,
    mysql_user: useDb ? ((r.mysql.user || '').trim() || null) : null,
    save_mysql_password: !!(useDb && r.saveMysqlPassword),
  };
}

function viewRestoreItem(it) {
  const encBadge = it.encrypted ? '<span class="badge warn">加密 .age</span>' : '';
  const typeBadge = `<span class="badge">${esc(restoreKindLabel(it.kind))}</span>`;
  const removeBtn = it.fromManifest ? '' : `<button class="small danger" data-act="restore-remove-item" data-id="${it.id}">移除</button>`;
  let body = '';

  if (it.enabled) {
    if (it.kind === 'mirror' || it.kind === 'mysql_mirror') {
      const wBadge = it.writable
        ? '<span class="badge ok">目录可写</span>'
        : '<span class="badge bad">不可写</span>';
      body = `<div class="restore-item__body">
        <div class="hint" style="margin-top:0">云端目录：<span class="mono">${esc(it.remote_dir)}</span>${it.remote_exists === false ? ' <span class="badge warn">云端未检测到该目录</span>' : ''}</div>
        <label for="ri-target-${it.id}">本地恢复目标目录 ${wBadge}</label>
        <div class="path-row">
          <input id="ri-target-${it.id}" class="mono" value="${esc(it.target_dir || '')}" placeholder="/restore/目录名">
          <button class="small" data-act="restore-pick-local" data-id="${it.id}">浏览</button>
          <button class="small" data-act="restore-check-item" data-id="${it.id}">检测可写</button>
        </div>
        ${!it.writable && it.writable_reason ? `<div class="hint" style="color:var(--bad)">${esc(it.writable_reason)}</div>` : ''}
        ${it.target_note ? `<div class="hint">${esc(it.target_note)}</div>` : ''}
        <div class="grid2" style="margin-top:8px">
          <div><label for="ri-sub-${it.id}">仅恢复子目录（留空为全部）</label><input id="ri-sub-${it.id}" class="mono" value="${esc(it.subdir || '')}" placeholder="例如 Mac/stm32"></div>
          <div style="display:flex;align-items:flex-end">
            <label class="check"><input type="checkbox" id="ri-ow-${it.id}" ${it.overwrite_same_size ? 'checked' : ''}>强制覆盖本地同大小文件（默认跳过以支持断点续跑）</label>
          </div>
        </div>
        ${it.kind === 'mysql_mirror' ? '<div class="hint">MySQL 数据目录恢复前请先停止目标数据库，建议恢复到空目录。</div>' : ''}
        ${it.fromManifest && it.jobName ? `<div class="hint">数据落到这个目录后，会回填任务「${esc(it.jobName)}」的文件索引（下方迁移设置里该任务的源目录需与这里一致）。</div>` : ''}
      </div>`;
    } else if (it.kind === 'archive' || it.kind === 'mysql_archive') {
      const wBadge = it.writable
        ? '<span class="badge ok">目录可写</span>'
        : '<span class="badge bad">不可写</span>';
      const verOpts = (it.versions || []).map((v) =>
        `<option value="${esc(v.path)}" ${v.path === it.remote_file ? 'selected' : ''}>${esc(v.name)} (${fmtBytes(v.size)}${v.encrypted ? ' · 加密' : ''})</option>`
      ).join('');
      body = `<div class="restore-item__body">
        <label for="ri-ver-${it.id}">选择云端归档版本</label>
        ${verOpts ? `<select id="ri-ver-${it.id}">${verOpts}</select>` : `<div class="mono hint">${esc(it.remote_file || '未找到归档文件')}</div>`}
        <label for="ri-target-${it.id}">解压目标目录 ${wBadge}</label>
        <div class="path-row">
          <input id="ri-target-${it.id}" class="mono" value="${esc(it.target_dir || '')}" placeholder="/restore/目录名">
          <button class="small" data-act="restore-pick-local" data-id="${it.id}">浏览</button>
          <button class="small" data-act="restore-check-item" data-id="${it.id}">检测可写</button>
        </div>
        ${!it.writable && it.writable_reason ? `<div class="hint" style="color:var(--bad)">${esc(it.writable_reason)}</div>` : ''}
        ${it.target_note ? `<div class="hint">${esc(it.target_note)}</div>` : ''}
        <div class="hint">${it.kind === 'mysql_archive' ? 'MySQL 数据目录请先停库并解压到空目录。' : '归档包内自带原顶层目录名，将直接流式解压到该目录下。'}</div>
      </div>`;
    } else if (it.kind === 'mysql_dump') {
      const verOpts = (it.versions || []).map((v) =>
        `<option value="${esc(v.path)}" ${v.path === it.remote_file ? 'selected' : ''}>${esc(v.name)} (${fmtBytes(v.size)}${v.encrypted ? ' · 加密' : ''})</option>`
      ).join('');
      body = `<div class="restore-item__body">
        <label for="ri-ver-${it.id}">选择转储版本</label>
        ${verOpts ? `<select id="ri-ver-${it.id}">${verOpts}</select>` : `<div class="mono hint">${esc(it.remote_file)}</div>`}
        <div class="grid2" style="margin-top:8px">
          <div><label for="ri-db-${it.id}">导入目标库名（可改名导入新库避免覆盖）</label><input id="ri-db-${it.id}" class="mono" value="${esc(it.database || '')}"></div>
          <div style="display:flex;align-items:flex-end">
            <label class="check"><input type="checkbox" id="ri-cdb-${it.id}" ${it.create_database ? 'checked' : ''}>目标库不存在时自动建库（utf8mb4）</label>
          </div>
        </div>
      </div>`;
    }
  }

  return `<div class="restore-item ${it.enabled ? 'selected' : ''}">
    <div class="restore-item__head">
      <label class="restore-item__title">
        <input type="checkbox" id="ri-en-${it.id}" data-restore-toggle="${it.id}" ${it.enabled ? 'checked' : ''}>
        ${typeBadge}
        <span>${esc(it.label)}</span>
        ${encBadge}
      </label>
      <div class="row-actions">${removeBtn}</div>
    </div>
    ${body}
  </div>`;
}

function viewRemoteBrowser() {
  const rp = S.restore.remotePick;
  if (!rp) return '';
  const dirs = (rp.dirs || []).map((d) => `
    <div class="remote-entry">
      <a href="#" data-act="remote-enter" data-path="${esc(d.path)}">📁 ${esc(d.name)}</a>
      <button class="small" data-act="remote-add-mirror" data-path="${esc(d.path)}" data-name="${esc(d.name)}">作为镜像加入</button>
    </div>`).join('');
  const files = (rp.files || []).map((f) => {
    let btn = '';
    if (f.kind === 'archive') {
      btn = `<button class="small" data-act="remote-add-archive" data-path="${esc(f.path)}" data-name="${esc(f.name)}" data-enc="${f.encrypted ? '1' : ''}">作为归档加入</button>`;
    } else if (f.kind === 'mysql_dump') {
      btn = `<button class="small" data-act="remote-add-sql" data-path="${esc(f.path)}" data-name="${esc(f.name)}" data-db="${esc(f.inferred_db || '')}" data-enc="${f.encrypted ? '1' : ''}">作为 MySQL 加入</button>`;
    }
    return `<div class="remote-entry">
      <span class="mono">${esc(f.name)} <span class="hint">(${fmtBytes(f.size)})</span></span>
      <div>${btn}</div>
    </div>`;
  }).join('');

  return `<div class="remote-browser">
    <div class="inline" style="justify-content:space-between;flex-wrap:wrap;gap:8px;margin-bottom:8px">
      <div><strong>云端目录：</strong><span class="mono">${esc(rp.path)}</span></div>
      <div class="row-actions">
        ${rp.parent ? `<button class="small" data-act="remote-enter" data-path="${esc(rp.parent)}">上一级</button>` : ''}
        <button class="small" data-act="remote-add-mirror" data-path="${esc(rp.path)}" data-name="${esc(rp.path.split('/').pop() || 'restored')}">整个当前目录作为镜像加入</button>
        <button class="small" data-act="remote-scan-mysql" data-path="${esc(rp.path)}" ${S.busy.scanMysql ? 'disabled' : ''}>${S.busy.scanMysql ? '扫描中…' : '按 MySQL 多库扫描此目录'}</button>
        <button class="small" data-act="remote-close">关闭</button>
      </div>
    </div>
    ${dirs || files ? dirs + files : '<p class="hint">该目录下没有文件或子目录。</p>'}
  </div>`;
}

function viewRestoreRuns() {
  const runs = S.restore.runs || [];
  const rows = runs.map((r) => {
    const st = r.stats || {};
    const sum = r.summary || {};
    const count = (sum.items || []).length;
    const progress = st.items_total
      ? `${st.items_done || 0}/${st.items_total} 项 · ${st.files_restored || 0} 文件 (${fmtBytes(st.bytes_restored)})${st.files_indexed ? ` · 回填索引 ${st.files_indexed}` : ''}`
      : '—';
    return `<tr>
      <td class="mono">#${r.id}</td>
      <td>${statusBadge(r.status, r.active && r.status === 'running')}</td>
      <td class="mono">${esc(sum.root || '')}<div class="sortcell">${esc(sum.address || '')} · ${count} 项${sum.import_config ? ' + 配置' : ''}</div></td>
      <td>${esc(progress)}</td>
      <td>${esc(r.started_at_text || '')}</td>
      <td class="error-cell" title="${esc(r.error || '')}">${esc(r.error ? truncateText(r.error, 40) : '—')}</td>
      <td><div class="row-actions">
        <button class="small" data-act="open-restore-log" data-id="${r.id}">日志</button>
        ${!r.active && st.imported_job_ids && st.imported_job_ids.length ? `<button class="small" data-act="restore-enable-candidates" data-id="${r.id}">核对后一键启用</button>` : ''}
        ${r.active ? `<button class="small danger" data-act="stop-restore" data-id="${r.id}">停止</button>` : ''}
      </div></td>
    </tr>`;
  }).join('');

  const logBox = S.restore.log.restoreId ? `<div class="panel">
    <div class="inline" style="justify-content:space-between">
      <h2 style="margin:0">恢复 #${S.restore.log.restoreId} 实时日志</h2>
      <div class="row-actions">
        <button class="small" data-act="reload-restore-log">刷新</button>
        <button class="small" data-act="close-restore-log">关闭</button>
      </div>
    </div>
    <div class="log" id="restore-log-box">${esc(S.restore.log.text || '')}</div>
  </div>` : '';

  return `<div class="panel">
    <div class="inline" style="justify-content:space-between;margin-bottom:10px">
      <h2 style="margin:0">恢复记录</h2>
      <button class="small" data-act="reload-restore-runs">刷新</button>
    </div>
    ${runs.length
      ? `<div class="table-wrap"><table><thead><tr><th>#</th><th>状态</th><th>来源</th><th>进度</th><th>开始时间</th><th>说明</th><th></th></tr></thead><tbody>${rows}</tbody></table></div>`
      : '<p class="hint">还没有恢复记录。</p>'}
  </div>${viewRestoreEnablePanel()}${logBox}`;
}

function viewRestoreEnablePanel() {
  const p = S.restore.enablePanel;
  if (!p) return '';
  const att = p.attention || [];
  const jobs = p.jobs || [];
  const enableRows = jobs.map((j) => {
    const reasons = j.reasons || [];
    const can = !!j.can_enable;
    return `<tr>
      <td>${can ? `<input type="checkbox" class="r-enable-job" value="${j.id}" checked>` : ''}</td>
      <td>${esc(j.name || '')}${j.enabled ? ' <span class="badge">已启用</span>' : ''}</td>
      <td class="mono">${esc(j.remote_dir || '')}</td>
      <td>${j.enabled ? '已在启用状态' : (reasons.length ? `<span class="badge warn">待处理</span> ${esc(reasons.join('；'))}` : '可启用')}</td>
    </tr>`;
  }).join('');
  const attRows = att.map((a) => `<div class="kv" style="margin:4px 0"><div>${esc(a.job_name)}</div><div>${a.missing_mysql_password ? `缺数据库密码${a.mysql_host ? `（连接 ${esc(a.mysql_host)}:${esc(String(a.mysql_port || 3306))} 用户 ${esc(a.mysql_user || '')}）` : ''}` : ''}${a.remote_dir_outside_root ? ` · 远端目录 ${esc(a.remote_dir)} 不在新根路径下` : ''}${(a.reasons || []).length ? ' · ' + esc(a.reasons.join('；')) : ''}</div></div>`).join('');
  const enableCount = jobs.filter((j) => j.can_enable).length;
  return `<div class="panel" style="margin-top:12px">
    <div class="inline" style="justify-content:space-between;flex-wrap:wrap;gap:8px">
      <div>
        <h3 style="margin:0">核对后一键启用已还原任务（恢复 #${p.restore_id}）</h3>
        <div class="hint">仅列出本次恢复实际创建的任务；只启用没有待确认项的任务。有问题的任务请在任务页逐个处理后再启用。${p.cooldown_until ? `<span class="badge bad">风控冷却至 ${esc(p.cooldown_until)}</span>` : ''}</div>
      </div>
      <button class="small" data-act="restore-enable-close">关闭</button>
    </div>
    ${p.attention && p.attention.length ? `<div class="warnbox" style="margin-top:8px"><strong>需要补填凭据 / 处理的项：</strong>${attRows}</div>` : ''}
    ${enableRows
      ? `<div class="table-wrap"><table><thead><tr><th></th><th>任务</th><th>远端目录</th><th>核对</th></tr></thead><tbody>${enableRows}</tbody></table></div>`
      : '<p class="hint">本次恢复没有创建新任务。</p>'}
    ${enableCount ? `<p class="hint">提示：启用前请先确认任务源目录已就绪、容器挂载范围正确、目标目录可写。启用只改变启用状态，不会立即运行；首次运行仍按定时/手动触发规则。</p>
      <button class="primary" data-act="restore-enable-confirm">启用勾选的任务（${enableCount}）</button>` : ''}
  </div>`;
}

async function loadRestoreRuns() {
  try {
    const res = await api('/restore/runs?limit=30');
    S.restore.runs = res.items || [];
  } catch (e) { /* 保留旧列表 */ }
}

async function openRestoreLog(id) {
  snapshotForms();
  clearInterval(S.restore.log.timer);
  S.restore.log = { restoreId: id, offset: 0, timer: null, text: '' };
  await loadRestoreRuns();
  await pollRestoreLog();
  render();
  if (S.restore.log.restoreId && S.csrf) {
    S.restore.log.timer = setInterval(pollRestoreLog, 2500);
  }
}

async function pollRestoreLog() {
  const id = S.restore.log.restoreId;
  if (!id) return;
  try {
    const [logRes, runRes] = await Promise.all([
      api(`/restore/runs/${id}/log?offset=${S.restore.log.offset}`),
      api(`/restore/runs/${id}`),
    ]);
    if (S.restore.log.restoreId !== id) return;
    S.restore.log.offset = logRes.offset;
    if (logRes.text) S.restore.log.text += logRes.text;
    const box = document.getElementById('restore-log-box');
    if (box) {
      const atBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 32;
      box.textContent = S.restore.log.text;
      if (atBottom) box.scrollTop = box.scrollHeight;
    }
    // 更新该条恢复记录的进度，并在进入终态时刷新配置列表
    const idx = S.restore.runs.findIndex((x) => x.id === id);
    const prevActive = idx >= 0 ? S.restore.runs[idx].active : true;
    if (idx >= 0) S.restore.runs[idx] = runRes;
    else S.restore.runs.unshift(runRes);
    if (!runRes.active && prevActive) {
      clearInterval(S.restore.log.timer);
      S.restore.log.timer = null;
      await loadAll();
      render();
    }
  } catch (e) { /* 忽略短暂网络波动 */ }
}

function defaultWritableTarget(name) {
  const shortcuts = (S.restore.inspect && S.restore.inspect.shortcuts) || [];
  const w = shortcuts.find((s) => s.writable);
  const safe = String(name || 'restored').replace(/[^\w一-龥.-]+/g, '_') || 'restored';
  return w ? `${w.path.replace(/\/$/, '')}/${safe}` : `/restore/${safe}`;
}

async function checkSingleRestorePath(item) {
  try {
    const res = await api('/restore/check-path', 'POST', { paths: [item.target_dir || ''] });
    const c = (res.checks || [])[0];
    if (c) {
      item.writable = !!c.writable;
      item.writable_reason = c.reason || '';
    }
  } catch (e) {
    item.writable = false;
    item.writable_reason = e.message;
  }
}

// ---------- 设置 ----------

async function refreshAccessKeys() {
  S.accessKeys = (await api('/access-keys')).items || [];
  const panel = document.getElementById('access-panel');
  if (panel) panel.outerHTML = viewAccessKeys();
}

function viewAccessKeys() {
  const rows = S.accessKeys.map(k => {
    const g = k.grant;
    const scope = g.mode === 'local' ? '本机目录 · ' + g.root : g.mode === 'device'
      ? '设备 · ' + g.device : '任务 · ' + (S.jobs.find(j => j.id === g.job_id)?.name || '已删除');
    const rights = [g.mode === 'task' ? '查询' : '注册、查询', k.can_run ? '执行' : ''].filter(Boolean);
    return `<tr><td>${esc(k.name)}<div class="sortcell">•••• ${esc(k.suffix)}</div></td>
      <td>${esc(scope)}<div class="sortcell">${rights.join('、')}</div></td>
      <td>${esc(fmtTime(k.last_used) || '尚未调用')}</td>
      <td><button class="small danger" data-act="access-revoke" data-id="${k.id}">撤销</button></td></tr>`;
  }).join('');
  return `<div class="panel" id="access-panel">
    <div class="inline" style="justify-content:space-between">
      <h2 style="margin:0">开放 API</h2>
      <button class="primary" data-act="access-new">新建密钥</button>
    </div>
    <p class="hint">供本机应用和局域网设备调用。每个应用使用独立密钥，跨设备请使用 HTTPS。</p>
    <div class="copybox"><input readonly aria-label="API 地址" id="access-url" value="${esc(location.origin)}/api/v1">
      <button class="small" data-act="copy" data-target="access-url">复制地址</button></div>
    <div id="access-form" hidden>
      <div class="access-fields">
        ${field('应用名称', 'access-name', '', '例如 库存管理系统')}
        <div><label for="access-mode">授权用途</label><select id="access-mode">
          <option value="local">本机目录备份</option><option value="device">局域网设备注册</option>
          <option value="task">指定已有任务</option></select></div>
        <div data-grant="local device"><label for="access-dest">目的地</label><select id="access-dest">
          ${S.dests.map(d => `<option value="${d.id}">${esc(d.name)}</option>`).join('')}</select></div>
        <div data-grant="local device"><label for="access-device">设备名</label>
          <input id="access-device" value="fnos" placeholder="office-pc"></div>
        <div class="access-wide" data-grant="local"><label for="access-root">授权目录（包含子目录）</label>
          <input id="access-root" class="mono" placeholder="/vol3/1000/docker/inventory">
          <div class="hint">填写 NAS 绝对路径。仅授权应用专用目录，避开账户、密钥和其他应用的数据。</div></div>
        <div class="access-wide" data-grant="device" hidden><p class="hint">使用专属设备名注册独立入站计划。电脑上的文件仍由推送脚本通过 SMB 投递。</p></div>
        <div class="access-wide" data-grant="task" hidden><label for="access-job">授权任务</label><select id="access-job">
          ${S.jobs.filter(j => !j.options?.inbound).map(j => `<option value="${j.id}">#${j.id} · ${esc(j.name)}</option>`).join('')}</select></div>
      </div>
      <label class="check"><input id="access-run" type="checkbox"> 允许触发运行（新注册的任务也可配置定时和启停）</label>
      <p class="hint">密钥配置只下载一次。请放在备份目录和共享目录之外，丢失后请撤销重建。</p>
      <div class="row-actions"><button class="primary" data-act="access-create">创建并下载配置</button>
        <button data-act="access-cancel">取消</button></div>
    </div>
    ${rows ? `<div class="table-wrap records"><table><thead><tr><th>应用</th><th>授权范围</th><th>最近调用</th><th></th></tr></thead><tbody>${rows}</tbody></table></div>`
      : '<p class="hint">暂无有效密钥，外部应用无法调用。</p>'}
    <details class="ib-settings"><summary>接入说明</summary>
      <p>使用下载配置中的 base_url 和 token，请求头填写 <code>Authorization: Bearer &lt;token&gt;</code>。</p>
      <p>先调用 <code>GET /status</code>。本机任务用 <code>PUT /tasks/外部标识</code> 注册或更新，设备用 <code>POST /devices</code> 注册。</p>
      <p>通过 <code>GET /tasks</code> 获取任务编号。调用 <code>POST /tasks/编号/run</code> 后，用返回的 run_id 查询 <code>GET /runs/运行标识</code>。</p>
    </details>
  </div>`;
}

function viewSettings() {
  const p = S.policy || {};
  return `
    ${viewAccessKeys()}
    <div class="panel">
      <h2>限速与风控</h2>
      <p class="hint">115 对列目录和上传有配额（文档记录的 770004）。这些值调小风险更高，默认值是按现有项目经验定的。</p>
      <div class="grid2">
        ${field('文件之间最小间隔（毫秒）', 'p-file-gap', p.file_gap_ms, '300', 'number')}
        ${field('列目录最小间隔（毫秒）', 'p-list-gap', p.list_gap_ms, '1000', 'number')}
        ${field('删除最小间隔（毫秒）', 'p-del-gap', p.delete_gap_ms, '1000', 'number')}
        ${field('任意 CD2 调用最小间隔（毫秒）', 'p-rpc-gap', p.rpc_gap_ms, '50', 'number')}
        ${field('同时在途的 CD2 调用数', 'p-rpc-conc', p.rpc_concurrency, '4', 'number')}
        ${field('上传状态轮询（毫秒）', 'p-poll', p.poll_ms, '10000', 'number')}
        ${field('每批同时上传的文件数', 'p-batch', p.upload_batch, '128', 'number')}
        ${field('连续失败几次中止', 'p-maxfail', p.max_failures, '3', 'number')}
        ${field('风控冷却（分钟）', 'p-cooldown', p.cooldown_minutes, '60', 'number')}
        ${field('停机补跑窗口（秒）', 'p-misfire', p.misfire_window_s, '86400', 'number')}
        ${field('单个文件上传超时（分钟）', 'p-upload-timeout', p.upload_timeout_minutes, '360', 'number')}
      </div>
      <label class="check"><input type="checkbox" id="p-imm" ${p.upload_immediately ? 'checked' : ''}>
        上传时要求 CD2 立刻上传（不排队等待）</label>
      <div style="margin-top:14px"><button class="primary" data-act="save-policy" ${S.busy.savePolicy ? 'disabled' : ''}>${S.busy.savePolicy ? '保存中…' : '保存'}</button></div>
    </div>

    <div class="panel">
      <h2>修改管理员密码</h2>
      <div class="grid2">
        <div><label>原密码</label><input id="pw-old" type="password"></div>
        <div><label>新密码（至少 8 位）</label><input id="pw-new" type="password"></div>
      </div>
      <div style="margin-top:14px"><button data-act="save-password" ${S.busy.savePassword ? 'disabled' : ''}>${S.busy.savePassword ? '修改中…' : '修改密码'}</button></div>
    </div>

    <div class="panel">
      <h2>关于</h2>
      <div class="kv">
        <div>版本</div><div>${esc(S.overview ? S.overview.version : '')}</div>
        <div>数据目录</div><div class="mono">${esc(S.overview ? S.overview.data_dir : '')}</div>
        <div>对 115 的访问</div><div>一律经 CD2 的 gRPC 接口，由 CD2 去读写 115</div>
      </div>
    </div>`;
}

// ---------- 动作 ----------

const actions = {
  device: deviceAction,
  async 'begin-backup'(elm) {
    const job = elm.dataset.view === 'jobs';
    await actions.tab(elm);
    // 返回引导页再进入时，继续填写已有草稿。
    if (job && !S.jobForm) actions['new-job']();
    if (!job && !S.destForm) await actions['new-dest']();
    const name = document.getElementById(job ? 'f-name' : 'd-name');
    name?.focus({ preventScroll: true });
    name?.closest('.panel')?.scrollIntoView({ block: 'start' });
  },

  async tab(elm) {
    snapshotForms();
    S.view = elm.dataset.view;
    if (S.view === 'dashboard') await refreshDashboardIfActive();
    if (S.view === 'devices' || S.view === 'jobs') {
      S.deviceId = S.deviceEdit = null;
      try { await loadAll(); } catch(e) { toast(e.message,true); }
    }
    syncUrl(S.view);
    S.error = null;
    if (S.view === 'runs') {
      await loadRuns();
      S.devices = await api('/devices');
    }
    if (S.view === 'inbound') await loadInbound();
    if (S.view === 'restore') {
      initRestoreDefaultMode();
      await loadRestoreRuns();
    }
    if (S.view !== 'runs' && S.log.timer) {
      clearInterval(S.log.timer);
      S.log = { runId: null, offset: 0, timer: null, text: '' };
    }
    if (S.view !== 'restore' && S.restore.log.timer) {
      clearInterval(S.restore.log.timer);
      S.restore.log.timer = null;
    }
    render();
    window.scrollTo({ top: 0 });
  },

  async refresh() {
    if (S.busy.refresh) return;
    S.busy.refresh = true;
    snapshotForms();
    try {
      await loadAll();
      if (S.view === 'runs') await loadRuns();
      if (S.view === 'inbound') await loadInbound();
      if (S.view === 'restore') await loadRestoreRuns();
      render();
      toast('数据已刷新');
    } catch (e) { toast(e.message, true); }
    finally { S.busy.refresh = false; render(); }
  },

  async logout() {
    stopPolling();
    S.csrf = null;
    clearWorkspaceState();
    renderAuth();
    try { await fetch('/api/logout', { method: 'POST' }); } catch (e) { /* 本地已退出 */ }
  },

  async 'run-job'(elm) {
    const id = elm.dataset.id;
    const key = 'run-' + id;
    if (S.busy[key]) return;
    const upload = elm.dataset.upload;
    if (upload && S.overview?.cooldown_until && !confirm('当前处于风控冷却期，仍要手动运行整个上传计划吗？')) return;
    S.busy[key] = true;
    elm.disabled = true;
    snapshotForms();
    try {
      await api(`/jobs/${id}/run`, 'POST');
      toast(upload ? 'NAS 上传计划已加入队列' : '已加入队列');
      await loadAll();
    } catch (e) { toast(e.message, true); }
    finally { S.busy[key] = false; render(); }
  },

  async 'job-schedule'(elm) {
    const id = Number(elm.dataset.id);
    const enabled = elm.dataset.enabled === 'true';
    const key = 'schedule-' + id;
    if (S.busy[key]) return;
    if (enabled && S.policy?.misfire_window_s && !confirm('恢复后，调度器可能补跑暂停期间错过的任务。确定恢复定时？')) return;
    S.busy[key] = true;
    elm.disabled = true;
    snapshotForms();
    try {
      await api(`/jobs/${id}/enabled`, 'PUT', { enabled });
      if (S.jobForm?.id === id) S.jobForm.enabled = enabled;
      if (S.inbound.form?.id === id) S.inbound.form.enabled = enabled;
      await loadAll();
      toast(enabled ? '已恢复定时' : '已暂停定时，已排队和运行中的任务不受影响');
    } catch (e) { toast(e.message, true); }
    finally { S.busy[key] = false; render(); }
  },

  async 'stop-job'(elm) {
    const id = elm.dataset.id;
    const key = 'stop-' + id;
    if (S.busy[key]) return;
    S.busy[key] = true;
    snapshotForms();
    try {
      await api(`/jobs/${id}/stop`, 'POST');
      toast('已请求停止');
      await loadAll();
    } catch (e) { toast(e.message, true); }
    finally { S.busy[key] = false; render(); }
  },

  async 'dry-run'(elm) {
    const id = elm.dataset.id;
    const key = 'dry-' + id;
    if (S.busy[key]) return;
    S.busy[key] = true;
    snapshotForms();
    try {
      const res = await api(`/jobs/${id}/dry-run`, 'POST');
      const job = S.jobs.find((j) => String(j.id) === String(id));
      S.preview = Object.assign({ jobName: job ? job.name : ('任务 ' + id) }, res);
      S.probe = null;
    } catch (e) { toast(e.message, true); }
    finally { S.busy[key] = false; render(); }
  },

  'close-preview'() { snapshotForms(); S.preview = null; render(); },

  'new-job'() {
    if (!S.dests.length) { toast('请先配置目的地', true); return; }
    snapshotForms();
    S.jobForm = {
      id: null, name: '', kind: 'mirror', enabled: true,
      destination_id: S.dests[0].id,
      fromLocal: S.view === 'devices' && S.deviceId === 'local',
      mysqlDevice: S.view === 'devices' ? 'fnos' : '',
      remote_dir: inboundRemoteRoot(S.dests[0]),
      cron: '', keep: null, has_secret: false,
      options: {
        source: '', include: [],
        exclude: ['@eaDir', '#recycle', '.DS_Store', 'Thumbs.db', '._*', '*.tmp', '*.part', '*.bmpart', 'qm_push.py', 'qm_push.ps1', 'qm_push.command', 'qm_push.cmd', '.qm-delete', '.stfolder', '.Trash*'],
        sync_delete: false, delete_local: false, local_trash: null,
      },
    };
    clearJobDraftSecret();
    S.error = null;
    S.ageKey = null;
    render();
    window.scrollTo(0, document.body.scrollHeight);
  },

  'edit-job'(elm) {
    snapshotForms();
    const job = S.jobs.find((j) => String(j.id) === elm.dataset.id);
    if (!job) return;
    S.jobForm = {
      id: job.id, name: job.name, kind: job.kind, enabled: job.enabled,
      destination_id: job.destination_id, remote_dir: job.remote_dir,
      cron: job.cron || '', keep: job.keep, has_secret: job.has_secret,
      options: Object.assign({}, job.options),
    };
    clearJobDraftSecret();
    S.error = null;
    S.ageKey = null;
    render();
  },

  'cancel-job'() {
    S.jobForm = null; S.error = null; S.ageKey = null;
    clearJobDraftSecret();
    render();
  },

  async 'save-job'() {
    if (S.busy.saveJob) return;
    if (!S.dests.length) { S.error = '请先配置目的地'; render(); return; }
    snapshotForms();
    const body = readJobForm();
    if (!S.jobForm.id && body.kind === 'mysql' && !S.jobForm.customRemote) {
      body.remote_dir = mysqlRemote(S.jobForm);
      if (!body.remote_dir) {
        S.error = '请填写有效的设备名和端口（1–65535）。设备名不能包含路径分隔符、以点结尾或使用保留名 quantumark。';
        render();
        return;
      }
    }
    if (!body.destination_id) { S.error = '请选择目的地'; render(); return; }
    if (S.jobForm.fromLocal && !S.jobForm.customRemote && body.kind !== 'mysql' && body.remote_dir.endsWith('/fnos/')) {
      S.error = '请填写有效的任务名称或指定远端目录';
      render();
      return;
    }
    S.busy.saveJob = true;
    S.error = null;
    render();
    try {
      if (S.jobForm.id) await api(`/jobs/${S.jobForm.id}`, 'PUT', body);
      else await api('/jobs', 'POST', body);
      S.jobForm = null;
      clearJobDraftSecret();
      await loadAll();
      toast('已保存');
    } catch (e) {
      S.error = e.message;
    } finally {
      S.busy.saveJob = false;
      render();
    }
  },

  async 'del-job'(elm) {
    if (!confirm('删除任务？索引和运行记录会一起删掉（115 上的文件不动）')) return;
    const id = elm.dataset.id;
    const key = 'del-' + id;
    if (S.busy[key]) return;
    S.busy[key] = true;
    snapshotForms();
    try {
      await api(`/jobs/${id}`, 'DELETE');
      await loadAll();
      toast('已删除');
    } catch (e) { toast(e.message, true); }
    finally { S.busy[key] = false; render(); }
  },

  'reset-index'(elm) {
    const job = S.jobs.find((j) => String(j.id) === elm.dataset.id);
    if (!job) return;
    if (!confirm(`重置「${job.name}」的索引？\n\n下次运行会重新读取一次远端目录做认领。列目录会计入 115 配额，只在索引异常时使用。`)) return;
    resetIndex(String(job.id));
  },

  'pick-local'() {
    snapshotForms();
    S.localPick = { path: '/host', dirs: [] };
    loadLocalPicker('/host');
  },

  'use-upload'() {
    snapshotForms();
    if (!S.jobForm) return;
    S.jobForm.options.source = '/upload';
    const input = document.getElementById('f-source');
    if (input) input.value = '/upload';
    render();
    toast('已填入 /upload。多设备投递请用「多设备备份 → 生成备份脚本」，那边会自动处理删本地');
  },

  async 'new-dest'() {
    snapshotForms();
    S.destForm = { id: null, name: '', address: 'http://', root: '/115open', has_secret: false };
    clearDestDraftSecret();
    S.probe = null;
    S.createdToken = null;
    S.error = null;
    render();
  },

  'edit-dest'(elm) {
    snapshotForms();
    const d = S.dests.find((x) => String(x.id) === elm.dataset.id);
    if (!d) return;
    S.destForm = { id: d.id, name: d.name, address: d.address, root: d.root, has_secret: d.has_secret };
    clearDestDraftSecret();
    S.probe = null;
    S.createdToken = null;
    S.error = null;
    render();
  },

  'cancel-dest'() {
    S.destForm = null; S.probe = null; S.createdToken = null; S.error = null;
    clearDestDraftSecret();
    render();
  },

  async 'save-dest'() {
    if (S.busy.saveDest) return;
    snapshotForms();
    const body = readDestForm();
    S.busy.saveDest = true;
    S.error = null;
    render();
    try {
      if (S.destForm.id) await api(`/destinations/${S.destForm.id}`, 'PUT', body);
      else await api('/destinations', 'POST', body);
      S.destForm = null;
      clearDestDraftSecret();
      await loadAll();
      toast('已保存');
    } catch (e) {
      S.error = e.message;
    } finally {
      S.busy.saveDest = false;
      render();
    }
  },

  async 'del-dest'(elm) {
    if (!confirm('删除这个目的地？')) return;
    const key = 'del-dest-' + elm.dataset.id;
    if (S.busy[key]) return;
    S.busy[key] = true;
    snapshotForms();
    render();
    try {
      await api(`/destinations/${elm.dataset.id}`, 'DELETE');
      await loadAll();
      toast('已删除');
    } catch (e) { toast(e.message, true); }
    finally { S.busy[key] = false; render(); }
  },

  async probe(elm) {
    const key = 'probe-' + elm.dataset.id;
    if (S.busy[key]) return;
    S.busy[key] = true;
    snapshotForms();
    render();
    try { await runProbe({ id: Number(elm.dataset.id) }); }
    finally { S.busy[key] = false; render(); }
  },

  async 'probe-form'() {
    if (S.busy.probeForm) return;
    snapshotForms();
    const input = readDestForm();
    S.busy.probeForm = true;
    render();
    try {
      // runProbe 自己会重渲染；这里不要提前读取已被替换的 DOM。
      await runProbe(input);
    } finally {
      S.busy.probeForm = false;
      render();
    }
  },

  async selftest(elm) {
    const id = elm.dataset.id;
    const key = 'selftest-' + id;
    if (S.busy[key]) return;
    S.busy[key] = true;
    snapshotForms();
    S.selftest = null;
    render();
    try {
      const res = await api(`/destinations/${id}/selftest`, 'POST');
      S.selftest = res;
    } catch (e) {
      S.selftest = { error: e.message };
    } finally {
      S.busy[key] = false;
      S.view = 'dests';
      render();
    }
  },

  'close-selftest'() { snapshotForms(); S.selftest = null; render(); },

  async 'sync-manifest'(elm) {
    const id = Number(elm.dataset.id);
    const key = 'sync-' + id;
    if (S.busy[key]) return;
    S.busy[key] = true;
    snapshotForms();
    render();
    try {
      const res = await api(`/destinations/${id}/sync-manifest`, 'POST');
      await loadAll();
      toast(`配置清单已同步到 ${res.remote_path}`);
    } catch (e) { toast(e.message, true); }
    finally { S.busy[key] = false; render(); }
  },

  'restore-mode'(elm) {
    snapshotRestoreForm();
    S.restore.mode = elm.dataset.mode;
    S.restore.inspect = null;
    S.restore.inspectError = null;
    S.restore.remotePick = null;
    render();
  },

  async 'restore-inspect'() {
    if (S.busy.restoreInspect) return;
    snapshotRestoreForm();
    S.busy.restoreInspect = true;
    S.restore.inspectError = null;
    render();
    try {
      const res = await api('/restore/inspect', 'POST', restoreConnPayload());
      S.restore.inspect = res;
      S.restore.remotePick = null;
      buildPlanFromInspect(res);
      toast(res.manifest_found ? '已读取云端配置清单' : '云盘已连通，请浏览目录选择要恢复的数据');
    } catch (e) {
      S.restore.inspect = null;
      S.restore.inspectError = e.message;
    } finally {
      S.busy.restoreInspect = false;
      render();
    }
  },

  async 'restore-browse-remote'() {
    if (S.busy.restoreBrowse) return;
    snapshotRestoreForm();
    if (S.restore.remotePick) {
      S.restore.remotePick = null;
      render();
      return;
    }
    S.busy.restoreBrowse = true;
    render();
    try {
      const res = await api('/restore/browse-remote', 'POST', Object.assign(restoreConnPayload(), {
        path: S.restore.inspect ? S.restore.inspect.root : S.restore.root,
      }));
      S.restore.remotePick = res;
    } catch (e) { toast(e.message, true); }
    finally { S.busy.restoreBrowse = false; render(); }
  },

  async 'remote-enter'(elm) {
    if (S.busy.restoreBrowse) return;
    snapshotRestoreForm();
    S.busy.restoreBrowse = true;
    render();
    try {
      S.restore.remotePick = await api('/restore/browse-remote', 'POST', Object.assign(restoreConnPayload(), {
        path: elm.dataset.path,
      }));
    } catch (e) { toast(e.message, true); }
    finally { S.busy.restoreBrowse = false; render(); }
  },

  'remote-close'() {
    snapshotRestoreForm();
    S.restore.remotePick = null;
    render();
  },

  async 'remote-add-mirror'(elm) {
    snapshotRestoreForm();
    const target = defaultWritableTarget(elm.dataset.name);
    const item = {
      id: S.restore.nextItemId++,
      enabled: true,
      kind: 'mirror',
      label: elm.dataset.name || '目录镜像',
      remote_dir: elm.dataset.path,
      subdir: '',
      target_dir: target,
      writable: false,
      writable_reason: '',
      target_note: '',
      overwrite_same_size: false,
      remote_exists: true,
      encrypted: false,
      fromManifest: false,
    };
    await checkSingleRestorePath(item);
    S.restore.planItems.push(item);
    toast(`已添加目录镜像：${elm.dataset.path}`);
    render();
  },

  async 'remote-add-archive'(elm) {
    snapshotRestoreForm();
    const name = elm.dataset.name || '归档';
    const path = elm.dataset.path;
    const enc = elm.dataset.enc === '1';
    const target = defaultWritableTarget(name.replace(/\.tar\.zst(\.age)?$/, ''));
    const item = {
      id: S.restore.nextItemId++,
      enabled: true,
      kind: 'archive',
      label: name,
      remote_file: path,
      versions: [{ name, path, size: 0, encrypted: enc }],
      target_dir: target,
      writable: false,
      writable_reason: '',
      target_note: '',
      remote_exists: true,
      encrypted: enc,
      fromManifest: false,
    };
    await checkSingleRestorePath(item);
    S.restore.planItems.push(item);
    toast(`已添加归档：${name}`);
    render();
  },

  'remote-add-sql'(elm) {
    snapshotRestoreForm();
    const name = elm.dataset.name || 'MySQL';
    const path = elm.dataset.path;
    const db = elm.dataset.db || 'restored_db';
    const enc = elm.dataset.enc === '1';
    S.restore.planItems.push({
      id: S.restore.nextItemId++,
      enabled: true,
      kind: 'mysql_dump',
      label: `MySQL / ${db}`,
      sourceDb: db,
      database: db,
      create_database: true,
      remote_file: path,
      versions: [{ name, path, size: 0, encrypted: enc }],
      remote_exists: true,
      encrypted: enc,
      fromManifest: false,
    });
    toast(`已添加 MySQL 转储：${db}`);
    render();
  },

  async 'remote-scan-mysql'(elm) {
    if (S.busy.scanMysql) return;
    snapshotRestoreForm();
    S.busy.scanMysql = true;
    render();
    try {
      const res = await api('/restore/browse-remote', 'POST', Object.assign(restoreConnPayload(), {
        path: elm.dataset.path,
        detect_mysql: true,
      }));
      const dbs = res.databases || [];
      if (!dbs.length) {
        toast('该目录下未发现 .sql.zst[.age] 转储文件', true);
      } else {
        dbs.forEach((db) => {
          const first = (db.versions || [])[0];
          if (!first) return;
          S.restore.planItems.push({
            id: S.restore.nextItemId++,
            enabled: true,
            kind: 'mysql_dump',
            label: `MySQL / ${db.database}`,
            sourceDb: db.database,
            database: db.database,
            create_database: true,
            remote_file: first.path,
            versions: db.versions,
            remote_exists: true,
            encrypted: !!first.encrypted,
            fromManifest: false,
          });
        });
        toast(`已发现并加入 ${dbs.length} 个 MySQL 库`);
      }
    } catch (e) { toast(e.message, true); }
    finally { S.busy.scanMysql = false; render(); }
  },

  'restore-remove-item'(elm) {
    snapshotRestoreForm();
    const id = Number(elm.dataset.id);
    S.restore.planItems = S.restore.planItems.filter((it) => it.id !== id);
    render();
  },

  'restore-select-all'() {
    snapshotRestoreForm();
    S.restore.planItems.forEach((it) => { it.enabled = true; });
    render();
  },

  'restore-select-none'() {
    snapshotRestoreForm();
    S.restore.planItems.forEach((it) => { it.enabled = false; });
    render();
  },

  async 'restore-check-item'(elm) {
    snapshotRestoreForm();
    const id = Number(elm.dataset.id);
    const it = S.restore.planItems.find((x) => x.id === id);
    if (!it) return;
    await checkSingleRestorePath(it);
    toast(it.writable ? '目标目录可写' : (it.writable_reason || '目标目录不可写'), !it.writable);
    render();
  },

  async 'restore-pick-local'(elm) {
    snapshotRestoreForm();
    const id = Number(elm.dataset.id);
    const it = S.restore.planItems.find((x) => x.id === id);
    await loadLocalPicker((it && it.target_dir) || '', {
      target: 'restore-item',
      itemId: id,
      preferWritable: true,
    });
  },

  async 'restore-test-mysql'() {
    if (S.busy.testMysql) return;
    snapshotRestoreForm();
    S.busy.testMysql = true;
    S.restore.mysql.testResult = null;
    S.restore.mysql.testError = null;
    render();
    try {
      S.restore.mysql.testResult = await api('/restore/test-mysql', 'POST', {
        host: S.restore.mysql.host,
        port: Number(S.restore.mysql.port || 3306),
        user: S.restore.mysql.user,
        password: S.restoreSecrets.mysql_password || '',
      });
      toast('MySQL 连接正常');
    } catch (e) {
      S.restore.mysql.testError = e.message;
    } finally {
      S.busy.testMysql = false;
      render();
    }
  },

  async 'restore-enable-candidates'(elm) {
    const id = Number(elm.dataset.id);
    try {
      const res = await api(`/restore/runs/${id}/enable-candidates`);
      S.restore.enablePanel = Object.assign({ restore_id: id }, res);
    } catch (e) { toast(e.message, true); }
    render();
  },

  'restore-enable-close'() { S.restore.enablePanel = null; render(); },

  async 'restore-enable-confirm'() {
    const p = S.restore.enablePanel;
    if (!p) return;
    const ids = Array.from(document.querySelectorAll('.r-enable-job:checked')).map((el) => Number(el.value));
    if (!ids.length) { toast('请先勾选要启用的任务', true); return; }
    if (!confirm(`确认启用这 ${ids.length} 个已还原任务？\n\n启用前请确认：源目录已就绪、挂载范围正确、目标目录可写。启用只改变启用状态，不会立即运行。`)) return;
    try {
      const res = await api(`/restore/runs/${p.restore_id}/enable`, 'POST', { job_ids: ids });
      toast(`已启用 ${(res.enabled || []).length} 个任务${(res.refused || []).length ? `，${res.refused.length} 个被拒绝` : ''}`);
      const res2 = await api(`/restore/runs/${p.restore_id}/enable-candidates`);
      S.restore.enablePanel = Object.assign({ restore_id: p.restore_id }, res2);
      await loadAll();
    } catch (e) { toast(e.message, true); }
    render();
  },

  async 'restore-start'() {
    if (S.busy.restoreStart) return;
    snapshotRestoreForm();
    const r = S.restore;
    const selected = r.planItems.filter((it) => it.enabled);
    const importCfg = r.inspect && r.inspect.manifest_found && r.importConfig ? {
      manifest: r.inspect.manifest,
      job_names: null,
      apply_policy: !!r.applyPolicy,
      remap: buildImportRemap(r),
    } : null;

    const items = selected.map((it) => {
      if (it.kind === 'mirror' || it.kind === 'mysql_mirror') {
        return {
          kind: 'mirror',
          label: it.label,
          remote_dir: it.remote_dir,
          subdir: (it.subdir || '').trim() || null,
          target_dir: (it.target_dir || '').trim(),
          overwrite_same_size: !!it.overwrite_same_size,
          job_name: it.fromManifest && it.jobName ? it.jobName : undefined,
        };
      }
      if (it.kind === 'archive' || it.kind === 'mysql_archive') {
        return {
          kind: 'archive',
          label: it.label,
          remote_file: it.remote_file,
          target_dir: (it.target_dir || '').trim(),
          is_mysql_datadir: it.kind === 'mysql_archive',
        };
      }
      return {
        kind: 'mysql_dump',
        label: it.label,
        remote_file: it.remote_file,
        host: (r.mysql.host || '').trim(),
        port: Number(r.mysql.port || 3306),
        user: (r.mysql.user || '').trim(),
        database: (it.database || '').trim(),
        create_database: !!it.create_database,
      };
    });

    if (!importCfg && !items.length) {
      toast('请至少勾选一项要恢复的内容', true);
      return;
    }

    S.busy.restoreStart = true;
    render();
    try {
      const payload = Object.assign(restoreConnPayload(), {
        import_config: importCfg,
        items,
        mysql_password: S.restoreSecrets.mysql_password || undefined,
        age_identity: (S.restoreSecrets.age_identity || '').trim() || undefined,
      });
      const res = await api('/restore/start', 'POST', payload);
      toast(`恢复任务 #${res.id} 已启动`);
      await openRestoreLog(res.id);
    } catch (e) {
      toast(e.message, true);
    } finally {
      S.busy.restoreStart = false;
      render();
    }
  },

  'open-restore-log'(elm) { return openRestoreLog(Number(elm.dataset.id)); },
  'close-restore-log'() {
    snapshotRestoreForm();
    clearInterval(S.restore.log.timer);
    S.restore.log = { restoreId: null, offset: 0, timer: null, text: '' };
    render();
  },
  async 'reload-restore-log'() { await pollRestoreLog(); render(); },
  async 'reload-restore-runs'() { await loadRestoreRuns(); render(); },
  async 'stop-restore'(elm) {
    const id = Number(elm.dataset.id);
    try {
      await api(`/restore/runs/${id}/stop`, 'POST');
      toast('已请求停止恢复任务');
      await loadRestoreRuns();
      render();
    } catch (e) { toast(e.message, true); }
  },

  'make-token'() {
    if (S.busy.makeToken) return;
    snapshotForms();
    const f = readDestForm();
    if (!f.user || !f.password) { toast('先填 CD2 账号和密码', true); return; }
    S.busy.makeToken = true;
    render();
    makeToken({ address: f.address, root: f.root, user: f.user, password: f.password })
      .finally(() => { S.busy.makeToken = false; render(); });
  },

  'access-new'() {
    document.getElementById('access-form').hidden = false;
    document.getElementById('access-name').focus();
  },
  'access-cancel'() { document.getElementById('access-form').hidden = true; },
  async 'access-create'(elm) {
    const val = id => document.getElementById('access-' + id).value.trim();
    const mode = val('mode');
    const grant = mode === 'task' ? { mode, job_id: Number(val('job')) }
      : { mode, device: val('device'), destination_id: Number(val('dest')) };
    if (mode === 'local') grant.root = val('root');
    if (!val('name') || (mode === 'task' ? !grant.job_id : !grant.device || !grant.destination_id)
      || (mode === 'local' && !grant.root)) return toast('请完整填写授权信息', true);
    if (location.protocol !== 'https:' && !confirm('HTTP 会明文传输密钥。确认当前是可信网络并继续？')) return;
    elm.disabled = true;
    try {
      const secret = Array.from(crypto.getRandomValues(new Uint8Array(32)), b => b.toString(16).padStart(2, '0')).join('');
      const can_run = document.getElementById('access-run').checked;
      const { id } = await api('/access-keys', 'POST', { name: val('name'), grant, can_run, secret });
      const config = { base_url: location.origin + '/api/v1', token: 'qm_' + id + '_' + secret, grant, can_run };
      const link = document.createElement('a');
      link.href = URL.createObjectURL(new Blob([JSON.stringify(config, null, 2)], { type: 'application/json' }));
      link.download = 'quantumark-' + id + '.qm-access.json';
      link.click();
      setTimeout(() => URL.revokeObjectURL(link.href), 10000);
      toast('已创建密钥，请妥善保存下载的配置');
      await refreshAccessKeys();
    } catch (e) { toast(e.message, true); }
    finally { elm.disabled = false; }
  },
  async 'access-revoke'(elm) {
    if (!confirm('撤销后该密钥将不能再调用接口。已创建的任务及其定时计划继续保留。')) return;
    try {
      await api('/access-keys/' + elm.dataset.id, 'DELETE');
      await refreshAccessKeys();
      toast('已撤销密钥');
    } catch (e) { toast(e.message, true); }
  },

  async 'save-policy'() {
    if (S.busy.savePolicy) return;
    const num = (id) => Number((document.getElementById(id) || {}).value || 0);
    const body = {
      file_gap_ms: num('p-file-gap'), list_gap_ms: num('p-list-gap'), delete_gap_ms: num('p-del-gap'),
      rpc_gap_ms: num('p-rpc-gap'), poll_ms: num('p-poll'), max_failures: num('p-maxfail'),
      upload_batch: num('p-batch'), rpc_concurrency: num('p-rpc-conc'),
      cooldown_minutes: num('p-cooldown'), misfire_window_s: num('p-misfire'),
      upload_timeout_minutes: num('p-upload-timeout'),
      upload_immediately: !!(document.getElementById('p-imm') || {}).checked,
    };
    S.busy.savePolicy = true;
    render();
    try {
      await api('/policy', 'PUT', body);
      S.policy = await api('/policy');
      toast('已保存');
    } catch (e) { toast(e.message, true); }
    finally { S.busy.savePolicy = false; render(); }
  },

  async 'save-password'() {
    if (S.busy.savePassword) return;
    const oldPw = (document.getElementById('pw-old') || {}).value || '';
    const newPw = (document.getElementById('pw-new') || {}).value || '';
    S.busy.savePassword = true;
    render();
    try {
      await api('/password', 'POST', { old: oldPw, new: newPw });
      toast('密码已修改');
    } catch (e) { toast(e.message, true); }
    finally { S.busy.savePassword = false; render(); }
  },

  async keygen() {
    if (S.busy.keygen) return;
    snapshotForms();
    S.busy.keygen = true;
    render();
    try {
      S.ageKey = await api('/age/keygen', 'POST');
      if (S.jobForm && S.ageKey.recipient) S.jobForm.options.age_recipient = S.ageKey.recipient;
    } catch (e) { toast(e.message, true); }
    finally { S.busy.keygen = false; render(); }
  },

  'open-log'(elm) { return openLog(Number(elm.dataset.run)); },
  'close-log'() {
    snapshotForms();
    clearInterval(S.log.timer);
    S.log = { runId: null, offset: 0, timer: null, text: '' };
    render();
  },
  async 'reload-log'() {
    if (S.busy.reloadLog) return;
    S.busy.reloadLog = true;
    render();
    try {
      await pollLog();
    } finally { S.busy.reloadLog = false; render(); }
  },
  'inbound-focus'(elm) {
    const id = Number(elm.dataset.id);
    S.inbound.focusJob = S.inbound.focusJob === id ? null : id;
    S.inbound.detail = null;
    loadInbound().then(() => render());
  },

  // 入站计划沿用专用编辑表单，任务管理只直接切换定时状态。
  async 'inbound-open'(elm) {
    snapshotForms();
    const id = Number(elm.dataset.id);
    S.view = 'inbound';
    S.error = null;
    await loadInbound();
    actions['inbound-edit']({ dataset: { id: String(id) } });
  },

  'inbound-pick'() {
    snapshotForms();
    // 从当前的投递目录起跳（默认同路径映射下就是宿主真实路径）；
    // 还没配过时退到快捷入口里的可写目录，不再写死 /upload。
    const current = (S.inbound.source && S.inbound.source.source && S.inbound.source.source.path) || '';
    const writable = ((S.inbound.source && S.inbound.source.shortcuts) || [])
      .find((s) => s.writable && s.path);
    loadLocalPicker(current || (writable && writable.path) || '/', { preferWritable: true, target: 'inbound-source' });
  },

  async 'inbound-save-source'() {
    if (S.busy.saveInboundSource) return;
    const body = readInboundSourceForm();
    S.busy.saveInboundSource = true;
    S.error = null;
    render();
    try {
      await api('/inbound/source', 'PUT', body);
      await loadInbound();
      toast('投递目录已保存');
    } catch (e) {
      S.error = e.message;
      toast(e.message, true);
    } finally {
      S.busy.saveInboundSource = false;
      render();
    }
  },

  async 'inbound-clear-source'() {
    if (!confirm('清除投递目录设置？队列全部删掉之后才能清除。')) return;
    try {
      await api('/inbound/source', 'DELETE');
      await loadInbound();
      toast('已清除');
    } catch (e) { toast(e.message, true); }
    render();
  },

  'inbound-new-queue'() {
    snapshotForms();
    const d = S.dests.find(d => d.id === S.inbound.firstDest) || S.dests[0];
    S.inbound.form = {
      id: null, name: '', enabled: true,
      destination_id: d ? d.id : 0,
      remote_dir: d ? inboundRemoteRoot(d) : '',
      autoRemote: true,
      cron: '0 * * * *', subdir: '', exclude: [],
      inbound: inboundDefaults(),
    };
    S.error = null;
    render();
  },

  'inbound-edit'(elm) {
    snapshotForms();
    const id = Number(elm.dataset.id);
    const it = (S.inbound.items || []).find((x) => x.job_id === id);
    if (!it) return;
    const src = (S.inbound.source && S.inbound.source.source) || null;
    // 子目录 = 任务源目录相对全局投递目录的那一段
    let subdir = '';
    if (src && it.source && it.source.startsWith(src.path.replace(/\/+$/, '') + '/')) {
      subdir = it.source.slice(src.path.replace(/\/+$/, '').length + 1);
    }
    S.inbound.form = {
      id,
      name: it.name,
      enabled: it.enabled !== false,
      destination_id: it.destination_id || 0,
      remote_dir: it.remote_dir,
      cron: it.cron || '',
      subdir,
      exclude: it.exclude || [],
      inbound: it.inbound || inboundDefaults(),
    };
    S.error = null;
    render();
  },

  'inbound-cancel-queue'() {
    S.inbound.form = null;
    S.error = null;
    render();
  },

  async 'inbound-save-queue'(elm) {
    if (S.busy.saveInbound) return;
    if (!S.dests.length) { toast('请先配置目的地', true); return; }
    const first = elm.dataset.default;
    const select = document.getElementById('ib-first-dest');
    const dest = select ? S.dests.find(d => d.id === Number(select.value)) : S.dests[0];
    if (first && !dest) { toast('请选择目的地', true); return; }
    const body = first ? defaultInboundJob(dest) : readInboundQueueForm();
    if (!body.name) { S.error = '计划名称不能为空'; render(); return; }
    if (!body.destination_id) { S.error = '请选择目的地'; render(); return; }
    S.busy.saveInbound = true;
    S.error = null;
    render();
    try {
      const { id, ...payload } = body;
      if (id) {
        await api('/inbound/' + id, 'PUT', payload);
        // 修改计划后重新核对路径，避免下载仍指向旧目录的脚本。
        const draft = S.inbound.drafts.get(id);
        if (draft) {
          draft.result = null;
          draft.downloaded = false;
        }
      } else {
        const created = await api('/inbound', 'POST', payload);
        S.deviceLegacy = null;
        S.deviceEdit = 'new';
        S.deviceId = null;
        S.devicePlan = created.id;
        syncUrl('devices');
      }
      S.inbound.form = null;
      await loadInbound();
      await loadAll();
      toast('已保存');
    } catch (e) {
      S.error = e.message;
      if (first) toast(e.message, true);
    } finally {
      S.busy.saveInbound = false;
      render();
      document.querySelector('.ib-steps')?.scrollIntoView({ block: 'start' });
    }
  },
  async 'inbound-run'(elm) {
    const id = Number(elm.dataset.id);
    try {
      await api('/jobs/' + id + '/run', 'POST');
      toast('已排队');
      await loadInbound();
    } catch (e) { toast(e.message, true); }
    render();
  },
  async 'receipt-key'(elm) {
    const id = Number(elm.dataset.id);
    const device = elm.dataset.name || (prompt('输入设备名，与推送脚本中的设备名一致') || '').trim();
    if (!device) return;
    const existing = S.inbound.detail.devices.find(x => x.name.toLowerCase() === device.toLowerCase());
    if (existing && existing.name !== device) return toast('请使用已登记设备的大小写');
    if (existing?.receipts_enabled && !confirm('重置后旧配置立即失效，确定继续？')) return;
    const allow_http = location.protocol === 'http:' && !window.isSecureContext;
    if (allow_http && !confirm('当前使用 HTTP，密钥和文件信息将以明文在网络中传输。建议改用 HTTPS。仅在可信内网继续，确认允许 HTTP？')) return;
    try {
      const token = Array.from(crypto.getRandomValues(new Uint8Array(32)), b => b.toString(16).padStart(2, '0')).join('');
      const url = location.origin + '/api/inbound/' + id + '/receipts';
      await api('/inbound/' + id + '/devices/receipt', 'PUT', { device, token });
      const queue = S.inbound.detail.job.queue;
      const file = new Blob([JSON.stringify({ device, queue, url, token, allow_http })], { type: 'application/json' });
      const link = document.createElement('a');
      link.href = URL.createObjectURL(file);
      link.download = device + '-' + id + '.qm-receipt.json';
      link.click();
      setTimeout(() => URL.revokeObjectURL(link.href), 10000);
      toast('已启用只读回执，请妥善保存下载的设备配置');
      await loadInbound();
    } catch (e) { toast(e.message, true); }
    render();
  },
  async 'receipt-revoke'(elm) {
    if (!confirm('撤销后该设备将无法查询回执。SMB 投递和删除授权不受影响。')) return;
    try {
      await api('/inbound/' + Number(elm.dataset.id) + '/devices/receipt', 'PUT', { device: elm.dataset.name, token: null });
      await loadInbound();
      toast('已撤销回执权限');
    } catch (e) { toast(e.message, true); }
    render();
  },
  async 'inbound-trust'(elm) {
    const id = Number(elm.dataset.id);
    const name = elm.dataset.name;
    const trusted = elm.dataset.trusted === '1';
    if (trusted && !confirm('授权后，该设备的删除标记可自动删除其目录下已备份的云端文件。确定授权？')) return;
    try {
      await api('/inbound/' + id + '/devices/trust', 'POST', { names: [name], trusted });
      toast(trusted ? '已允许自动删除' : '已撤销自动删除');
      await loadInbound();
    } catch (e) { toast(e.message, true); }
    render();
  },
  async 'inbound-release'(elm) {
    const id = Number(elm.dataset.id);
    try {
      await api('/inbound/' + id + '/failures/release', 'POST', { rels: [elm.dataset.rel] });
      toast('已放行，下一轮重试');
      await loadInbound();
    } catch (e) { toast(e.message, true); }
    render();
  },
  async 'inbound-confirm'(elm) {
    const id = Number(elm.dataset.id);
    try {
      const result = await api('/inbound/' + id + '/deletions/confirm', 'POST', { ids: [Number(elm.dataset.entry)] });
      toast(result.confirmed ? '已确认本次删除，设备信任状态不变' : '请求状态已变化，请查看最新记录');
      await loadInbound();
    } catch (e) { toast(e.message, true); }
    render();
  },
  async 'inbound-reject'(elm) {
    const id = Number(elm.dataset.id);
    try {
      const result = await api('/inbound/' + id + '/deletions/reject', 'POST', { ids: [Number(elm.dataset.entry)] });
      toast(result.rejected ? '已拒绝' : '请求状态已变化，请查看最新记录');
      await loadInbound();
    } catch (e) { toast(e.message, true); }
    render();
  },

  'inbound-plan-open'(elm) {
    snapshotForms();
    const id = Number(elm.dataset.id);
    S.inbound.plan = S.inbound.drafts.get(id) || newDevicePlan(id);
    S.inbound.drafts.delete(id);
    render();
    document.querySelector('.ib-steps')?.scrollIntoView({ block: 'start' });
  },
  'inbound-download'() {
    const p = S.inbound.plan;
    if (!p?.result) return;
    const script = p.result.script;
    const link = document.createElement('a');
    link.href = URL.createObjectURL(new Blob([script], { type: 'application/octet-stream' }));
    link.download = clientFile(p);
    link.click();
    p.downloaded = true;
    setTimeout(() => URL.revokeObjectURL(link.href), 10000);
  },
  'inbound-plan-back'() {
    const p = S.inbound.plan;
    p.result = null;
    p.downloaded = false;
    render();
  },
  'inbound-plan-pause'() {
    snapshotInboundPlanForm();
    const p = S.inbound.plan;
    S.inbound.drafts.set(p.jobId, p);
    S.inbound.plan = null;
    render();
  },
  async 'inbound-plan-close'() {
    const p = S.inbound.plan;
    if (!p.downloaded && !confirm('还没有下载脚本。完成后会清除本次填写的设备和目录，确定继续？')) return;
    S.inbound.plan = null;
    S.inbound.focusJob = null;
    S.inbound.detail = null;
    await loadInbound();
    render();
    document.querySelector(`[data-act="inbound-plan-open"][data-id="${p.jobId}"]`)?.scrollIntoView({ block: 'center' });
  },
  async 'inbound-plan-generate'(elm) {
    if (!S.inbound.plan || S.inbound.plan.busy) return;
    snapshotForms();
    const p = S.inbound.plan;
    const id = Number(elm.dataset.id || p.jobId);
    p.busy = true;
    p.error = null;
    p.result = null;
    render();
    try {
      const sources = String(p.sources || '')
        .split(/\r?\n/)
        .map((x) => x.trim())
        .filter(Boolean);
      const res = await api('/inbound/' + id + '/plan', 'POST', {
        platform: p.platform, minutes: p.minutes || 30,
        device: String(p.device || '').trim(),
        mount: String(p.mount || '').trim(),
        sources,
      });
      p.result = res;
      p.jobId = id;
    } catch (e) {
      p.error = e.message;
    } finally {
      p.busy = false;
      render();
      document.querySelector('.ib-steps')?.scrollIntoView({ block: 'start' });
    }
  },
  async 'reload-runs'() {
    if (S.busy.reloadRuns) return;
    S.busy.reloadRuns = true;
    render();
    try {
      await loadRuns();
      S.devices = await api('/devices');
    } catch (e) { toast(e.message, true); }
    finally { S.busy.reloadRuns = false; render(); }
  },

  'use-new-token'() {
    if (!S.createdToken) return;
    S.destDraftSecrets.token = S.createdToken;
    const input = document.getElementById('d-token');
    if (input) input.value = S.createdToken;
    toast('已填入，别忘了保存');
  },

  async 'copy'(elm) {
    const input = document.getElementById(elm.dataset.target);
    if (!input) return;
    if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
      try {
        await navigator.clipboard.writeText(input.value);
        toast('已复制');
        return;
      } catch (e) { /* 非安全上下文或权限被拒时改用选中复制 */ }
    }
    input.focus();
    input.select();
    try {
      if (document.execCommand('copy')) {
        toast('已复制');
        return;
      }
    } catch (e) { /* 旧浏览器不支持时提示手动复制 */ }
    toast('复制失败，请手动选择复制', true);
  },

  async 'setup'() { await doSetup(); },
  async 'login'() { await doLogin(); },
};

async function runProbe(input) {
  if (S.destForm) S.destForm = Object.assign({}, S.destForm, destFormPublic(input));
  try {
    const res = await api('/destinations/probe', 'POST', input);
    S.probe = { report: res.report, missing_permissions: res.missing_permissions };
    S.view = 'dests';
    render();
  } catch (e) {
    S.probe = { error: e.message };
    S.view = 'dests';
    render();
  }
}

async function makeToken(input) {
  if (S.destForm) S.destForm = Object.assign({}, S.destForm, destFormPublic(input));
  try {
    const res = await api('/token/create', 'POST', input);
    S.createdToken = res.token;
    render();
    toast('令牌已生成');
  } catch (e) { toast(e.message, true); }
}

async function resetIndex(id) {
  const key = 'reset-' + id;
  if (S.busy[key]) return;
  S.busy[key] = true;
  snapshotForms();
  render();
  try {
    await api(`/jobs/${id}/reset-index`, 'POST');
    toast('索引已重置，下次运行会重新认领');
    await loadAll();
  } catch (e) { toast(e.message, true); }
  finally { S.busy[key] = false; render(); }
}

async function loadLocalPicker(path, opts) {
  snapshotForms();
  const prev = S.localPick || {};
  const target = (opts && opts.target) || prev.target || 'job-source';
  const itemId = opts && opts.itemId != null ? opts.itemId : prev.itemId;
  const preferWritable = opts && opts.preferWritable != null ? opts.preferWritable : !!prev.preferWritable;
  const q = new URLSearchParams();
  if (path) q.set('path', path);
  if (preferWritable) q.set('prefer_writable', '1');
  try {
    const res = await api('/browse?' + q.toString());
    S.localPick = {
      target,
      itemId,
      preferWritable,
      path: res.path,
      parent: res.parent,
      dirs: res.dirs || [],
      writable: !!res.writable,
      writable_reason: res.writable_reason || '',
      shortcuts: res.shortcuts || [],
    };
    render();
  } catch (e) {
    // 若用户填的嵌套子目录尚不存在，退回探测默认可写目录
    if (path && preferWritable) {
      try {
        const res = await api('/browse?prefer_writable=1');
        S.localPick = {
          target,
          itemId,
          preferWritable,
          path: res.path,
          parent: res.parent,
          dirs: res.dirs || [],
          writable: !!res.writable,
          writable_reason: res.writable_reason || '',
          shortcuts: res.shortcuts || [],
        };
        render();
        return;
      } catch (_) { /* 交给下方报错 */ }
    }
    toast(e.message, true);
  }
}

function viewLocalPicker() {
  const p = S.localPick;
  const isRestore = p.target === 'restore-item';
  const isInboundSource = p.target === 'inbound-source';
  const dirs = (p.dirs || []).map((d) =>
    `<div style="margin:4px 0"><a href="#" data-act="local-enter" data-path="${esc(d.path)}">${navIcon('folder')}${esc(d.name)}</a></div>`
  ).join('') || '<p class="hint">没有子目录</p>';
  const shortcutBtns = (p.shortcuts || []).map((sc) =>
    `<button class="small" data-act="local-enter" data-path="${esc(sc.path)}">${esc(sc.label)}${sc.writable ? ' · 可写' : ' · 只读'}</button>`
  ).join('');
  return `<div class="panel">
    <div class="inline" style="justify-content:space-between">
      <h2 style="margin:0">${isRestore ? '选择本地恢复目录' : (isInboundSource ? '选择投递目录' : '选择源目录')}</h2>
      <button class="small" data-act="local-close">关闭</button>
    </div>
    <p class="hint mono">${esc(p.path)} ${p.writable ? '<span class="badge ok">可写</span>' : '<span class="badge warn">只读</span>'}</p>
    ${(isRestore || isInboundSource) && !p.writable && p.writable_reason ? `<div class="warnbox" style="margin-bottom:8px">${esc(p.writable_reason)}</div>` : ''}
    <div class="row-actions" style="margin-bottom:8px">
      ${p.parent ? `<button class="small" data-act="local-enter" data-path="${esc(p.parent)}">上一级</button>` : ''}
      ${shortcutBtns || '<button class="small" data-act="local-enter" data-path="/upload">投递目录 /upload</button>'}
      <button class="small primary" data-act="local-use" data-path="${esc(p.path)}">用这个目录</button>
    </div>
    ${dirs}
  </div>`;
}

// 事件委托
document.addEventListener('click', async (ev) => {
  const elm = ev.target.closest('[data-act]');
  if (!elm) return;
  const act = elm.dataset.act;
  if (act === 'local-enter') {
    ev.preventDefault();
    snapshotForms();
    await loadLocalPicker(elm.dataset.path);
    return;
  }
  if (act === 'local-use') {
    ev.preventDefault();
    snapshotForms();
    if (S.localPick && S.localPick.target === 'restore-item') {
      const it = S.restore.planItems.find((x) => x.id === S.localPick.itemId);
      if (it) {
        it.target_dir = elm.dataset.path;
        it.writable = !!S.localPick.writable;
        it.writable_reason = S.localPick.writable_reason || '';
      }
    } else if (S.localPick && S.localPick.target === 'inbound-source') {
      const chosen = elm.dataset.path;
      S.localPick = null;
      render();
      const input = document.getElementById('ib-path');
      if (input) {
        input.value = chosen;
        const section = input.closest('details');
        if (section) section.open = true;
      }
      return;
    } else {
      if (S.jobForm) S.jobForm.options.source = elm.dataset.path;
      const input = document.getElementById('f-source');
      if (input) input.value = elm.dataset.path;
    }
    S.localPick = null;
    render();
    return;
  }
  if (act === 'local-close') {
    snapshotForms();
    S.localPick = null;
    render();
    return;
  }
  // 类型切换时重渲染表单
  if (act === 'noop') return;
  const fn = actions[act];
  if (fn) {
    ev.preventDefault();
    await fn(elm);
  }
});

document.addEventListener('toggle', ev => {
  if (ev.target.isConnected && ev.target.matches('.task-group')) S.taskOpen.set(ev.target.dataset.group, ev.target.open);
}, true);

document.addEventListener('change', async (ev) => {
  if (ev.target.matches('[data-all],[data-folder]')) return updateSelection(ev.target);
  if (ev.target.dataset.taskFilter) {
    snapshotForms();
    S.taskFilter[ev.target.dataset.taskFilter] = ev.target.value;
    S.taskOpen.clear();
    render();
    return;
  }
  if (ev.target.id === 'push-device' || ev.target.id === 'push-folder') {
    if (ev.target.id === 'push-device') {
      S.pushDevice = Number(ev.target.value);
      S.pushFolder = null;
    } else S.pushFolder = ev.target.value;
    document.getElementById('push-records').outerHTML = pushHistory();
    return;
  }
  if (ev.target.id === 'access-mode') {
    const mode = ev.target.value;
    document.querySelectorAll('#access-form [data-grant]').forEach(el => {
      el.hidden = !el.dataset.grant.split(' ').includes(mode);
    });
    document.getElementById('access-device').value = mode === 'local' ? 'fnos' : '';
    document.getElementById('access-run').checked = false;
    return;
  }
  if (ev.target.id === 'ib-first-dest') S.inbound.firstDest = Number(ev.target.value);
  if (ev.target.id === 'iq-dest') suggestRemote();
  const plan = S.inbound.plan;
  if (plan && ['ip-os', 'ip-minutes'].includes(ev.target.id)) {
    snapshotForms();
    if (ev.target.id === 'ip-os') {
      plan.mounts ??= {};
      plan.mounts[plan.platform] = plan.mount;
      plan.platform = ev.target.value;
      plan.mount = plan.mounts[plan.platform] ?? clientMount(plan.platform);
    } else plan.minutes = Number(ev.target.value);
    plan.error = plan.result = null;
    render();
    return;
  }
  if (S.view === 'inbound' && S.inbound.form && ev.target.id === 's-kind') {
    const previous = S.inbound.form.cron;
    snapshotInboundForm();
    if (ev.target.value === 'custom') S.inbound.form.cron = '17 4 * * 1-5';
    if (ev.target.value === 'daily' && previous === '') S.inbound.form.cron = '0 3 * * *';
    render();
    return;
  }
  // 切换"什么时候运行"：保留其它字段，按旧时间给新方式一个合理默认值
  if (ev.target && ev.target.id === 's-kind' && S.jobForm) {
    snapshotForms();
    const body = readJobForm();
    const prev = parseCronToState(body.cron);
    const hour = prev.hour ?? 3;
    const minute = prev.minute ?? 0;
    const kind = ev.target.value;
    let seed = '';
    if (kind === 'hourly') seed = `${minute} * * * *`;
    else if (kind === 'daily') seed = `${minute} ${hour} * * *`;
    else if (kind === 'weekly') seed = `${minute} ${hour} * * ${(prev.days || [1]).join(',')}`;
    else if (kind === 'monthly') seed = `${minute} ${hour} ${prev.dom || 1} * *`;
    else if (kind === 'custom') seed = body.cron && body.cron.trim() ? body.cron.trim() : '0 4 * * *';
    S.jobForm = Object.assign({}, S.jobForm, {
      name: body.name, enabled: body.enabled, destination_id: body.destination_id,
      remote_dir: body.remote_dir, keep: body.keep, options: body.options, cron: seed,
    });
    render();
    return;
  }
  if (ev.target.id === 'f-custom-remote' && S.jobForm) {
    snapshotForms();
    S.jobForm.customRemote = ev.target.checked;
    render();
    return;
  }
  if (ev.target && ev.target.id === 'f-mode' && S.jobForm) {
    // 切方式等价于换一组选项，先保存公共字段，再按当前类型重新解析。
    snapshotForms();
    // 输入框消失前读取数据库密码，避免切换方式后丢失。
    const pw = (document.getElementById('f-dbpass') || {}).value;
    if (pw) S.jobDraftSecrets.mysql_password = pw;
    const current = readJobForm();
    S.jobForm.options = current.options;
    S.jobForm.name = current.name;
    S.jobForm.destination_id = current.destination_id;
    S.jobForm.remote_dir = current.remote_dir;
    S.jobForm.cron = current.cron || '';
    S.jobForm.keep = current.keep;
    S.jobForm.enabled = current.enabled;
    render();
    return;
  }
  if (ev.target && ev.target.id === 'f-kind' && S.jobForm) {
    const wasMysql = S.jobForm.kind === 'mysql';
    snapshotForms();
    const body = readJobForm();
    // 切换类型时保留基本信息和已有源目录；MySQL 的连库参数与普通目录参数互相独立。
    const defaultExclude = ['@eaDir', '#recycle', '.DS_Store', 'Thumbs.db', '._*', '*.tmp', '*.part', '*.bmpart', '*.qmpart', 'qm_push.py', 'qm_push.ps1', 'qm_push.command', 'qm_push.cmd', '.qm-delete', '.stfolder', '.Trash*'];
    S.jobForm = Object.assign({}, S.jobForm, {
      name: body.name,
      destination_id: body.destination_id,
      remote_dir: body.remote_dir,
      cron: body.cron || '',
      keep: body.keep,
      enabled: body.enabled,
      kind: ev.target.value,
      options: ev.target.value === 'mysql'
        ? { mode: 'dump', host: '', port: 3306, user: '', databases: [], extra_args: [], source: body.options.source || '', exclude: [], zstd_level: 3, age_recipient: null }
        : { source: body.options.source || '', include: [], exclude: defaultExclude, sync_delete: false, delete_local: false, local_trash: null, zstd_level: 3, age_recipient: null },
    });
    if (wasMysql && !S.jobForm.customRemote && ev.target.value !== 'mysql') {
      const dest = S.dests.find(d => d.id === body.destination_id);
      if (dest) S.jobForm.remote_dir = inboundRemoteRoot(dest);
    }
    // 数据库密码只在当前编辑会话中保留。
    if (ev.target.value !== 'mysql') clearJobDraftSecret();
    render();
  }
  if (ev.target && ev.target.dataset && ev.target.dataset.dow) {
    updateSchedulePreview();
  }
  if (ev.target && ev.target.id === 'run-filter') {
    const previous = S.runFilter;
    S.runFilter = ev.target.value;
    try {
      await loadRuns();
      if (!updateRunsContent()) render();
    } catch (e) {
      S.runFilter = previous;
      ev.target.value = previous;
      toast(e.message, true);
    }
  }
  if (ev.target && ev.target.id === 'f-del-local' && S.jobForm) {
    snapshotForms();
    render();
  }
  if (ev.target && (ev.target.dataset.restoreToggle || ['r-import-cfg', 'r-remap-src', 'r-remap-mysql'].includes(ev.target.id) || (ev.target.id && ev.target.id.startsWith('ri-ver-')))) {
    snapshotRestoreForm();
    render();
  }
});

window.addEventListener('hashchange', async () => {
  const view = readHashView();
  if (!view || view === S.view) return;
  snapshotForms();
  S.view = view;
  if (view === 'dashboard') await refreshDashboardIfActive();
  if (view === 'devices') { S.deviceId = S.deviceEdit = null; await loadAll(); }
  if (view === 'runs') await loadRuns();
  if (view === 'inbound') await loadInbound();
  if (view === 'restore') {
    initRestoreDefaultMode();
    await loadRestoreRuns();
  }
  if (view !== 'runs' && S.log.timer) {
    clearInterval(S.log.timer);
    S.log = { runId: null, offset: 0, timer: null, text: '' };
  }
  if (view !== 'restore' && S.restore.log.timer) {
    clearInterval(S.restore.log.timer);
    S.restore.log.timer = null;
  }
  render();
});

window.addEventListener('beforeunload', (ev) => {
  const pending = p => p && !p.downloaded && (p.device || p.sources);
  if (pending(S.inbound.plan) || [...S.inbound.drafts.values()].some(pending)) {
    ev.preventDefault();
    ev.returnValue = true;
  }
});

document.addEventListener('input', (ev) => {
  if (['f-device', 'f-port', 'f-dest'].includes(ev.target.id)) updateMysqlRemote();
  if (['f-name', 'f-dest'].includes(ev.target.id) && S.jobForm?.fromLocal && !S.jobForm.customRemote && S.jobForm.kind !== 'mysql') {
    document.getElementById('f-remote').value = S.jobForm.remote_dir = localRemote(
      document.getElementById('f-dest').value, document.getElementById('f-name').value);
  }
  if (ev.target.id === 'f-remote' && S.jobForm && !S.jobForm.id) S.jobForm.customRemote = true;
  if (ev.target.id === 'iq-remote' && S.inbound.form) S.inbound.form.autoRemote = !ev.target.value;
  if (ev.target && ['ip-device', 'ip-mount', 'ip-sources'].includes(ev.target.id) && S.inbound.plan) {
    snapshotInboundPlanForm();
    S.inbound.plan.error = null;
    return;
  }
  if (ev.target && ['s-time', 's-min', 's-dom', 's-cron'].includes(ev.target.id)) {
    updateSchedulePreview();
  }
  if (ev.target && ev.target.id === 'f-dbpass') {
    if (ev.target.value) S.jobDraftSecrets.mysql_password = ev.target.value;
    else delete S.jobDraftSecrets.mysql_password;
  }
  if (ev.target && ev.target.id === 'd-token') {
    if (ev.target.value) S.destDraftSecrets.token = ev.target.value;
    else delete S.destDraftSecrets.token;
  }
  if (ev.target && ev.target.id === 'd-pass') {
    if (ev.target.value) S.destDraftSecrets.password = ev.target.value;
    else delete S.destDraftSecrets.password;
  }
  if (ev.target && ev.target.id === 'r-token') S.restoreSecrets.token = ev.target.value;
  if (ev.target && ev.target.id === 'r-pass') S.restoreSecrets.password = ev.target.value;
  if (ev.target && ev.target.id === 'r-mysql-pass') S.restoreSecrets.mysql_password = ev.target.value;
  if (ev.target && ev.target.id === 'r-age-key') S.restoreSecrets.age_identity = ev.target.value;
});

document.addEventListener('keydown', (ev) => {
  if (ev.key === 'Enter') {
    const id = ev.target && ev.target.id;
    if (id === 'login-password') { ev.preventDefault(); doLogin(); }
    if (id === 'setup-password') { ev.preventDefault(); doSetup(); }
  }
});

boot();
