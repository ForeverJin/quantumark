// 独立的只读预览窗口。所有文件名、任务名和错误文本均按纯文本显示。
(() => {
  const count = n => Number(n).toLocaleString('zh-CN');

  function row(title, group, warn = false) {
    const {esc, fmtBytes} = window.QM;
    if (!group) return '';
    const label = `<strong>${title}</strong> · ${count(group.count)} 个 · ${esc(fmtBytes(group.bytes))}`;
    const style = 'padding:10px 0;border-bottom:1px solid var(--border);'
      + (warn && group.count ? 'color:var(--warn);' : '');
    if (!group.sample?.length) return `<div style="${style}">${label}</div>`;
    return `<details style="${style}" ${warn ? 'open' : ''}>
      <summary style="cursor:pointer">${label}</summary>
      <div class="preview-list" style="color:var(--text);margin-top:8px;max-height:200px;overflow:auto">
        ${group.sample.map(file => `<div>${esc(file)}</div>`).join('')}
        ${group.count > group.sample.length ? `<small>仅展示前 ${group.sample.length} 项</small>` : ''}
      </div></details>`;
  }

  function summary(p) {
    const {esc, fmtBytes} = window.QM;
    if (p.static_only) {
      const versions = p.versions == null ? '每个非系统库生成 1 份' : `预计新增 ${count(p.versions)} 份`;
      return `<h3>${versions}${p.dump ? '导出文件' : '归档'}</h3>
        <p>zstd 压缩级别 ${esc(p.zstd)} · ${p.encrypted ? 'age 加密' : '未加密'} ·
          ${p.keep ? `${p.dump ? '每个库' : ''}保留最近 ${count(p.keep)} 份` : '保留全部版本'}</p>
        ${row('预计轮转删除', p.deleted, true)}
        <p class="hint">仅根据配置和历史记录估算。成功生成新版本后才轮转，本次不连库、不打包，无法预估新文件大小。</p>`;
    }
    return `<h3>预计上传 ${count(p.candidates)} 个文件 · ${esc(fmtBytes(p.upload_bytes))}</h3>
      <p class="hint">已扫描 ${count(p.scanned)} 个文件，排除 ${count(p.excluded)} 项，跳过 ${count(p.symlinks)} 个链接。展开各行可查看文件样例。</p>
      ${row('新增', p.added)}
      ${row('修改', p.modified)}
      ${row('预计从云端删除', p.deleted, true)}
      ${p.review?.count ? row('需确认的删除请求', p.review, true) : ''}
      ${p.cleanup?.count ? row('预计清理本地副本', p.cleanup, true) : ''}
      ${p.deferred?.count ? row('本轮暂缓', p.deferred) : ''}
      <p class="hint">未变化 ${count(p.unchanged)} 个 · ${esc(fmtBytes(p.unchanged_bytes))}。按本地索引、大小和修改时间估算，实际运行会重新扫描。</p>`;
  }

  document.addEventListener('click', async event => {
    const button = event.target.closest('[data-qm-preview]');
    if (!button || button.disabled) return;
    event.preventDefault();
    const id = button.dataset.qmPreview;
    const {api, esc, S} = window.QM;
    const dialog = document.createElement('dialog');
    dialog.className = 'panel';
    dialog.style.cssText = 'width:min(680px,94vw);max-height:86dvh;margin:auto;color:var(--text);overflow-wrap:anywhere';
    dialog.setAttribute('aria-labelledby', 'qm-preview-heading');
    dialog.innerHTML = `<div class="inline" style="justify-content:space-between">
      <h2 id="qm-preview-heading" style="margin:0">备份预览</h2>
      <button type="button" class="small" autofocus>关闭</button></div>
      <p class="hint">只读预览 · 不访问云端，不上传或删除文件。</p>
      <div aria-live="polite">正在核对任务配置和本地索引…</div>`;
    const content = dialog.querySelector('[aria-live]');
    const close = () => dialog.close();
    dialog.querySelector('button').addEventListener('click', close);
    window.addEventListener('hashchange', close);
    dialog.addEventListener('close', () => {
      window.removeEventListener('hashchange', close);
      dialog.remove();
    }, {once:true});
    document.body.append(dialog);
    dialog.showModal();
    button.disabled = true;
    try {
      const p = await api(`/jobs/${encodeURIComponent(id)}/dry-run`, 'POST');
      if (!dialog.open) return;
      content.innerHTML = `<div class="preview-list">
        <strong>${esc(p.name)}</strong> · ${esc(p.title)}
        <div class="sortcell">来源　${esc(p.source)}</div>
        <div class="sortcell">目标　${esc(p.destination)} · ${esc(p.remote_dir)}</div>
        </div>
        ${summary(p)}
        ${p.notes?.length ? `<div class="warnbox" style="margin-top:16px">${p.notes.map(note => `<div>${esc(note)}</div>`).join('')}</div>` : ''}`;
    } catch (e) {
      if (!S.csrf) close();
      else content.innerHTML = `<div class="errbox">${esc(e.message)}</div>`;
    } finally {
      button.disabled = false;
    }
  });
})();
