import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";

const browserExe = process.argv[2];
const port = Number(process.argv[3] || 9333);
const extPath = path.resolve("extension");

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

async function waitForJson(url, timeoutMs = 20000) {
  const end = Date.now() + timeoutMs;
  while (Date.now() < end) {
    try {
      const r = await fetch(url);
      if (r.ok) return await r.json();
    } catch {}
    await sleep(250);
  }
  throw new Error("timeout waiting for " + url);
}

function connect(wsUrl) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(wsUrl);
    let nextId = 1;
    const pending = new Map();
    const openTimer = setTimeout(() => reject(new Error("websocket open timeout")), 5000);
    ws.addEventListener("message", (ev) => {
      let msg;
      try {
        msg = JSON.parse(ev.data);
      } catch {
        return;
      }
      if (msg.id && pending.has(msg.id)) {
        const p = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) p.reject(new Error(JSON.stringify(msg.error)));
        else p.resolve(msg.result);
      }
    });
    ws.addEventListener("open", () => {
      clearTimeout(openTimer);
      const call = (method, params = {}, timeoutMs = 8000) =>
        new Promise((res, rej) => {
          const id = nextId++;
          const timer = setTimeout(() => {
            pending.delete(id);
            rej(new Error("CDP timeout: " + method));
          }, timeoutMs);
          pending.set(id, {
            resolve: (v) => {
              clearTimeout(timer);
              res(v);
            },
            reject: (e) => {
              clearTimeout(timer);
              rej(e);
            },
          });
          ws.send(JSON.stringify({ id, method, params }));
        });
      resolve({ ws, call, close: () => ws.close() });
    });
    ws.addEventListener("error", () => {
      clearTimeout(openTimer);
      reject(new Error("websocket error"));
    });
  });
}

async function evalInPage(target, expression, timeoutMs = 8000) {
  const res = await target.call(
    "Runtime.evaluate",
    { expression, awaitPromise: true, returnByValue: true },
    timeoutMs
  );
  if (res.exceptionDetails) {
    throw new Error("evaluate failed: " + JSON.stringify(res.exceptionDetails));
  }
  return res.result.value;
}

async function evalWithRetry(target, expression, attempts = 4) {
  let lastErr;
  for (let i = 0; i < attempts; i++) {
    try {
      return await evalInPage(target, expression, 4000);
    } catch (e) {
      lastErr = e;
      await sleep(700);
    }
  }
  throw lastErr;
}

const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), "tg-ext-test-"));
const browserName = path.basename(browserExe);
const args = [
  "--headless=new",
  `--remote-debugging-port=${port}`,
  `--user-data-dir=${profileDir}`,
  `--disable-extensions-except=${extPath}`,
  `--load-extension=${extPath}`,
  "--no-first-run",
  "--no-default-browser-check",
  "--disable-background-networking",
  "--disable-sync",
  "--disable-component-update",
  "--load-extension=" + extPath,
  "--disable-extensions-except=" + extPath,
  "--enable-unsafe-extension-debugging",
  "about:blank",
];

const child = spawn(browserExe, args, { stdio: "ignore" });
let exitCode = 1;
const summary = { browser: browserName, extensionLoaded: false };
const step = (name) => console.error(`[step] ${name}`);
const watchdog = setTimeout(() => {
  console.error(JSON.stringify({ ...summary, error: "overall timeout" }));
  try {
    spawnSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore" });
  } catch {}
  process.exit(2);
}, 60000);

try {
  const version = await waitForJson(`http://127.0.0.1:${port}/json/version`);
  summary.browserVersion = version.Browser;

  // Wait for OUR extension target (check the manifest name of each one).
  let targets = [];
  let extTarget = null;
  let extConn = null;
  const seen = new Map();
  const listEnd = Date.now() + 15000;
  while (Date.now() < listEnd && !extTarget) {
    targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
    // Also check the browser's own list, because a service worker only shows
    // up here after it wakes up.
    let pageTargets = [];
    try {
      pageTargets = targets;
    } catch {}
    const candidates = pageTargets.filter(
      (t) => t.url.startsWith("chrome-extension://") && t.webSocketDebuggerUrl
    );
    for (const cand of candidates) {
      const prev = seen.get(cand.id);
      // Retry targets whose probe failed while the worker was still starting.
      if (prev && !prev.name.startsWith("ERR") && prev.tries >= 1) continue;
      if (prev && prev.tries >= 8) continue;
      const tries = (prev ? prev.tries : 0) + 1;
      try {
        const conn = await connect(cand.webSocketDebuggerUrl);
        const name = await evalInPage(
          conn,
          `(() => { try { return chrome.runtime.getManifest().name; } catch (e) { return "ERR:" + String(e); } })()`,
          2500
        );
        seen.set(cand.id, { name, tries, url: cand.url });
        if (name === "SwiftChunk Browser Integration") {
          extTarget = cand;
          extConn = conn;
          break;
        }
        conn.close();
      } catch (e) {
        seen.set(cand.id, { name: "ERR:" + e.message, tries, url: cand.url });
      }
    }
    if (!extTarget) await sleep(400);
  }

  summary.extensionCandidates = [...seen.values()];
  if (!extTarget) {
    summary.error = "SwiftChunk extension was not loaded";
    throw new Error("SwiftChunk extension target not found");
  }

  const idMatch = /^chrome-extension:\/\/([a-p]+)\//.exec(extTarget.url);
  const extId = idMatch[1];
  summary.extensionId = extId;
  summary.serviceWorkerUrl = extTarget.url;
  summary.extensionLoaded = true;

  step("extension target found, connecting to service worker");
  await sleep(1200);
  const sw = extConn || (await connect(extTarget.webSocketDebuggerUrl));
  summary.swAlive = await evalWithRetry(sw, `1 + 1`);
  step("service worker responsive");

  // Fetch /ping from the background service worker (uses host_permissions).
  step("ping from service worker");
  summary.pingFromServiceWorker = await evalWithRetry(
    sw,
    `(async () => {
      try {
        const r = await fetch("http://127.0.0.1:16800/ping");
        const text = await r.text();
        return JSON.stringify({ ok: r.ok, status: r.status, body: text });
      } catch (e) {
        return JSON.stringify({ error: String(e) });
      }
    })()`
  );

  // Check popup resources from the service worker (no API calls that could stall).
  step("check popup resources from service worker");
  const openRaw = await evalWithRetry(
    sw,
    `(async () => {
      const out = {};
      try {
        out.popupUrl = chrome.runtime.getURL("popup.html");
        const manifest = chrome.runtime.getManifest();
        out.manifest = {
          name: manifest.name,
          version: manifest.version,
          action: manifest.action || null,
          permissions: manifest.permissions || null,
          host_permissions: manifest.host_permissions || null
        };
        out.hasAction = !!(manifest.action);
        for (const f of ["popup.html", "popup.js", "manifest.json", "background.js", "icon16.png"]) {
          try {
            const r = await fetch(chrome.runtime.getURL(f));
            out["fetch_" + f] = r.status + ":" + (await r.text()).slice(0, 24);
          } catch (e) {
            out["fetch_" + f] = "ERR " + String(e);
          }
        }
      } catch (e) {
        out.error = String(e);
      }
      return JSON.stringify(out);
    })()`
  );
  const openInfo = JSON.parse(openRaw);
  summary.openInfo = openInfo;

  const popupUrl = openInfo.popupUrl || `chrome-extension://${extId}/popup.html`;
  step("open popup tab via browser target");
  const browser = await connect(version.webSocketDebuggerUrl);
  await browser.call("Target.createTarget", { url: popupUrl });

  let popupTarget = null;
  const popupEnd = Date.now() + 10000;
  while (Date.now() < popupEnd) {
    const list = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
    popupTarget = list.find(
      (t) => t.type === "page" && t.url === popupUrl && t.webSocketDebuggerUrl
    );
    if (popupTarget) break;
    await sleep(250);
  }
  if (!popupTarget) throw new Error("popup page target not found");
  step("popup target found");

  const page = await connect(popupTarget.webSocketDebuggerUrl);
  await page.call("Runtime.enable");

  // Wait for the popup page to finish loading.
  let pageInfo = null;
  const readyEnd = Date.now() + 8000;
  while (Date.now() < readyEnd) {
    const raw = await evalInPage(
      page,
      `JSON.stringify({
        href: location.href,
        readyState: document.readyState,
        hasStatus: !!document.getElementById("status"),
        hasRuntime: typeof chrome !== "undefined" && !!(chrome && chrome.runtime && chrome.runtime.id),
        body: document.body ? document.body.innerHTML.slice(0, 200) : ""
      })`
    );
    pageInfo = JSON.parse(raw);
    if (pageInfo.readyState === "complete" && pageInfo.hasStatus) break;
    await sleep(250);
  }
  summary.popupPage = pageInfo;

  // Wait for the popup script to update its status text.
  let popup = null;
  const domEnd = Date.now() + 8000;
  while (Date.now() < domEnd) {
    const raw = await evalInPage(
      page,
      `JSON.stringify({
        status: (document.getElementById("status") || {}).textContent || "",
        statusClass: (document.getElementById("status") || {}).className || "",
        statusText: (document.getElementById("statusText") || {}).textContent || "",
        hasAutoCatchToggle: !!document.getElementById("autoCatch"),
        hasDownloadButton: !!document.getElementById("downloadCurrent")
      })`
    );
    popup = JSON.parse(raw);
    if (popup.status === "Connected" || popup.status === "Offline") break;
    await sleep(300);
  }
  summary.popup = popup;

  // Direct fetch from the popup page context.
  const pingRaw = await evalInPage(
    page,
    `(async () => {
      try {
        const r = await fetch("http://127.0.0.1:16800/ping");
        const text = await r.text();
        return JSON.stringify({ ok: r.ok, status: r.status, headers: Object.fromEntries(r.headers.entries()), body: text });
      } catch (e) {
        return JSON.stringify({ error: String(e) });
      }
    })()`
  );
  summary.pingFromExtension = JSON.parse(pingRaw);

  const swPing = JSON.parse(summary.pingFromServiceWorker || "{}");
  const swPingOk =
    swPing.ok === true &&
    swPing.status === 200 &&
    typeof swPing.body === "string" &&
    swPing.body.includes('"status":"ok"') &&
    swPing.body.includes('"app":"SwiftChunk"');
  const ping = summary.pingFromExtension;
  const pagePingOk =
    ping.ok === true &&
    ping.status === 200 &&
    typeof ping.body === "string" &&
    ping.body.includes('"status":"ok"');
  const popupOk =
    popup &&
    popup.status === "Connected" &&
    popup.statusClass === "connected" &&
    popup.statusText.includes("Connected") &&
    popup.hasAutoCatchToggle &&
    popup.hasDownloadButton;

  summary.swPingOk = swPingOk;
  summary.pagePingOk = pagePingOk;
  summary.popupConnected = !!popupOk;

  if (swPingOk && pagePingOk && popupOk) {
    exitCode = 0;
  }

  page.close();
  sw.close();
  browser.close();
} catch (err) {
  summary.error = summary.error || String(err && err.message ? err.message : err);
} finally {
  clearTimeout(watchdog);
  try {
    spawnSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore" });
  } catch {}
  await sleep(500);
  for (let i = 0; i < 5; i++) {
    try {
      fs.rmSync(profileDir, { recursive: true, force: true });
      break;
    } catch {
      await sleep(500);
    }
  }
}

console.log(JSON.stringify(summary, null, 2));
process.exit(exitCode);
