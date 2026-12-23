#!/usr/bin/env python3
"""Minimal managed Python backend example for Vice Phone App (zero SHM / zero WS code!)."""
import json
import os
from http.server import BaseHTTPRequestHandler, HTTPServer

PORT = int(os.environ.get("LARP_BACKEND_PORT", "18080"))
ORIGIN = os.environ.get("LARP_WEBAPP_ORIGIN", f"http://127.0.0.1:{PORT}")
DATA_DIR = os.environ.get("LARP_PHONE_DATA_DIR", ".")

HTML = f"""<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=512, initial-scale=1.0">
<style>
  body {{ width: 512px; height: 1024px; margin: 0; overflow: hidden; background: #09131c; color: #e2e8f0;
          font-family: "Microsoft YaHei UI", sans-serif; padding: 32px 24px; box-sizing: border-box; }}
  h1 {{ color: #22d3ee; font-size: 26px; margin-bottom: 12px; }}
  .card {{ background: #112233; border: 2px solid #22d3ee; border-radius: 16px; padding: 18px; margin-bottom: 16px; font-size: 16px; }}
  .big {{ font-size: 46px; font-weight: 800; color: #38bdf8; margin: 14px 0; }}
</style>
</head>
<body>
  <h1>Python 托管后端示例</h1>
  <div class="card">
    <div>浏览器固定 Origin: <b id="org"></b></div>
    <div>后端实际随机端口: <b>{PORT}</b></div>
    <div>SecureContext: <b id="sec"></b></div>
  </div>
  <div class="card">
    <div>计数器 (后端 API + localStorage 跨重启持久):</div>
    <div class="big" id="cnt">0</div>
    <div>按 A +1 · 按 X 调用 /api/ping · 按 B 退出</div>
  </div>
<script>
  const app = window.larpPhoneApp;
  document.getElementById('org').textContent = location.origin;
  document.getElementById('sec').textContent = String(window.isSecureContext);
  let count = Number(localStorage.getItem('py_demo_cnt') || 0);
  const render = () => {{ document.getElementById('cnt').textContent = String(count); }};
  render();
  app?.onInput(async ({{ key, phase }}) => {{
    if (phase === 'release') return;
    if (key === 'confirm') {{
      count += 1;
      localStorage.setItem('py_demo_cnt', String(count));
      render();
      app.toast('计数: ' + count, 900);
    }} else if (key === 'fn1') {{
      const res = await fetch('/api/ping').then(r => r.json());
      app.toast('后端响应 port=' + res.port, 1200);
    }} else if (key === 'back') {{
      app.exit('user_back');
    }}
  }});
</script>
</body>
</html>
"""


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def do_GET(self):
        if self.path == "/health":
            body = b"ok"
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif self.path == "/api/ping":
            body = json.dumps({"ok": True, "port": PORT, "origin": ORIGIN, "data_dir": DATA_DIR}).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            body = HTML.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)


if __name__ == "__main__":
    HTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
