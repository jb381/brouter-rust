//! Self-contained interactive API explorer served at `GET /api/docs` with zero external CDN dependencies.

/// Offline-capable HTML OpenAPI explorer & interactive try-it runner for BRouter Rust.
pub const API_DOCS_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>BRouter Rust — Interactive API Docs</title>
<style>
  :root {
    --bg: #0f1419; --panel: #161d26; --panel-2: #1d2633; --border: #2a3647;
    --fg: #e6edf3; --muted: #8b9bb0; --accent: #3b82f6; --green: #22c55e;
    --amber: #f59e0b; --purple: #a855f7; --red: #ef4444; --radius: 8px;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0; font-family: system-ui, -apple-system, Segoe UI, Roboto, sans-serif;
    background: var(--bg); color: var(--fg); line-height: 1.5;
  }
  header {
    display: flex; align-items: center; justify-content: space-between; flex-wrap: wrap;
    gap: 12px; padding: 16px 24px; background: var(--panel); border-bottom: 1px solid var(--border);
  }
  header h1 { margin: 0; font-size: 1.25rem; }
  .links { display: flex; gap: 10px; flex-wrap: wrap; }
  .links a {
    color: var(--fg); text-decoration: none; font-size: 0.875rem;
    padding: 6px 12px; border: 1px solid var(--border); border-radius: var(--radius);
    background: var(--panel-2);
  }
  .links a:hover { border-color: var(--accent); }
  main { max-width: 1120px; margin: 0 auto; padding: 24px; display: grid; gap: 20px; }
  .card {
    background: var(--panel); border: 1px solid var(--border); border-radius: var(--radius);
    padding: 18px 20px;
  }
  .card h2 { margin: 0 0 8px; font-size: 1.05rem; }
  .muted { color: var(--muted); font-size: 0.9rem; }
  .endpoint {
    border: 1px solid var(--border); border-radius: var(--radius); background: var(--panel-2);
    margin-bottom: 12px; overflow: hidden;
  }
  .endpoint-head {
    display: flex; align-items: center; gap: 10px; padding: 10px 14px; cursor: pointer;
    user-select: none;
  }
  .badge {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 0.75rem;
    font-weight: 700; padding: 3px 8px; border-radius: 4px; text-transform: uppercase;
  }
  .GET { background: #163a28; color: var(--green); }
  .POST { background: #1c2f4d; color: var(--accent); }
  .PUT { background: #3f2d14; color: var(--amber); }
  .MCP { background: #331c4a; color: var(--purple); }
  .path { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-weight: 600; }
  .summary { color: var(--muted); font-size: 0.875rem; margin-left: auto; }
  .endpoint-body { padding: 12px 14px; border-top: 1px solid var(--border); display: none; }
  .endpoint.open .endpoint-body { display: block; }
  label { display: block; font-size: 0.82rem; color: var(--muted); margin: 8px 0 4px; }
  input, textarea, select {
    width: 100%; background: var(--bg); color: var(--fg); border: 1px solid var(--border);
    border-radius: 6px; padding: 8px 10px; font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 0.85rem;
  }
  button {
    margin-top: 10px; background: var(--accent); color: #fff; border: 0;
    border-radius: 6px; padding: 8px 16px; font-weight: 600; cursor: pointer;
  }
  button:hover { filter: brightness(1.1); }
  pre {
    margin: 10px 0 0; padding: 12px; background: var(--bg); border: 1px solid var(--border);
    border-radius: 6px; overflow: auto; max-height: 360px; font-size: 0.8rem;
  }
  .status-ok { color: var(--green); font-weight: 600; }
  .status-err { color: var(--red); font-weight: 600; }
  .session-bar {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 0.8rem;
    color: var(--muted); margin-bottom: 10px;
  }
</style>
</head>
<body>
<header>
  <div>
    <h1>BRouter Rust — API Explorer</h1>
    <div class="muted">Offline-capable OpenAPI 3.1 + Streamable HTTP MCP reference</div>
  </div>
  <nav class="links">
    <a href="/">Web UI</a>
    <a href="/api/openapi.yaml" target="_blank">OpenAPI 3.1 YAML</a>
    <a href="/api/profiles" target="_blank">Profiles JSON</a>
    <a href="/api/segments" target="_blank">Segments JSON</a>
  </nav>
</header>
<main>
  <section class="card">
    <h2>Interactive Endpoints</h2>
    <p class="muted">Click any endpoint below to test it live against this same-origin server. MCP requests automatically negotiate and track <code>Mcp-Session-Id</code>.</p>
    <div style="display:flex;gap:12px;align-items:center;flex-wrap:wrap;margin-bottom:10px;">
      <div class="session-bar" id="mcp-session-bar" style="margin-bottom:0;">Active MCP Session: none (send MCP initialize first)</div>
      <input type="password" id="mcp-bearer-token" placeholder="Optional /mcp Bearer token (in-memory only)" style="max-width:300px;margin-left:auto;" />
    </div>
    <div id="endpoints"></div>
  </section>

  <section class="card">
    <h2>Raw OpenAPI 3.1 Specification (<code>/api/openapi.yaml</code>)</h2>
    <pre id="spec-yaml">Loading /api/openapi.yaml...</pre>
  </section>
</main>
<script>
let mcpSessionId = null;

function updateSessionBar() {
  const bar = document.getElementById("mcp-session-bar");
  bar.textContent = mcpSessionId
    ? "Active MCP Session: " + mcpSessionId + " (initialized)"
    : "Active MCP Session: none (send MCP initialize first)";
}

function renderOutput(outEl, ok, metaText, bodyText) {
  outEl.textContent = "";
  const statusSpan = document.createElement("span");
  statusSpan.className = ok ? "status-ok" : "status-err";
  statusSpan.textContent = metaText;
  outEl.appendChild(statusSpan);
  outEl.appendChild(document.createTextNode("\n\n" + bodyText));
}

const ENDPOINTS = [
  {
    method: "GET", path: "/brouter", summary: "Compute route, roundtrip, elevation, or way info",
    defaultQuery: "lonlats=8.6821,50.1109|8.6980,50.1160&profile=trekking&alternativeidx=0&format=geojson&timode=3"
  },
  {
    method: "POST", path: "/brouter", summary: "Compute route via form-urlencoded body",
    contentType: "application/x-www-form-urlencoded",
    defaultBody: "lonlats=8.6821,50.1109|8.6980,50.1160&profile=trekking&format=geojson&profile:avoid_unsafe=1"
  },
  { method: "GET", path: "/api/profiles", summary: "List installed .brf profiles and tunable %param% metadata" },
  { method: "GET", path: "/api/profiles/trekking", summary: "Fetch raw .brf source for a named profile" },
  { method: "GET", path: "/api/segments", summary: "List installed 5x5 degree .rd5 segment bounds" },
  {
    method: "POST", path: "/brouter/profile", summary: "Compile & upload a custom .brf profile",
    contentType: "text/plain",
    defaultBody: "---context:global\nassign validForBikes 1\n---context:way\nassign costfactor 1.0\n---context:node\nassign initialcost 0\n"
  },
  { method: "GET", path: "/api/openapi.yaml", summary: "Download OpenAPI 3.1 specification" },
  {
    method: "POST", badge: "MCP", path: "/mcp", isMcpInit: true,
    summary: "Streamable HTTP MCP: initialize session & send notifications/initialized",
    contentType: "application/json",
    accept: "application/json, text/event-stream",
    defaultBody: JSON.stringify({
      jsonrpc: "2.0", id: 1, method: "initialize",
      params: {
        protocolVersion: "2025-03-26",
        capabilities: {},
        clientInfo: { name: "brouter-api-docs", version: "1.0" }
      }
    }, null, 2)
  },
  {
    method: "POST", badge: "MCP", path: "/mcp", usesMcpSession: true,
    summary: "Streamable HTTP MCP: list tools (uses active session)",
    contentType: "application/json",
    accept: "application/json, text/event-stream",
    defaultBody: JSON.stringify({
      jsonrpc: "2.0", id: 2, method: "tools/list", params: {}
    }, null, 2)
  }
];

const root = document.getElementById("endpoints");
ENDPOINTS.forEach((ep, idx) => {
  const wrap = document.createElement("div");
  wrap.className = "endpoint" + (idx === 0 ? " open" : "");
  const badge = ep.badge || ep.method;

  const head = document.createElement("div");
  head.className = "endpoint-head";
  const badgeEl = document.createElement("span");
  badgeEl.className = "badge " + badge;
  badgeEl.textContent = badge;
  const pathEl = document.createElement("span");
  pathEl.className = "path";
  pathEl.textContent = ep.path;
  const sumEl = document.createElement("span");
  sumEl.className = "summary";
  sumEl.textContent = ep.summary;
  head.append(badgeEl, pathEl, sumEl);

  const body = document.createElement("div");
  body.className = "endpoint-body";
  const urlLabel = document.createElement("label");
  urlLabel.textContent = "Same-Origin Request Path";
  const urlInput = document.createElement("input");
  urlInput.className = "ep-url";
  urlInput.value = ep.path + (ep.defaultQuery ? "?" + ep.defaultQuery : "");
  body.append(urlLabel, urlInput);

  let bodyInput = null;
  if (ep.defaultBody !== undefined) {
    const bodyLabel = document.createElement("label");
    bodyLabel.textContent = "Request Body (" + (ep.contentType || "text/plain") + ")";
    bodyInput = document.createElement("textarea");
    bodyInput.className = "ep-body";
    bodyInput.rows = 5;
    bodyInput.value = ep.defaultBody;
    body.append(bodyLabel, bodyInput);
  }

  const runBtn = document.createElement("button");
  runBtn.type = "button";
  runBtn.className = "ep-run";
  runBtn.textContent = "Send " + ep.method;
  const out = document.createElement("pre");
  out.className = "ep-out";
  out.textContent = 'Click "Send ' + ep.method + '" to execute.';
  body.append(runBtn, out);
  wrap.append(head, body);

  head.addEventListener("click", () => wrap.classList.toggle("open"));
  runBtn.addEventListener("click", async () => {
    const url = urlInput.value.trim();
    if (!url.startsWith("/") || url.startsWith("//")) {
      renderOutput(out, false, "Blocked", "Only same-origin relative paths starting with '/' are allowed.");
      return;
    }
    out.textContent = "Running...";
    const headers = {};
    if (ep.contentType) headers["Content-Type"] = ep.contentType;
    if (ep.accept) headers["Accept"] = ep.accept;
    const tokenEl = document.getElementById("mcp-bearer-token");
    const bearerToken = tokenEl ? tokenEl.value.trim() : "";
    if (ep.path === "/mcp" && bearerToken) {
      headers["Authorization"] = "Bearer " + bearerToken;
    }
    if (ep.usesMcpSession && mcpSessionId) {
      headers["Mcp-Session-Id"] = mcpSessionId;
    }
    const opts = { method: ep.method, headers };
    if (bodyInput !== null) {
      opts.body = bodyInput.value;
    }
    try {
      const t0 = performance.now();
      const resp = await fetch(url, opts);
      const ms = Math.round(performance.now() - t0);
      const text = await resp.text();
      const preview = text.length > 16000 ? text.slice(0, 16000) + "\n... [truncated]" : text;
      const session = resp.headers.get("mcp-session-id");
      let meta = "HTTP " + resp.status + " (" + ms + " ms)";
      if (ep.isMcpInit && resp.ok && session) {
        mcpSessionId = session;
        updateSessionBar();
        meta += " | Mcp-Session-Id: " + session;
        const notifyHeaders = {
          "Content-Type": "application/json",
          "Accept": "application/json, text/event-stream",
          "Mcp-Session-Id": session
        };
        if (bearerToken) {
          notifyHeaders["Authorization"] = "Bearer " + bearerToken;
        }
        await fetch("/mcp", {
          method: "POST",
          headers: notifyHeaders,
          body: JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" })
        });
        meta += " | notifications/initialized sent";
      } else if (session) {
        meta += " | Mcp-Session-Id: " + session;
      }
      renderOutput(out, resp.ok, meta, preview);
    } catch (err) {
      renderOutput(out, false, "Request failed", String(err));
    }
  });
  root.appendChild(wrap);
});

fetch("/api/openapi.yaml")
  .then(r => r.text())
  .then(t => { document.getElementById("spec-yaml").textContent = t; })
  .catch(e => { document.getElementById("spec-yaml").textContent = "Failed to load spec: " + e; });
</script>
</body>
</html>
"##;
