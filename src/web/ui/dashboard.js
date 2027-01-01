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
  // 只有同时给出本地与云端容量时才做填充对比；否则按各分段占比着色（如中转与云端分布）。
  const compare = local != null && cloud != null;
  const max = compare ? Math.max(local, cloud) : 0;
  const fill = !compare ? null : !max ? 0 : Math.min(local, cloud) / max * 100;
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

function deviceTransfers(jobs, history = false) {
  const host = localDeviceName();
  const plans = jobs.filter(j => Array.isArray(j.devices) && (!history || !S.runFilter || String(j.id) === S.runFilter));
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
      : pending.failed ? `${pending.failed} 个失败` : pending.files ? (job.drilling?'演练中':processing?'计划执行中':job.running?'已排队':!job.enabled?'定时已暂停':'等待上传')
      : d.files ? '队列已清空' : '等待推送';
    const warning = queue?.unavailable || queue?.incomplete || pending.failed;
    const local = d.source ? '本地 ' + fmtBytes(d.source.bytes) : '本地未上报';
    const comparison = d.source ? size(d.source.files,d.source.bytes) + ' · ' + capacityDiff(d.source.bytes,d.bytes) : local;
    const cloud = size(d.files,d.bytes);
    const nas = available ? size(pending.files,pending.bytes) : '—';
    // 两端可能包含同一文件的不同版本，条形图仅表示容量分布。
    const total = pending.bytes + d.bytes;
    const bar = available && !queue.incomplete && total ? capacityBar([
      {name:host+' 待上传',detail:nas,weight:pending.bytes,basis:'容量'},
      {name:'115 已备份',detail:cloud,weight:d.bytes,basis:'容量',cloud:true},
    ].filter(v=>v.weight),null,null,d.name+' · 中转与云端容量分布',true) : '';
    return `<div class="transfer-line">
      <div class="transfer-name"><strong>${esc(d.name || '根目录文件')}</strong> <small>${online}</small>
        <small title="${esc(comparison)}">${esc(local)}</small></div>
      <div data-caption="设备 → ${esc(host)}" class="${info.failed?'transfer-error':''}">${esc(push)}
        <small>${esc(report || '—')}</small>${info.failed?`<small class="transfer-error">${info.failed} 个目录推送失败</small>`:''}</div>
      <div data-caption="${esc(host)} 待上传">${nas}
        <small class="${warning?'transfer-error':''}">${waiting}</small></div>
      <div data-caption="115 已备份">${cloud}
        <small>${esc(info.uploaded_at || (d.files?'已有索引':'尚无上传记录'))}</small></div>
      ${bar?`<div class="transfer-scale">${bar}</div>`:''}
    </div>`;
  }
  return `<section class="transfers">
    <div class="dashboard-heading"><h2>${history ? '当前传输进度' : '设备传输'}</h2>${history ? '' : '<a href="#runs">推送与上传记录 →</a>'}</div>
    ${plans.map(job=>{
      const rows = [...job.devices];
      const known = new Set(rows.map(d=>d.name));
      for (const name of Object.keys(job.inbox?.devices || {})) {
        if (!known.has(name)) rows.push({name,files:0,bytes:0});
      }
      const busy = job.running || S.busy['run-'+job.id];
      const activeLabel = job.drilling ? '演练中' : job.last_run?.status==='running'?'计划执行中':'已排队';
      const next = !job.enabled ? '定时已暂停' : job.next_run ? '下次 '+job.next_run : '仅手动';
      return `<div class="transfer-plan">
        <div class="transfer-head">
          <strong>${esc(job.name)}</strong><small>${esc(next)}</small>
          <button class="small primary" data-act="run-job" data-upload="1" data-id="${job.id}"
            title="立即执行整个 NAS 上传计划，处理所有设备的中转文件" ${busy?'disabled':''}>${busy?(job.running?activeLabel:'提交中'):'立即上传'}</button>
        </div>
        ${!rows.length && job.inbox?.unavailable ? '<p class="hint transfer-error">中转目录不可用，请检查挂载与权限。</p>' :
          rows.length ? `<div class="transfer-columns"><span>设备</span><span>设备 → ${esc(host)} · 最近推送</span><span>${esc(host)} 待上传</span><span>115 已备份</span></div>
          ${rows.map(d=>row(job,d)).join('')}` : '<p class="hint">暂无设备投递。</p>'}
        <div class="transfer-foot"><span>${esc(host)} → 115 · 上传计划内全部设备 · 云端按索引统计</span>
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
    const archive = j.kind === 'archive' || j.mode === 'archive';
    const detail = [
      src == null ? '本地待采集' : (archive ? '压缩前 tar ' : '本地扫描 ') + fmtBytes(src),
      dst == null ? '等待首次归档' : archive ? '最新归档 ' + fmtBytes(dst)
        : `云端 ${fmtBytes(dst)} · ${files.toLocaleString()} 个文件`,
      capacityDiff(src, dst, archive),
      archive ? `历史合计 ${fmtBytes(history_bytes)} · ${files} 份` : '',
      at_text ? '最近成功 ' + at_text : '',
    ].filter(Boolean).join('\n');
    return { name: j.name + (j.kind === 'mysql' ? ' · MySQL 数据目录' : '') + (archive ? ' · 归档' : ' · 镜像'), detail,
      weight: bySource ? src : dst || 0, basis: bySource ? '本地' : '云端' };
  });
  const summary = !count ? '未建目录任务' : !sources.length ? `${count} 个任务`
    : !complete ? `${sources.length}/${count} 项已采集`
    : capacityDiff(local, cloud, tasks.every(j => j.kind === 'archive' || j.mode === 'archive'));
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

function taskCount(jobs) {
  return S.devices.items.reduce((total,d)=>total+d.folders.length, jobs.length);
}

function dashboardWelcome() {
  const ready = S.dests.length > 0;
  return `<section class="welcome">
    <div class="welcome-copy">
      <div class="prompt">SETUP · 第 ${ready ? 2 : 1} 步，共 3 步</div>
      <h2>${ready ? '创建第一个备份任务' : '连接云端目的地'}</h2>
      <p>${ready ? '选择要备份的目录或数据库，设置运行时间。' : '使用 CloudDrive2 地址和凭据，指定云端备份目录。'}</p>
      <div class="welcome-actions">
        <button class="primary" data-act="begin-backup" data-view="${ready ? 'jobs' : 'dests'}">${navIcon('plus')}${ready ? '新建任务' : '配置目的地'}</button>
        <button data-act="tab" data-view="restore">${navIcon('restore')}从云端恢复</button>
      </div>
    </div>
  </section>
  <ol class="setup-stages">
    <li ${ready ? 'class="stage-done"' : 'aria-current="step"'}><b>${ready ? '✓' : '1'}</b><span>配置目的地<small>${ready ? '已保存 ' + S.dests.length + ' 个目的地' : '连接 CD2，选择备份根目录'}</small></span></li>
    <li ${ready ? 'aria-current="step"' : ''}><b>2</b><span>新建任务<small>备份本机文件、数据库或其他设备</small></span></li>
    <li><b>3</b><span>验证首次备份<small>运行任务，在运行记录中检查结果</small></span></li>
  </ol>`;
}

function healthSummary(jobs) {
  const days = S.overview.health_days || 7;
  const threshold = Date.now() / 1000 - days * 86400;
  const last = jobs.reduce((latest,j) => (j.last_success_at || 0) > (latest?.last_success_at || 0) ? j : latest,null);
  const failed = j => ['failed','partial'].includes(j.last_run?.status);
  const stale = j => j.enabled && (j.last_success_at || j.created_at) < threshold;
  const plans = jobs.filter(j => Array.isArray(j.devices));
  const partial = plans.some(j => !j.inbox || j.inbox.unavailable || j.inbox.incomplete);
  const pending = plans.flatMap(j => Object.values(j.inbox?.devices || {}));
  const count = pending.reduce((n,p) => n + p.files, 0);
  const bytes = pending.reduce((n,p) => n + p.bytes, 0);
  const waiting = !plans.length ? '暂无上传计划' : partial ? '部分目录待统计' : fmtBytes(bytes);
  const alerts = jobs.filter(j => failed(j) || stale(j));
  const enabled = jobs.filter(j => j.enabled);
  const unverified = enabled.filter(j => !j.last_success_at).length;
  const interrupted = enabled.filter(j => j.last_run?.status === 'cancelled').length;
  const problem = pending.some(p => p.failed || p.quarantined) || plans.some(j => j.inbox?.unavailable || j.inbox?.incomplete);
  const runningCount = jobs.filter(j => j.running).length;
  const status = runningCount ? ['run', `串行队列运行中 · ${runningCount} 个活动计划`]
    : alerts.length || problem ? ['warn','需要关注']
    : !enabled.length ? ['warn','全部任务已停用'] : unverified ? ['warn',`${unverified} 个任务尚未成功`]
    : interrupted ? ['warn',`${interrupted} 个任务上次已停止`] : ['ok','近期启用任务均有成功记录'];
  return {
    days, last, alerts, enabled, enabledCount: enabled.length, unverified,
    count, bytes, partial, waiting, failed, stale, runningCount, status,
    failures: jobs.filter(failed).length, outdated: jobs.filter(stale).length,
  };
}

// 只绘制传入的真实序列；序列全 0 时画水平基线，不编造上扬曲线。
function kpiSpark(values, label, tone = '') {
  const nums = (values || []).map(v => Number(v) || 0);
  const max = Math.max(0, ...nums);
  const W = 84, H = 26;
  let points;
  if (nums.length >= 2 && max > 0) {
    points = nums.map((v, i) => `${(i / (nums.length - 1) * (W - 4) + 2).toFixed(1)},${(H - 3 - (v / max) * (H - 7)).toFixed(1)}`);
  } else {
    points = [`2,${H - 4}`, `${W - 2},${H - 4}`];
  }
  return `<svg class="kpi-spark ${tone}" viewBox="0 0 ${W} ${H}" role="img" aria-label="${esc(label)}"><path d="M${points.join(' L')}"/></svg>`;
}

function dashboardHeader(jobs) {
  if (!jobs.length) {
    return `<div class="dash-head"><div class="dash-title-row">
      <div class="dash-eyebrow">OVERVIEW / INITIAL SETUP</div>
      <h1>仪表盘</h1>
      <p class="dash-summary">配置云端目的地与首个备份任务后，这里会汇总运行矩阵与容量概览。</p>
    </div></div>`;
  }
  const m = healthSummary(jobs);
  const trend = S.overview.trend || [];
  const deviceNames = new Set(jobs.filter(j => Array.isArray(j.devices)).flatMap(j => j.devices.map(d => d.name)));
  const summary = [
    deviceNames.size ? `${deviceNames.size} 个接入设备` : '',
    `${jobs.length} 个任务（启用 ${m.enabledCount} 个）`,
    `${S.overview.destinations ?? 0} 个目的地`,
  ].filter(Boolean).join(' · ');
  const lastText = m.last ? `${(m.last.last_success_text || fmtTime(m.last.last_success_at)).replace('T', ' ').slice(0,16)} · ${m.last.name}` : '暂无成功记录';
  const kpi = (label, tag, tagCls, value, unit, valCls, footHtml, href, sparkHtml = '') =>
    `<a class="kpi" href="#${href}"><div class="kpi-top"><span>${esc(label)}</span><span class="kpi-tag ${tagCls}">${esc(tag)}</span></div>
      <div class="kpi-val ${valCls}">${value}<small>${esc(unit)}</small></div>
      <div class="kpi-bottom"><span class="kpi-foot">${footHtml}</span>${sparkHtml}</div></a>`;
  return `<div class="dash-head">
    <div class="dash-title-row">
      <div class="dash-eyebrow">OVERVIEW / INBOUND PIPELINE / CD2 GATEWAY</div>
      <h1>仪表盘</h1>
      <p class="dash-summary">${esc(summary)}</p>
    </div>
    <div class="dash-head-side">
      <span class="dash-state ${m.status[0] === 'ok' ? 'ok' : m.status[0] === 'run' ? 'run' : 'warn'}">${esc(m.status[1])}</span>
      <span class="dash-last">最近成功 · ${esc(lastText)}</span>
    </div>
  </div>
  <div class="kpi-matrix" aria-label="备份关键指标矩阵">
    ${kpi('启用调度项', 'CRON', '', m.enabledCount, '个', '', `${esc(jobs.length)} 个任务 · ${esc(S.overview.destinations ?? 0)} 个目的地`, 'jobs',
      kpiSpark(trend.map(d => d.success), '近 7 天每日成功次数趋势'))}
    ${kpi('中转待上传', 'PENDING', m.count || m.partial ? 'warn' : '', m.partial ? (m.count ? '≥ ' + m.count : '—') : m.count, '个文件', m.count || m.partial ? 'warn' : '', esc(m.waiting), 'runs')}
    ${kpi(`${m.days} 天未成功`, 'STALE', m.outdated ? 'warn' : '', m.outdated, '个', m.outdated ? 'warn' : '', `仅统计已启用的任务 · ${m.unverified} 个未验证`, 'jobs')}
    ${kpi('最近失败', 'ERROR', m.failures ? 'bad' : '', m.failures, '次', m.failures ? 'bad' : '', '含部分失败 · 点击查看记录', 'runs',
      kpiSpark(trend.map(d => d.failed), '近 7 天每日失败次数趋势', m.failures ? 'bad' : ''))}
  </div>`;
}

function backupHealthAlerts(jobs) {
  const m = healthSummary(jobs);
  return `${!m.last && m.enabledCount && !m.alerts.length && !m.runningCount ? '<p class="hint">第 3 步 · 在下方运行备份任务，或等待定时执行，再到<a href="#runs">运行记录</a>核对结果。</p>' : ''}
  ${m.alerts.length ? `<div class="attention"><h2>异常任务</h2>
    ${m.alerts.map(j => {
      const why = [m.failed(j) ? (j.last_run.status === 'partial' ? '部分失败' : '失败') : '',
        m.stale(j) ? `超过 ${m.days} 天未成功` : ''].filter(Boolean);
      return `<div class="alert-line"><strong>${esc(j.name)}</strong><span>${esc(why.join(' · '))}${j.last_run?.error ? ' · ' + esc(truncateText(j.last_run.error,90)) : ''}</span>
        ${j.last_run ? `<button class="small" data-act="open-log" data-run="${j.last_run.id}">查看日志</button>` : '<a href="#jobs">查看任务</a>'}</div>`;
    }).join('')}</div>` : ''}`;
}

function backupTrend(days) {
  if (!days?.length) return '';
  const COLS = 4, ROWS = 8, CAP = COLS * ROWS;
  const total = key => days.reduce((n,d) => n + d[key], 0);
  return `<section class="backup-week">
    <div class="dashboard-heading"><h2>近 7 天备份趋势</h2><span>共上传 ${fmtBytes(total('uploaded_bytes'))}</span></div>
    <div class="trend-legend"><span>成功 ${total('success')} 次</span><span>失败或部分失败 ${total('failed')} 次</span></div>
    <ol class="trend-days">${days.map(d => {
      const count = d.success + d.failed;
      // 每天固定 4×8 点阵：默认一点一次，绿块在下、红块在上，超出容量时按比例缩放
      const badDots = count > CAP ? Math.round(d.failed * CAP / count) : d.failed;
      const okDots = count > CAP ? Math.min(CAP - badDots, Math.round(d.success * CAP / count)) : d.success;
      const grid = Array.from({length: ROWS}, () => Array(COLS).fill('off'));
      const okRows = Math.ceil(okDots / COLS), badRows = Math.ceil(badDots / COLS);
      const fillBlock = (cls, start, n) => {
        const full = Math.floor(n / COLS), rem = n % COLS;
        for (let r = 0; r < full; r++) grid[ROWS - 1 - (start + r)].fill(cls);
        if (rem) {
          const pad = Math.floor((COLS - rem) / 2);
          for (let col = pad; col < pad + rem; col++) grid[ROWS - 1 - (start + full)][col] = cls;
        }
      };
      if (okRows + badRows <= ROWS) {
        fillBlock('ok', 0, okDots);
        fillBlock('bad', okRows, badDots);
      } else {
        // 接近满格且两种颜色都有零头时共用交界行，避免超出点阵行数
        const lit = okDots + badDots;
        for (let row = 0; row < ROWS; row++) {
          const start = (ROWS - 1 - row) * COLS;
          const n = Math.max(0, Math.min(start + COLS - 1, lit - 1) - Math.max(0, start) + 1);
          const pad = Math.floor((COLS - n) / 2);
          for (let col = 0; col < n; col++) grid[row][pad + col] = start + col < okDots ? 'ok' : 'bad';
        }
      }
      const unit = count > CAP ? ` · 每点约 ${(count / CAP).toFixed(1)} 次` : '';
      const desc = `${d.date} · 成功 ${d.success} 次 · 失败或部分失败 ${d.failed} 次 · 上传 ${fmtBytes(d.uploaded_bytes)}${unit}`;
      const dots = grid.flat().map(cls => `<i class="${cls}"></i>`);
      return `<li aria-label="${esc(desc)}" title="${esc(desc)}">
        <small>${d.success} / ${d.failed}</small>
        <div class="day-dots" aria-hidden="true">${dots.join('')}</div>
        <time datetime="${esc(d.date)}">${esc(d.date.slice(5).replace('-','/'))}</time>
      </li>`;
    }).join('')}</ol>
  </section>`;
}

function formatRemaining(seconds) {
  if (!Number.isFinite(seconds)) return '估算中';
  if (seconds < 60) return `约 ${Math.ceil(seconds)} 秒`;
  const mins = Math.ceil(seconds / 60);
  return mins < 60 ? `约 ${mins} 分钟` : `约 ${Math.floor(mins / 60)} 小时 ${mins % 60} 分钟`;
}

function liveProgress(jobs) {
  const active = jobs.filter(j => j.running);
  if (!active.length) return '';
  return `<section class="live-progress"><h2>当前任务</h2>${active.map(j => {
    const p = j.progress || {};
    const actual = j.last_run?.status === 'running' && !j.drilling;
    const counted = p.total_files > 0 && Number.isFinite(p.processed_files);
    const pending = [p.pending_files == null ? '' : `${p.pending_files} 个文件`, p.pending_bytes == null ? '' : fmtBytes(p.pending_bytes)].filter(Boolean).join(' · ');
    return `<div class="live-line">
      <div class="inline"><strong>${esc(j.name)}</strong>${jobBadge(j)}
      ${j.drilling ? `<button class="small" data-qm-drill="${j.id}">查看演练</button>` : ''}
      ${actual ? `<button class="small" data-act="open-log" data-run="${j.last_run.id}">日志</button>` : ''}</div>
      ${actual ? `<div class="progress-data">
        <span>写入 CD2 <b>${p.speed_bps > 0 ? fmtBytes(p.speed_bps) + '/s' : '—'}</b></span>
        <span>预计剩余 <b>${formatRemaining(p.eta_seconds)}</b></span>
        <span>待处理 <b>${pending || '统计中'}</b></span>
      </div>${(p.streams || []).map(f => `<small class="mono">写入 CD2 · ${esc(f.name)} · ${fmtBytes(f.done)} / ${fmtBytes(f.size)}${f.speed ? ' · '+fmtBytes(f.speed)+'/s' : ''}</small>`).join('')}${counted ? `<progress aria-label="文件处理进度" max="${p.total_files}" value="${p.processed_files}"></progress><small>${p.processed_files} / ${p.total_files} 个文件</small>` : ''}` : ''}
    </div>`;
  }).join('')}</section>`;
}

function dashboardTasks(jobs) {
  const rows = jobs.map((j) => {
    const last = j.last_run;
    return `<tr>
      <td>${esc(j.name)}<div class="sortcell mono" title="${esc(j.remote_dir)}">${esc(Array.isArray(j.devices) ? 'NAS 上传' : ({mysql:'MySQL',archive:'目录归档',mirror:'目录镜像'})[j.kind])} · ${esc(j.remote_dir)}</div></td>
      <td>${jobBadge(j)}</td>
      <td data-label="最近成功" class="mono nowrap">${esc(j.last_success_text || fmtTime(j.last_success_at))}</td>
      <td data-label="上次上传" class="num">${last && last.stats ? `${esc(last.stats.uploaded || 0)} 个 / ${fmtBytes(last.stats.uploaded_bytes)}` : '—'}</td>
      <td data-label="下次运行">${esc(!j.enabled ? '已停用' : (j.next_run || (j.cron ? j.cron : '仅手动')))}</td>
      <td><div class="row-actions">
        ${j.drilling ? '' : j.running
          ? `<button class="small danger" data-act="stop-job" data-id="${j.id}" ${S.busy['stop-' + j.id] ? 'disabled' : ''}>停止</button>`
          : `<button class="small primary" data-act="run-job" data-id="${j.id}" ${S.busy['run-' + j.id] ? 'disabled' : ''}>立即运行</button>`}
        ${last ? `<button class="small" data-act="open-log" data-run="${last.id}">日志</button>` : ''}
      </div></td>
    </tr>`;
  }).join('');
  return `<section class="dashboard-jobs">
    <div class="dashboard-heading"><h2>备份任务</h2><a href="#jobs">管理任务 →</a></div>
    <div class="table-wrap"><table><thead><tr><th>任务</th><th>状态</th><th>最近成功</th><th>上次上传</th><th>下次</th><th>操作</th></tr></thead>
    <tbody>${rows}</tbody></table></div></section>`;
}

function dashboardParts() {
  const jobs = S.overview?.jobs || [];
  const heading = dashboardHeader(jobs);
  if (!jobs.length) return {heading, welcome: dashboardWelcome()};
  const local = jobs.some(j => j.local_backup);
  const mysql = jobs.some(j => j.kind === 'mysql' && (j.mode || 'dump') === 'dump');
  return {
    heading,
    health: backupHealthAlerts(jobs),
    progress: liveProgress(jobs),
    transfers: deviceTransfers(jobs),
    capacity: local || mysql ? `<section class="capacity-rows"><h2>容量分布</h2>
      ${local ? localCapacity(jobs) : ''}${mysql ? mysqlCapacity(jobs) : ''}</section>` : '',
    trend: backupTrend(S.overview.trend),
    tasks: dashboardTasks(jobs),
  };
}

function viewDashboard() {
  return Object.entries(dashboardParts()).map(([key,html]) => `<div data-dashboard="${key}">${html}</div>`).join('');
}
