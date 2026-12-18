// Auto-intercept file downloads and video requests for SwiftChunk.

const bridgeUrl = "http://127.0.0.1:16800";
let isAutoCatchEnabled = false;

// Load the saved auto-catch setting when the service worker starts.
chrome.storage.sync.get(["isAutoCatchEnabled"], (result) => {
  isAutoCatchEnabled = result.isAutoCatchEnabled === true;
});

chrome.storage.onChanged.addListener((changes, areaName) => {
  if (areaName === "sync" && changes.isAutoCatchEnabled) {
    isAutoCatchEnabled = changes.isAutoCatchEnabled.newValue === true;
  }
});

async function isBridgeReachable() {
  try {
    const response = await fetch(`${bridgeUrl}/ping`);
    return response.ok;
  } catch {
    return false;
  }
}

const SUPPORTED_EXTENSIONS = [
  ".zip", ".exe", ".msi", ".iso", ".rar", ".7z", ".tar", ".gz",
  ".mp4", ".mkv", ".avi", ".mov", ".webm", ".flv", ".mp3", ".wav",
  ".pdf", ".doc", ".docx", ".xls", ".xlsx", ".ppt", ".pptx", ".txt",
  ".jpg", ".jpeg", ".png", ".gif"
];

function getFilenameFromUrl(url) {
  try {
    const parsed = new URL(url);
    const name = decodeURIComponent((parsed.pathname.split("/").pop() || ""));
    return name || "download";
  } catch {
    return "download";
  }
}

function getExtensionFromUrl(url) {
  try {
    const parsed = new URL(url);
    const name = parsed.pathname.split("/").pop() || "";
    const dot = name.lastIndexOf(".");
    return dot >= 0 ? name.slice(dot).toLowerCase() : "";
  } catch {
    return "";
  }
}

function getCookiesForUrl(url) {
  return new Promise((resolve) => {
    try {
      chrome.cookies.getAll({ url }, (cookies) => {
        const list = cookies || [];
        const text = list.map((c) => `${c.name}=${c.value}`).join("; ");
        resolve(text);
      });
    } catch {
      resolve("");
    }
  });
}

async function sendToSwiftChunk(payload) {
  try {
    const response = await fetch(`${bridgeUrl}/download`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload)
    });
    return response.ok;
  } catch {
    return false;
  }
}

function notify(message) {
  try {
    const iconUrl = chrome.runtime.getURL
      ? chrome.runtime.getURL("icon16.png")
      : "icon16.png";
    chrome.notifications.create({
      type: "basic",
      iconUrl,
      title: "SwiftChunk",
      message
    });
  } catch {
    // Notifications are optional.
  }
}

// Right-click menu item: "Download with SwiftChunk".
chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({
      id: "download-with-swiftchunk",
      title: "Download with SwiftChunk",
      contexts: ["link", "page", "image", "video", "audio"]
    });
  });
});

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  if (info.menuItemId !== "download-with-swiftchunk") return;
  const url = info.linkUrl || info.srcUrl || info.pageUrl || "";
  if (!url) return;

  const reachable = await isBridgeReachable();
  if (!reachable) {
    notify("SwiftChunk is not running. Start it and try again.");
    return;
  }

  const cookies = await getCookiesForUrl(url);
  await sendToSwiftChunk({
    url,
    filename: getFilenameFromUrl(url),
    cookies,
    referrer: (tab && tab.url) || "",
    is_video: false
  });
});

// Auto-intercept browser downloads.
chrome.downloads.onCreated.addListener(async (downloadItem) => {
  if (!isAutoCatchEnabled) return;

  const url = downloadItem.url || "";
  if (!url.startsWith("http://") && !url.startsWith("https://")) return;

  const ext = getExtensionFromUrl(url);
  if (!SUPPORTED_EXTENSIONS.includes(ext)) return;

  // If SwiftChunk is closed, let the browser download normally.
  const reachable = await isBridgeReachable();
  if (!reachable) return;

  const cookies = await getCookiesForUrl(url);
  const referrer = downloadItem.referrer || "";
  const localName = downloadItem.filename
    ? downloadItem.filename.split(/[\\/]/).pop()
    : "";
  const filename = localName || getFilenameFromUrl(url);

  // Hand the file to SwiftChunk first. Only cancel the browser download
  // when SwiftChunk accepted it, so a failed hand-off does not lose the file.
  const sent = await sendToSwiftChunk({
    url,
    filename,
    cookies,
    referrer,
    is_video: false
  });
  if (!sent) return;

  // Stop the browser's built-in download. SwiftChunk now takes over.
  chrome.downloads.cancel(downloadItem.id, () => {
    chrome.downloads.erase({ id: downloadItem.id }, () => {});
  });
});

// Video requests. Only the toolbar popup sends these, because the
// extension no longer runs a page script.
chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if (!message || message.type !== "download-video") return;

  const url = message.url || "";
  const referrer = message.referrer || (sender.tab && sender.tab.url) || url;

  (async () => {
    const reachable = await isBridgeReachable();
    if (!reachable) {
      notify("SwiftChunk is not running. Start it and try again.");
      sendResponse({ ok: false, error: "offline" });
      return;
    }
    const cookies = await getCookiesForUrl(url);
    const ok = await sendToSwiftChunk({
      url,
      filename: "",
      cookies,
      referrer,
      is_video: true
    });
    if (ok) {
      notify("Video download sent to SwiftChunk.");
    }
    sendResponse({ ok });
  })();

  // Keep the message channel open for sendResponse.
  return true;
});
