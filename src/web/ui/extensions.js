// 设置与恢复演练。私钥只在本次请求中使用，通知密钥只显示末四位。
(() => {
  'use strict';
  const panelError = (el, e) => {
    el.className = 'errbox';
    el.textContent = e.message === '请求失败：HTTP 404' ? '当前后端尚未更新，请使用配套版本。' : e.message;
  };
  async function showSessions(root) {
    const {api, esc, toast} = window.QM;
    const data = await api('/sessions');
    root.innerHTML = '<h2>登录设备</h2>' + data.items.map(item =>
      `<p class="inline"><strong>${esc(item.device)}</strong> ${item.current ? '<span class="badge ok">当前会话</span>' : ''}
      <span class="hint">最近活动 ${esc(item.last_seen)}</span></p>`).join('') +
      `<p class="hint">按浏览器会话显示，系统和浏览器名称仅供参考。修改密码会退出其他会话。</p>
       <button ${data.items.length < 2 ? 'disabled' : ''}>退出其他设备</button>`;
    root.querySelector('button').onclick = async e => {
      if (!confirm('退出其他浏览器中的全部登录会话？')) return;
      e.currentTarget.disabled = true;
      try {
        await api('/sessions', 'POST');
        toast('其他设备已退出');
        await showSessions(root);
      } catch (err) { toast(err.message, true); root.querySelector('button').disabled = false; }
    };
  }

  function showAlerts(root, data) {
    const {api, esc, toast} = window.QM;
    root.innerHTML = `<h2>备份健康与通知</h2>
      <div class="grid2">
        <div><label for="qm-days">未成功提醒阈值（天）</label><input id="qm-days" type="number" min="1" max="365" value="${Number(data.days)}"></div>
        <div><label for="qm-channel">通知渠道</label><select id="qm-channel">
          <option value="off">关闭通知</option><option value="wecom">企业微信群机器人</option>
          <option value="telegram">Telegram</option><option value="webhook">HTTPS Webhook</option>
        </select></div>
      </div>
      <p class="hint">阈值用于仪表盘提醒。启用通知后，备份失败、部分失败、风控冷却或演练失败时发送事件与编号，不发送文件路径、日志或密码。</p>
      <div id="qm-target"><label for="qm-endpoint"></label><input id="qm-endpoint" type="password" autocomplete="new-password">
      <div id="qm-telegram"><label for="qm-chat">Telegram 会话 ID</label><input id="qm-chat" autocomplete="off"></div>
      <p class="hint" id="qm-hint"></p></div>
      <div class="row-actions" style="margin-top:15px"><button class="primary">保存设置</button><button class="small">发送测试通知</button>
      <span class="hint">${esc(data.last || '')}</span></div>`;
    const get = id => root.querySelector('#qm-'+id);
    const channel = get('channel');
    const [save, test] = root.querySelectorAll('button');
    channel.value = data.kind || 'off';
    function update() {
      const kind = channel.value;
      const saved = kind !== 'off' && kind === data.kind;
      get('target').hidden = kind === 'off';
      get('telegram').hidden = kind !== 'telegram';
      root.querySelector('[for="qm-endpoint"]').textContent = kind === 'telegram' ? '机器人令牌' : 'Webhook 地址（HTTPS）';
      get('endpoint').placeholder = saved ? '已加密保存 ····' + data.suffix + '，留空不变' : '请填写完整凭据';
      get('hint').textContent = kind === 'webhook' ? '以 JSON 发送 text 字段。请先保存，再发送测试通知。' : '请先保存，再发送测试通知。';
      test.disabled = !saved || !!get('endpoint').value || !!get('chat').value;
    }
    channel.onchange = () => { get('endpoint').value=''; get('chat').value=''; update(); };
    get('endpoint').oninput = get('chat').oninput = update;
    update();
    save.onclick = async () => {
      if (!get('days').reportValidity()) return;
      if (channel.value==='off' && data.kind && !confirm('关闭通知并清除已保存的通知凭据？')) return;
      save.disabled = test.disabled = true;
      try {
        const result = await api('/alerts', 'PUT', {days:Number(get('days').value),kind:channel.value,
          endpoint:get('endpoint').value.trim(),chat:get('chat').value.trim()});
        showAlerts(root, result);
        toast('健康检查与通知设置已保存');
      } catch(e) { toast(e.message,true); save.disabled=false; update(); }
    };
    test.onclick = async () => {
      if (!confirm('向已保存的通知渠道发送一条 QuantumArk 测试消息？')) return;
      test.disabled=true;
      try { await api('/alerts/test','POST'); toast('测试通知已送达'); }
      catch(e) { toast(e.message,true); }
      finally { update(); }
    };
  }

  window.qmSettings = () => {
    const el = document.getElementById('qm-extensions');
    if (!el) return;
    if (window.QM.S.overview?.operations !== true) {
      el.innerHTML = '<p class="warnbox">当前后端版本尚不支持健康通知和登录设备管理，更新后端后可用。</p>';
      return;
    }
    el.innerHTML = '<section class="panel">正在读取健康设置…</section><section class="panel">正在读取登录设备…</section>';
    const [alerts,sessions] = el.children;
    window.QM.api('/alerts').then(data => showAlerts(alerts,data)).catch(e=>panelError(alerts,e));
    showSessions(sessions).catch(e=>panelError(sessions,e));
  };

  async function openDrill(id) {
    const {api,esc,fmtBytes} = window.QM;
    const path = '/jobs/'+id+'/drill';
    const box=document.createElement('dialog');
    box.className='panel';
    box.style.cssText='width:min(560px,94vw);margin:auto;color:var(--text);max-height:86vh;overflow:auto';
    box.setAttribute('aria-label','恢复演练');
    box.innerHTML='<div class="inline" style="justify-content:space-between"><h2>恢复演练</h2><button class="small">关闭</button></div><section>正在读取备份索引…</section><p role="status"></p>';
    const content=box.querySelector('section'), status=box.querySelector('[role=status]');
    let timer;
    box.querySelector('button').onclick=()=>box.close();
    const close = () => box.close();
    window.addEventListener('hashchange',close);
    box.onclose=()=>{ clearTimeout(timer); window.removeEventListener('hashchange',close); box.remove(); };
    document.body.append(box);
    box.showModal();
    async function refresh() {
      clearTimeout(timer);
      if (!box.open) return;
      const d=await api(path);
      if (!box.open) return;
      content.innerHTML=`<strong>${esc(d.name)}</strong>
        <p class="hint">从 CD2 回读索引中的文件。镜像轮换抽查一个文件并核对大小，归档校验最新包的解压和 tar 目录，数据库转储校验每个库最新包的解压。不会写入业务目录或执行 SQL。</p>
        <p>${d.count?'预计回读 '+d.count+' 个文件 · '+esc(fmtBytes(d.bytes)):'暂无可演练的备份，请先完成备份。'}</p>
        <p>${d.last?esc(d.last)+' · '+esc(d.result):'还没有演练记录'}</p>
        <p class="hint">${d.days ? '每 '+d.days+' 天 · '+(d.enabled?'下次 '+esc(d.next):'随任务暂停') : '未启用定期演练'}</p>
        ${d.drilling ? '<p class="badge run">排队或演练中</p> <button data-cmd="stop" class="danger">停止演练</button>' : d.active ? '备份任务执行中，请稍后再试。' : `
        ${d.encrypted?'<label for="qm-key">本次使用的 age 私钥（不保存）</label><input id="qm-key" autocomplete="off" type="password"><p class="hint">加密备份仅支持手动演练。</p>':''}
        <div class="row-actions" style="margin:14px 0"><button class="primary" data-cmd="start" ${d.count?'':'disabled'}>立即演练</button></div>
        <label for="qm-period">定期间隔（天，0 为关闭）</label>
        <div class="inline"><input id="qm-period" type="number" min="0" max="365" value="${d.days}" required>
        <button data-cmd="save">保存计划</button></div>`}`;
      if (d.drilling) timer=setTimeout(poll,3000);
    }
    async function poll() {
      if (!box.open) return;
      if (document.hidden) { timer=setTimeout(poll,3000); return; }
      try { await refresh(); }
      catch (e) {
        if (!window.QM.S.csrf) box.close();
        else { panelError(status,e); timer=setTimeout(poll,8000); }
      }
    }
    content.onclick=async e=>{
      const cmd=e.target.dataset.cmd;
      if (!cmd) return;
      const button=e.target;
      button.disabled=true;
      status.className='hint';
      status.textContent='';
      try {
        if (cmd==='save') {
          const field=box.querySelector('#qm-period');
          if (!field.reportValidity()) return;
          const days=Number(field.value);
          if (days && !confirm('按此间隔自动回读云端备份，将占用下载带宽和串行任务队列。确认启用？')) return;
          await api(path,'PUT',{days});
          status.textContent='演练计划已保存';
        } else if(cmd==='stop'){
          clearTimeout(timer);
          await api(path+'/stop','POST');
        } else {
          const input=box.querySelector('#qm-key');
          const identity=input?.value || '';
          if (input) input.value='';
          await api(path,'POST',{identity});
        }
        await refresh();
      } catch(err){panelError(status,err);}
      finally{ button.disabled=false; }
    };
    try{await refresh();}catch(e){panelError(content,e);}
  }
  document.addEventListener('click',e=>{
    const id=e.target.closest('[data-qm-drill]')?.dataset.qmDrill;
    if (id && /^\d+$/.test(id)) openDrill(id);
  });
})();
