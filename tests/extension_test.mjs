import fs from "node:fs";
import vm from "node:vm";
import assert from "node:assert";

const bgCode = fs.readFileSync("extension/background.js", "utf8");
function setupBackground({ autoCatch = true, reachable = true } = {}) {
  const listeners = {};
  const calls = { cancel: [], erase: [], fetch: [], notifications: [], menus: [] };
  const storage = { isAutoCatchEnabled: autoCatch };
  const chrome = {
    storage: {
      sync: {
        get(keys, cb) {
          cb({ ...storage });
        },
        set(obj, cb) {
          Object.assign(storage, obj);
          cb && cb();
        },
      },
      onChanged: { addListener() {} },
    },
    downloads: {
      onCreated: {
        addListener(fn) {
          listeners.downloadCreated = fn;
        },
      },
      cancel(id, cb) {
        calls.cancel.push(id);
        cb && cb();
      },
      erase(query, cb) {
        calls.erase.push(query);
        cb && cb();
      },
    },
    cookies: {
      getAll(query, cb) {
        cb([{ name: "sid", value: "abc123" }]);
      },
    },
    contextMenus: {
      removeAll(cb) {
        cb && cb();
      },
      create(item) {
        calls.menus.push(item);
      },
      onClicked: {
        addListener(fn) {
          listeners.menuClicked = fn;
        },
      },
    },
    runtime: {
      onInstalled: {
        addListener(fn) {
          listeners.installed = fn;
        },
      },
      onMessage: {
        addListener(fn) {
          listeners.message = fn;
        },
      },
      getURL(p) {
        return "chrome-extension://test/" + p;
      },
    },
    notifications: {
      create(n) {
        calls.notifications.push(n);
      },
    },
  };
  const fetch = async (url, options = {}) => {
    calls.fetch.push({ url, options });
    if (url.endsWith("/ping")) {
      if (!reachable) throw new Error("connection refused");
      return { ok: true, json: async () => ({ status: "ok", app: "SwiftChunk" }) };
    }
    return { ok: true, json: async () => ({ ok: true }) };
  };
  const sandbox = {
    chrome,
    fetch,
    URL,
    console,
    setTimeout,
    clearTimeout,
    JSON,
    Promise,
    Object,
    Error,
    RegExp,
    decodeURIComponent,
    encodeURIComponent,
  };
  vm.createContext(sandbox);
  vm.runInContext(bgCode, sandbox);
  return { listeners, calls };
}

function postedBody(calls) {
  const post = calls.fetch.find((c) => c.url.endsWith("/download"));
  return post ? JSON.parse(post.options.body) : null;
}

const results = [];
function check(name, fn) {
  try {
    fn();
    results.push({ name, pass: true });
  } catch (err) {
    results.push({ name, pass: false, error: err.message });
  }
}

// 1. Auto-intercept a .zip download.
{
  const { listeners, calls } = setupBackground({ autoCatch: true, reachable: true });
  assert.ok(listeners.downloadCreated, "download listener is registered");
  await listeners.downloadCreated({
    id: 7,
    url: "https://example.com/files/archive.zip",
    filename: "",
    referrer: "https://example.com/page",
  });
  check("auto-intercept: cancels browser download", () => {
    assert.deepEqual(calls.cancel, [7]);
  });
  check("auto-intercept: erases browser download", () => {
    assert.deepEqual(calls.erase, [{ id: 7 }]);
  });
  check("auto-intercept: POSTs URL, filename, cookies, referrer", () => {
    const body = postedBody(calls);
    assert.ok(body, "POST /download was sent");
    assert.equal(body.url, "https://example.com/files/archive.zip");
    assert.equal(body.filename, "archive.zip");
    assert.equal(body.cookies, "sid=abc123");
    assert.equal(body.referrer, "https://example.com/page");
    assert.equal(body.is_video, false);
  });
}

// 2. Offline fallback: browser download is left alone.
{
  const { listeners, calls } = setupBackground({ autoCatch: true, reachable: false });
  await listeners.downloadCreated({
    id: 8,
    url: "https://example.com/setup.exe",
    filename: "",
  });
  check("offline fallback: browser download is not cancelled", () => {
    assert.equal(calls.cancel.length, 0);
    assert.equal(postedBody(calls), null);
  });
}

// 3. Unsupported extension is ignored.
{
  const { listeners, calls } = setupBackground({ autoCatch: true, reachable: true });
  await listeners.downloadCreated({
    id: 9,
    url: "https://example.com/page.html",
    filename: "",
  });
  check("unsupported extension: not intercepted", () => {
    assert.equal(calls.cancel.length, 0);
    assert.equal(postedBody(calls), null);
  });
}

// 4. Auto-catch disabled: ignored.
{
  const { listeners, calls } = setupBackground({ autoCatch: false, reachable: true });
  await listeners.downloadCreated({
    id: 10,
    url: "https://example.com/movie.mp4",
    filename: "",
  });
  check("auto-catch off: not intercepted", () => {
    assert.equal(calls.cancel.length, 0);
    assert.equal(postedBody(calls), null);
  });
}

// 5. Context menu item and click.
{
  const { listeners, calls } = setupBackground({ reachable: true });
  listeners.installed();
  check("context menu: 'Download with SwiftChunk' is created", () => {
    assert.equal(calls.menus.length, 1);
    assert.equal(calls.menus[0].id, "download-with-swiftchunk");
    assert.equal(calls.menus[0].title, "Download with SwiftChunk");
    assert.ok(calls.menus[0].contexts.includes("link"));
    assert.ok(calls.menus[0].contexts.includes("video"));
  });
  await listeners.menuClicked(
    { menuItemId: "download-with-swiftchunk", linkUrl: "https://example.com/tool.7z" },
    { url: "https://example.com/" }
  );
  check("context menu: click sends the link to SwiftChunk", () => {
    const body = postedBody(calls);
    assert.ok(body);
    assert.equal(body.url, "https://example.com/tool.7z");
    assert.equal(body.filename, "tool.7z");
    assert.equal(body.is_video, false);
  });
}

// 6. Video message from the toolbar popup.
// 6. Video message from the toolbar popup.
{
  const { listeners, calls } = setupBackground({ reachable: true });
  let response = null;
  const keep = listeners.message(
    { type: "download-video", url: "https://www.youtube.com/watch?v=abc" },
    {},
    (r) => {
      response = r;
    }
  );
  await new Promise((r) => setTimeout(r, 20));
  check("video message: returns true for async response", () => {
    assert.equal(keep, true);
  });
  check("video message: POSTs with is_video true", () => {
    const body = postedBody(calls);
    assert.ok(body);
    assert.equal(body.url, "https://www.youtube.com/watch?v=abc");
    assert.equal(body.is_video, true);
    assert.equal(response && response.ok, true);
  });
}

// No page script: the extension must not ship a content script.
{
  const manifest = JSON.parse(fs.readFileSync("extension/manifest.json", "utf8"));
  check("manifest: no content_scripts entry", () => {
    assert.equal(manifest.content_scripts, undefined);
  });
  check("manifest: no webNavigation permission", () => {
    assert.equal(manifest.permissions.includes("webNavigation"), false);
  });
  check("extension folder has no content.js", () => {
    assert.equal(fs.existsSync("extension/content.js"), false);
  });
  check("extension folder has no content.css", () => {
    assert.equal(fs.existsSync("extension/content.css"), false);
  });
  check("background: page script gone from comments", () => {
    assert.ok(!/content\.js/.test(bgCode) || /no longer runs a page script/.test(bgCode));
  });
}



let failed = 0;
for (const r of results) {
  console.log(`${r.pass ? "PASS" : "FAIL"} - ${r.name}${r.pass ? "" : ": " + r.error}`);
  if (!r.pass) failed++;
}
console.log(`\n${results.length - failed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
