'use strict';

// 只影响当前浏览器的显示和下载文件，不改变管理会话、任务或云端路径。
const devicePreferenceKey = 'quantumark.deviceSettings';

function loopbackHost(host) {
  return /^(?:127\.|\[::ffff:7f[0-9a-f]{2}:)/i.test(host)
    || host === '[::1]' || /(?:^|\.)localhost\.?$/i.test(host);
}

function defaultDeviceOrigin() {
  // 热更新服务随时可能退出，下载文件直接指向正式服务。
  if (loopbackHost(location.hostname) && location.port === '5173') {
    return 'http://' + location.hostname + ':8790';
  }
  return location.origin;
}

function parseDeviceOrigin(raw) {
  const text = raw.trim() || defaultDeviceOrigin();
  if (!/^https?:\/\/[^\s\\/?#@]+\/?$/i.test(text)) {
    throw new Error('只填写 http:// 或 https:// 开头的服务地址和端口，不要包含账号、路径或参数。');
  }
  let url;
  try { url = new URL(text); }
  catch { throw new Error('请检查服务地址、主机名和端口。'); }
  if (url.hostname === '0.0.0.0' || url.hostname === '[::]' || url.port === '0') {
    throw new Error('请填写设备可访问的主机名或 IP 和有效端口。');
  }
  if (loopbackHost(url.hostname) && url.port === '5173') {
    throw new Error('5173 是本机开发端口。请填写正式服务地址，或留空使用 8790。');
  }
  return url;
}

function devicePreferences() {
  try {
    const saved = JSON.parse(localStorage.getItem(devicePreferenceKey));
    if (saved) return { name: saved.name, origin: parseDeviceOrigin(saved.origin).origin };
  } catch { /* 本地存储不可用或旧数据失效，使用默认值。 */ }
  return { name: 'fnOS', origin: defaultDeviceOrigin() };
}

function localDeviceName() {
  return devicePreferences().name || 'fnOS';
}

function deviceAddressHint(url, path) {
  const where = loopbackHost(url.hostname)
    ? '此地址仅限本机。其他电脑请填写它们能访问的 NAS 地址，并确认服务已对局域网开放。'
    : '请确认设备可访问这个地址，建议使用 HTTPS。';
  return (path ? '将写入 ' + url.origin + path + '。' : '') + where;
}

function deviceAddressField(id, path = '') {
  const origin = devicePreferences().origin;
  return `<div>
    <label for="${id}">QuantumArk 服务地址</label>
    <input type="url" id="${id}" value="${esc(origin)}" placeholder="${esc(defaultDeviceOrigin())}"
      data-device-path="${esc(path)}" aria-describedby="${id}-hint" autocomplete="off" spellcheck="false">
    <p id="${id}-hint" class="hint" style="overflow-wrap:anywhere" aria-live="polite">${esc(deviceAddressHint(new URL(origin), path))}</p>
  </div>`;
}

function updateDeviceAddress(input) {
  const hint = document.getElementById(input.id + '-hint');
  const apiUrl = input.id === 'access-origin' && document.getElementById('access-url');
  try {
    const url = parseDeviceOrigin(input.value);
    hint.textContent = deviceAddressHint(url, input.dataset.devicePath);
    input.removeAttribute('aria-invalid');
    if (apiUrl) apiUrl.value = url.origin + '/api/v1';
    return url;
  } catch (error) {
    hint.textContent = error.message;
    input.setAttribute('aria-invalid', 'true');
    if (apiUrl) apiUrl.value = '';
    return null;
  }
}

// 必须在生成密钥、提交安装或撤销旧凭据之前确认客户端会连接的地址。
function confirmDeviceAddress(id, path, replace = false) {
  const input = document.getElementById(id);
  const url = updateDeviceAddress(input);
  if (!url) { input.focus(); return null; }
  const lines = ['下载的配置将连接 ' + url.origin + path];
  if (loopbackHost(url.hostname)) lines.push('仅限本机使用。若要在另一台电脑上安装，请取消并填写 NAS 的局域网地址。');
  if (url.protocol === 'http:' || location.protocol === 'http:') lines.push('HTTP 会明文传输密钥，请仅在可信网络中继续。');
  if (replace) lines.push('继续后旧密钥立即失效。');
  return confirm(lines.join('\n\n') + '\n\n确认地址并继续下载？') ? url.origin + path : null;
}

function deviceSettingsPanel() {
  return `<div class="panel">
    <h2>本机与设备接入</h2>
    <p class="hint">仅保存在当前浏览器。本机名称只用于显示，云端目录保持不变。服务地址用于新下载的设备脚本、回执和开放 API 配置。</p>
    <div class="grid2">
      ${field('本机显示名称', 'local-device-name', localDeviceName(), 'fnOS')}
      ${deviceAddressField('access-origin')}
    </div>
    <button data-act="save-device-settings">保存本机设置</button>
  </div>`;
}

function saveDeviceSettings() {
  const nameInput = document.getElementById('local-device-name');
  const name = nameInput.value.trim() || 'fnOS';
  if ([...name].length > 32 || /[\u0000-\u001f\u007f]/.test(name)) {
    nameInput.focus();
    return toast('本机显示名称最多 32 个字符，不能包含控制字符', true);
  }
  const input = document.getElementById('access-origin');
  const url = updateDeviceAddress(input);
  if (!url) return input.focus();
  try {
    localStorage.setItem(devicePreferenceKey, JSON.stringify({ name, origin: url.origin }));
    nameInput.value = name;
    input.value = url.origin;
    toast('本机设置已保存');
  } catch { toast('浏览器不允许保存本机设置，请检查存储权限', true); }
}
