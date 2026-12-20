//! Self-contained interactive API explorer served at `GET /api/docs` with zero external CDN dependencies.

/// Offline-capable HTML OpenAPI explorer & interactive try-it runner for BRouter Rust.
pub const API_DOCS_HTML: &str = concat!(
    r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>BRouter.rs · BRouter Rust API explorer</title>
<style>
  :root {
    --bg: #f5f7fb; --panel: #fff; --border: #dfe5ef;
    --fg: #16213a; --muted: #596781; --accent: #315bee;
    --green: #06755c; --red: #c33244;
    --mono: ui-monospace, SFMono-Regular, Menlo, monospace;
  }
  * { box-sizing: border-box; }
  body { margin: 0; font: 14px/1.5 system-ui, sans-serif; background: var(--bg); color: var(--fg); }
  header, nav, .brand, .session, .endpoint-head { display: flex; align-items: center; gap: 12px; }
  header {
    justify-content: space-between; flex-wrap: wrap; padding: 16px 26px;
    background: var(--panel); border-bottom: 1px solid var(--border);
  }
  .brand svg { width: 186px; height: auto; }
  nav { flex-wrap: wrap; gap: 8px; }
  nav a, .ep-run {
    text-decoration: none; font: 600 13px/1.5 system-ui, sans-serif; color: var(--fg);
    padding: 8px 13px; border: 1px solid var(--border); border-radius: 9px;
  }
  nav a:hover, .endpoint-head:hover { background: var(--bg); }
  main { max-width: 1096px; padding: 36px 24px; margin: auto; }
  h1, h2 { margin: 0; letter-spacing: -.04em; }
  h1 { font-size: 30px; }
  h2 { font-size: 20px; margin: 30px 0 12px; }
  p { color: var(--muted); margin: 4px 0 22px; }
  .session {
    padding: 12px 16px; background: #e8efff; border-radius: 12px; flex-wrap: wrap;
    justify-content: space-between; font-size: 13px; color: #284377; overflow-wrap: anywhere;
  }
  .session input { width: min(100%, 300px); border-color: #c9d6f6; }
  .endpoint {
    background: var(--panel); border: 1px solid var(--border); border-radius: 12px;
    margin-bottom: 10px; overflow: hidden;
  }
  .endpoint.open { border-color: #bcccfb; box-shadow: 0 3px 12px #20376608; }
  button { font: inherit; color: inherit; border: none; cursor: pointer; }
  .endpoint-head {
    text-align: left; width: 100%; padding: 15px 18px; background: var(--panel);
  }
  .endpoint-head:focus-visible { outline: 2px solid var(--accent); outline-offset: -3px; }
  .endpoint-head::after {
    content: ""; flex: none; width: 7px; height: 7px; border: solid var(--muted);
    border-width: 0 2px 2px 0; transform: rotate(45deg); margin: 0 4px 3px 10px;
  }
  .open .endpoint-head::after { transform: rotate(225deg); margin-bottom: -4px; }
  .badge { font: 700 12px/1.6 var(--mono); min-width: 56px; padding: 3px 8px; border-radius: 6px; text-align: center; }
  .GET { background: #e1f7ee; color: var(--green); }
  .POST, .PUT { background: #edf2ff; color: #244dc9; }
  .MCP { background: #f2ecff; color: #7238ad; }
  .path { font: 600 14px var(--mono); overflow-wrap: anywhere; }
  .summary { color: var(--muted); font-size: 13px; margin-left: auto; }
  .endpoint-body { padding: 18px; border-top: 1px solid var(--border); display: none; }
  .endpoint.open .endpoint-body { display: block; }
  label { display: block; font-size: 13px; font-weight: 600; margin-bottom: 6px; }
  input, textarea {
    width: 100%; color: var(--fg); border: 1px solid var(--border); border-radius: 8px;
    padding: 10px; font: 13px/1.5 var(--mono);
  }
  .ep-url, .ep-body { display: block; background: var(--bg); margin-bottom: 14px; }
  .ep-run { background: var(--accent); color: white; border: none; }
  .ep-run:hover { background: #2146cc; }
  pre {
    margin: 14px 0 0; padding: 16px; background: #16213a; color: #e7eefb;
    border-radius: 10px; overflow: auto; max-height: 360px; font: 13px/1.65 var(--mono);
  }
  .status-ok { color: #66e4ba; }
  .status-err { color: #ff9a94; }
  @media (max-width: 760px) {
    header, main { padding: 16px; }
    nav a { font-size: 12px; padding: 6px 9px; }
    .endpoint-head { display: grid; grid-template-columns: auto 1fr auto; gap: 8px; padding: 12px; }
    .endpoint-head::after { grid-area: 1 / 3; }
    .summary { grid-column: 1 / -1; margin: 0; }
    .endpoint-body { padding: 12px; }
  }
</style>
</head>
<body>
<header>
  <div class="brand" role="img" aria-label="BRouter.rs">"##,
    include_str!("../../brouter-ui/assets/brouter-rs.svg"),
    r##"</div>
  <nav>
    <a href="/">Route planner</a>
    <a href="/api/openapi.yaml" target="_blank">OpenAPI 3.1 YAML</a>
    <a href="/api/profiles" target="_blank">Profiles JSON</a>
    <a href="/api/segments" target="_blank">Segments JSON</a>
  </nav>
</header>
<main>
  <h1>API explorer</h1>
  <p>Choose an endpoint to send a request to this server. Initialize an MCP session before listing tools.</p>
  <div class="session">
    <div id="mcp-session-bar" role="status">No active MCP session</div>
    <input type="password" id="mcp-bearer-token" aria-label="Optional MCP bearer token" placeholder="MCP bearer token (optional)" />
  </div>
  <section>
    <h2>Endpoints</h2>
    <div id="endpoints"></div>
  </section>
  <section>
    <h2>OpenAPI 3.1 specification</h2>
    <pre id="spec-yaml">Loading /api/openapi.yaml…</pre>
  </section>
</main>
<script>
const icon = `"##,
    include_str!("../../brouter-ui/assets/favicon.svg"),
    r##"`;
const favicon = document.createElement("link");
favicon.rel = "icon";
favicon.href = "data:image/svg+xml," + encodeURIComponent(icon);
document.head.appendChild(favicon);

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
  {
    method: "PUT", path: "/brouter", summary: "Compute route via form-urlencoded body (PUT alias)",
    contentType: "application/x-www-form-urlencoded",
    defaultBody: "lonlats=8.6821,50.1109|8.6980,50.1160&profile=trekking&format=geojson"
  },
  { method: "GET", path: "/api/profiles", summary: "List installed .brf profiles and tunable %param% metadata" },
  { method: "GET", path: "/api/profiles/trekking", summary: "Fetch raw .brf source for a named profile" },
  { method: "GET", path: "/api/segments", summary: "List installed 5x5 degree .rd5 segment bounds" },
  {
    method: "POST", path: "/brouter/profile", summary: "Compile & upload a custom .brf profile",
    contentType: "text/plain",
    defaultBody: "---context:global\nassign validForBikes 1\n---context:way\nassign costfactor 1.0\n---context:node\nassign initialcost 0\n"
  },
  {
    method: "POST", path: "/brouter/profile/my_custom", summary: "Create or replace a named custom .brf profile",
    contentType: "text/plain",
    defaultBody: "---context:global\nassign validForBikes 1\n---context:way\nassign costfactor 1.0\n---context:node\nassign initialcost 0\n"
  },
  { method: "GET", path: "/api/version", summary: "Server build version, commit SHA, and release tag" },
  { method: "GET", path: "/api/openapi.yaml", summary: "Download OpenAPI 3.1 specification" },
  { method: "GET", path: "/robots.txt", summary: "Crawler disallow policy" },
  {
    method: "POST", badge: "MCP", path: "/mcp", isMcpInit: true,
    summary: "Streamable HTTP MCP: initialize session (optional in --mcp-stateless mode)",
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
    summary: "Streamable HTTP MCP: list tools (uses active session unless --mcp-stateless)",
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

  const head = document.createElement("button");
  head.type = "button";
  head.setAttribute("aria-expanded", String(idx === 0));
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
  urlLabel.textContent = "Request path";
  urlLabel.htmlFor = "path-" + idx;
  const urlInput = document.createElement("input");
  urlInput.className = "ep-url";
  urlInput.id = urlLabel.htmlFor;
  urlInput.value = ep.path + (ep.defaultQuery ? "?" + ep.defaultQuery : "");
  body.append(urlLabel, urlInput);

  let bodyInput = null;
  if (ep.defaultBody !== undefined) {
    const bodyLabel = document.createElement("label");
    bodyLabel.textContent = "Request Body (" + (ep.contentType || "text/plain") + ")";
    bodyInput = document.createElement("textarea");
    bodyInput.className = "ep-body";
    bodyLabel.htmlFor = bodyInput.id = "body-" + idx;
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
  out.setAttribute("role", "status");
  out.hidden = true;
  body.append(runBtn, out);
  wrap.append(head, body);

  head.addEventListener("click", () => {
    head.setAttribute("aria-expanded", String(wrap.classList.toggle("open")));
  });
  runBtn.addEventListener("click", async () => {
    out.hidden = false;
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
    const urlPath = url.split("?")[0].split("#")[0];
    if ((urlPath === "/mcp" || urlPath.startsWith("/mcp/")) && bearerToken) {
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
"##
);
