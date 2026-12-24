// 由开发服务器单独加载，正式页面不包含此脚本。
(() => {
  const changes = new EventSource('/__dev/events');
  let previous;
  let pending;
  changes.onmessage = event => {
    const next = JSON.parse(event.data);
    const last = previous;
    previous = next;
    if (!last) return;
    if (last.page !== next.page) {
      location.reload();
      return;
    }
    if (last.css === next.css) return;
    const current = document.querySelector('link[rel="stylesheet"][href^="/static/style.css"]');
    if (!current) return;
    // 新样式就绪后再移除旧样式，避免闪白和重建表单。
    pending?.remove();
    const link = current.cloneNode();
    pending = link;
    link.href = '/static/style.css?v=' + next.css;
    link.onload = () => {
      if (pending !== link) return;
      current.remove();
      pending = null;
    };
    link.onerror = () => link.remove();
    current.after(link);
  };
})();
