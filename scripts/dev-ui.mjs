/** 仅用于本机开发。固定上游，静态文件白名单，避免暴露项目目录。 */
import http from 'node:http';
import { watchFile } from 'node:fs';
import { readFile } from 'node:fs/promises';

const port = 5173;
const backend = 'http://127.0.0.1:8790';
const ui = new URL('../src/web/ui/', import.meta.url);
const assets = new Map([
  ['/static/dashboard.js', [new URL('dashboard.js', ui), 'text/javascript']],
  ['/static/polling.js', [new URL('polling.js', ui), 'text/javascript']],
  ['/static/device-settings.js', [new URL('device-settings.js', ui), 'text/javascript']],
  ['/static/extensions.js', [new URL('extensions.js', ui), 'text/javascript']],
  ['/static/preview.js', [new URL('preview.js', ui), 'text/javascript']],
  ['/', [new URL('index.html', ui), 'text/html']],
  ['/static/style.css', [new URL('style.css', ui), 'text/css']],
  ['/static/app.js', [new URL('app.js', ui), 'text/javascript']],
  ['/__dev/client.js', [new URL('./ui-reload.js', import.meta.url), 'text/javascript']],
]);

// 轮询这几个文件，兼容编辑器先写临时文件再重命名的保存方式。
const clients = new Set();
const version = { page: Date.now(), css: 0 };
function notify(res) {
  res.write('data: ' + JSON.stringify(version) + '\n\n');
}
for (const [path, [file]] of assets) {
  watchFile(file, { interval: 250 }, stat => {
    if (!stat.isFile()) return;
    version[path.endsWith('.css') ? 'css' : 'page']++;
    clients.forEach(notify);
  });
}

function proxy(req, res) {
  const headers = { ...req.headers, host: '127.0.0.1:8790' };
  delete headers.connection;
  const upstream = http.request(backend + req.url, { method: req.method, headers }, response => {
    res.writeHead(response.statusCode, response.headers);
    response.on('error', () => res.destroy());
    response.pipe(res);
  });
  upstream.on('error', () => {
    if (res.headersSent) return res.destroy();
    res.writeHead(502, { 'Content-Type': 'text/plain; charset=utf-8' });
    res.end('无法连接 QuantumArk，请检查 8790 端口。');
  });
  res.on('close', () => upstream.destroy());
  req.pipe(upstream);
}

const server = http.createServer(async (req, res) => {
  const { host, origin } = req.headers;
  if (!['localhost:5173', '127.0.0.1:5173'].includes(host) ||
      (origin && origin !== 'http://' + host)) {
    return res.writeHead(403).end();
  }
  const path = req.url.split('?')[0];
  if (path.startsWith('/api/') || path === '/health') return proxy(req, res);
  if (!['GET', 'HEAD'].includes(req.method)) return res.writeHead(405).end();
  res.setHeader('Cache-Control', 'no-store');
  res.setHeader('X-Content-Type-Options', 'nosniff');
  if (path === '/__dev/events') {
    res.writeHead(200, { 'Content-Type': 'text/event-stream' });
    clients.add(res);
    res.on('close', () => clients.delete(res));
    notify(res);
    return;
  }
  const asset = assets.get(path);
  if (!asset) return res.writeHead(404).end();
  try {
    let content = await readFile(asset[0], 'utf8');
    if (path === '/') {
      // 使用运行中服务的安全策略，开发脚本仍从同源加载。
      const response = await fetch(backend, { method: 'HEAD', signal: AbortSignal.timeout(4000) });
      if (!response.ok) throw new Error('后端不可用');
      for (const name of ['content-security-policy', 'x-frame-options', 'permissions-policy', 'referrer-policy']) {
        if (response.headers.has(name)) res.setHeader(name, response.headers.get(name));
      }
      content = content.replace(/<\/body>/i, '<script src="/__dev/client.js"></script></body>');
    }
    res.writeHead(200, { 'Content-Type': asset[1] + '; charset=utf-8' });
    res.end(content);
  } catch {
    res.writeHead(503, { 'Content-Type': 'text/plain; charset=utf-8' });
    res.end('无法加载开发页面，请检查本地前端文件和 8790 服务。');
  }
});
server.listen(port, '127.0.0.1', () => console.log('开发页面 http://localhost:5173/'));
