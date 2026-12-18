// Popup: show connection status and control auto-catch.

const bridgeUrl = "http://127.0.0.1:16800";
let isAutoCatchEnabled = false;

async function checkBridgeConnection() {
  try {
    const response = await fetch(`${bridgeUrl}/ping`);
    const data = await response.json();
    const statusDiv = document.getElementById("status");
    const statusTextDiv = document.getElementById("statusText");

    if (data.status !== "ok") throw new Error("Not ok");

    statusDiv.className = "connected";
    statusDiv.textContent = "Connected";
    statusTextDiv.textContent = "SwiftChunk: Connected (Port 16800)";

    chrome.storage.sync.get(["isAutoCatchEnabled"], (result) => {
      isAutoCatchEnabled = result.isAutoCatchEnabled === true;
      const input = document.getElementById("autoCatch");
      if (input) input.checked = isAutoCatchEnabled;
    });
    return true;
  } catch {
    const statusDiv = document.getElementById("status");
    const statusTextDiv = document.getElementById("statusText");
    statusDiv.className = "offline";
    statusDiv.textContent = "Offline";
    statusTextDiv.textContent = "SwiftChunk: Offline";
    return false;
  }
}

function getActiveTabUrl() {
  return new Promise((resolve) => {
    try {
      chrome.tabs.query({ active: true, currentWindow: true }, (tabs) => {
        const tab = tabs && tabs[0];
        resolve((tab && tab.url) || "");
      });
    } catch {
      resolve("");
    }
  });
}

function showNotice(message) {
  const statusTextDiv = document.getElementById("statusText");
  if (statusTextDiv) statusTextDiv.textContent = message;
}

document.getElementById("autoCatch").addEventListener("change", (e) => {
  isAutoCatchEnabled = e.target.checked;
  chrome.storage.sync.set({ isAutoCatchEnabled }, () => {
    console.log("Auto-catch setting updated:", isAutoCatchEnabled);
  });
});

document.getElementById("downloadCurrent").addEventListener("click", async () => {
  const online = await checkBridgeConnection();
  if (!online) {
    showNotice("SwiftChunk is offline. Start the app first.");
    return;
  }
  const url = await getActiveTabUrl();
  if (!url) {
    showNotice("No active page to download.");
    return;
  }
  chrome.runtime.sendMessage(
    { type: "download-video", url, referrer: url },
    (response) => {
      if (response && response.ok) {
        showNotice("Video download sent to SwiftChunk.");
      } else {
        showNotice("Could not send the video to SwiftChunk.");
      }
    }
  );
});

checkBridgeConnection();
