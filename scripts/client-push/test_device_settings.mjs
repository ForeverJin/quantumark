// node --test scripts/client-push/test_device_settings.mjs，不连接运行中的服务。
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const script = readFileSync(new URL('../../src/web/ui/device-settings.js', import.meta.url), 'utf8');

function page(address = 'http://localhost:5173') {
  const elements = {
    'access-origin': {
      id: 'access-origin', value: '', dataset: { devicePath: '' },
      setAttribute() {}, removeAttribute() {}, focus() {},
    },
    'access-origin-hint': {}, 'access-url': {}, 'local-device-name': { value: '存储主机' },
  };
  const storage = new Map();
  const context = vm.createContext({
    URL, location: new URL(address), elements, toast() {},
    document: { getElementById: id => elements[id] },
    localStorage: { getItem: key => storage.get(key), setItem: (key, val) => storage.set(key, val) },
  });
  vm.runInContext(script, context);
  return context;
}

test('开发页默认直连后端，正式页面保留协议和端口', () => {
  for (const host of ['localhost', '127.0.0.1', '[::1]']) {
    const browser = page('http://' + host + ':5173');
    assert.equal(browser.devicePreferences().origin, 'http://' + host + ':8790');
  }
  assert.equal(page('https://nas.local:9443').devicePreferences().origin, 'https://nas.local:9443');
});

test('无效服务地址不进入换密钥确认', () => {
  const browser = page();
  for (const raw of ['http://127.0.0.1:5173', 'http://0.0.0.0', 'https://[::]',
    'http://user:pwd@nas', 'https://nas/api', 'https://nas?x', 'ftp://nas', 'http://nas:99999']) {
    browser.elements['access-origin'].value = raw;
    assert.equal(browser.confirmDeviceAddress('access-origin', '/api/v1', true), null);
    assert.equal(browser.elements['access-url'].value, '');
  }
});

test('下载预览、取消换密钥和跨设备地址保持一致', () => {
  const browser = page();
  let warning;
  browser.confirm = message => { warning = message; return false; };
  assert.equal(browser.confirmDeviceAddress('access-origin', '/api/device-sync/1', true), null);
  assert.match(warning, /仅限本机/);
  assert.match(warning, /旧密钥/);
  browser.elements['access-origin'].value = 'https://nas.local/';
  browser.saveDeviceSettings();
  assert.equal(browser.localDeviceName(), '存储主机');
  assert.equal(browser.devicePreferences().origin, 'https://nas.local');
  assert.equal(browser.elements['access-url'].value, 'https://nas.local/api/v1');
  browser.confirm = () => true;
  for (const path of ['/api/device-sync/1', '/api/inbound/2/receipts', '/api/v1']) {
    assert.equal(browser.confirmDeviceAddress('access-origin', path), 'https://nas.local' + path);
  }
});

test('受管设备密钥只提交选中的设备和权限，开启转存前可取消', async () => {
  const source = readFileSync(new URL('../../src/web/ui/app.js', import.meta.url), 'utf8');
  const browser = page('https://nas.local');
  const values = { name: '测试 Agent', mode: 'managed', 'cloud-dest': '', 'cloud-roots': '' };
  for (const [id, value] of Object.entries(values)) browser.elements['access-' + id] = { value };
  browser.elements['access-run'] = { checked: false };
  const selected = { device: ['2'], right: ['history', 'transfer'] };
  browser.document.querySelectorAll = selector =>
    selected[selector.includes('device') ? 'device' : 'right'].map(value => ({ value }));
  const submitted = [];
  browser.api = async (route, method, body) => { submitted.push(body); return { id: 9 }; };
  browser.crypto = { getRandomValues: n => n };
  browser.toast = (msg, error) => { if (error) assert.fail(msg); };
  browser.Blob = Blob;
  browser.setTimeout = () => {};
  browser.refreshAccessKeys = async () => {};
  let download;
  browser.document.createElement = () => ({click() { download = this.download; URL.revokeObjectURL(this.href); }});
  const create = vm.runInContext('({' + source.slice(source.indexOf("  async 'access-create'"),
    source.indexOf("  async 'access-revoke'")) + "})['access-create']", browser);
  browser.confirm = () => false;
  await create({});
  assert.equal(submitted.length, 0);
  browser.confirm = () => true;
  await create({});
  assert.equal(submitted.length, 1);
  assert.deepEqual(JSON.parse(JSON.stringify(submitted[0].grant)),
    { mode: 'managed', device_ids: [2], permissions: ['history', 'transfer'] });
  assert.equal(submitted[0].can_run, false);
  assert.equal(download, 'quantumark-9.qm-access.json');
  browser.elements['access-cloud-dest'].value = '3';
  browser.elements['access-cloud-roots'].value = '/盘/电影/\n/盘/照片';
  await create({});
  const cloud = {destination_id:3, roots:['/盘/电影','/盘/照片']};
  assert.deepEqual(JSON.parse(JSON.stringify(submitted[1].grant.cloud)), cloud);
  browser.elements['access-mode'].value = 'cloud';
  browser.elements['access-run'].checked = true;
  await create({});
  assert.deepEqual(JSON.parse(JSON.stringify(submitted[2].grant)),
    {mode:'managed', device_ids:[], permissions:[], cloud});
  assert.equal(submitted[2].can_run, false);
});
