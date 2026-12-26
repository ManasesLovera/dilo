// Dilo service worker: the bridge between the native messaging host (Dilo) and
// the content scripts. Chrome keeps this worker alive while the native port is
// open. It handles only numbers, rectangles and reasons, never page text or
// URLs.
//
// Wire format, in both directions: JSON objects with `v`, the protocol version,
// and `type`. See src/browser.rs for the Dilo side.

"use strict";

const VERSION = 1;
const HOST_NAME = "com.manaseslovera.dilo";
const MAX_LABELS = 999;
const FRAME_TIMEOUT_MS = 1000;
/** Rejection used only by `withTimeout`, so a timeout is not mistaken for a gone frame. */
const FRAME_TIMEOUT = Symbol("frame timeout");
const RETRY_MS = [1000, 2000, 4000, 8000, 15000];
const CONNECTED_MS = 2000;

/** The native messaging port, or null while Dilo is unreachable. */
let port = null;
let retry = 0;
let timer = null;
/** `{ tabId, frames: [{ frame, first, count }] }` while labels are shown. */
let labels = null;
/** Bumped whenever labels start or stop; work from an older generation stops. */
let generation = 0;
/** tabId -> Map(frameId -> documentId) for frames that run the content script. */
const framesByTab = new Map();

function native(message) {
  if (port) {
    try {
      port.postMessage(message);
    } catch {
      // The port closes right after; `onDisconnect` reconnects.
    }
  }
}

function scheduleReconnect() {
  if (port || timer) return;
  const delay = RETRY_MS[Math.min(retry, RETRY_MS.length - 1)];
  retry += 1;
  timer = setTimeout(() => {
    timer = null;
    connect();
  }, delay);
}

function connect() {
  if (port) return;
  clearTimeout(timer);
  timer = null;
  try {
    port = chrome.runtime.connectNative(HOST_NAME);
  } catch {
    port = null;
    scheduleReconnect();
    return;
  }
  port.onMessage.addListener(onNative);
  port.onDisconnect.addListener(() => {
    // Reading the error marks it as handled.
    void chrome.runtime.lastError;
    port = null;
    clearLabels("disconnect", false);
    scheduleReconnect();
  });
  const { version } = chrome.runtime.getManifest();
  native({ v: VERSION, type: "ready", ext: version });
  // A port that survives this long means Dilo answered; start the backoff over.
  setTimeout(() => {
    if (port) retry = 0;
  }, CONNECTED_MS);
}

function clearFrames(tabId, frameIds, reason) {
  for (const frameId of frameIds) {
    chrome.tabs
      .sendMessage(tabId, { v: VERSION, type: "clear", reason }, { frameId })
      .catch(() => {});
  }
}

/** Hide the labels in every frame; `reason` goes to Dilo when `notify`. */
function clearLabels(reason, notify) {
  generation += 1;
  if (!labels) return;
  const { tabId, frames } = labels;
  labels = null;
  clearFrames(
    tabId,
    frames.map(({ frame }) => frame),
    reason,
  );
  if (notify) native({ v: VERSION, type: "cleared", reason });
}

function withTimeout(promise, ms) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(FRAME_TIMEOUT), ms);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

/** Whether Chrome says the frame has no content script any more. */
function frameIsGone(error) {
  const message = String(error?.message ?? error ?? "");
  return /Receiving end does not exist|No tab with id|No frame with id|frame was removed|tab was closed/i.test(
    message,
  );
}

/** Send `message` to one frame; resolves to null on timeout or a gone frame.
 * A timeout keeps the frame registered: it may be slow, not gone. */
async function toFrame(tabId, frameId, message) {
  try {
    return await withTimeout(
      chrome.tabs.sendMessage(tabId, message, { frameId }),
      FRAME_TIMEOUT_MS,
    );
  } catch (error) {
    if (error !== FRAME_TIMEOUT && frameIsGone(error)) {
      const frames = framesByTab.get(tabId);
      frames?.delete(frameId);
      if (frames?.size === 0) framesByTab.delete(tabId);
    }
    return null;
  }
}

async function activeTab() {
  const [tab] = await chrome.tabs.query({
    active: true,
    lastFocusedWindow: true,
  });
  return tab ?? null;
}

/** Number the visible elements of the active tab and report them to Dilo. */
async function showLabels(id) {
  const started = performance.now();
  // A new request replaces whatever is shown and stops older work.
  clearLabels("replace", false);
  const current = ++generation;
  const tab = await activeTab();
  if (current !== generation) return;
  if (!tab) {
    native({ v: VERSION, type: "labeled", id, ms: 0, labels: [], frames: [] });
    return;
  }
  const frameIds = [...(framesByTab.get(tab.id)?.keys() ?? [])].sort((a, b) => a - b);
  const collected = await Promise.all(
    frameIds.map(async (frameId) => ({
      frameId,
      count: (await toFrame(tab.id, frameId, { v: VERSION, type: "collect" }))?.items
        ?.length ?? 0,
    })),
  );
  if (current !== generation) return;
  let next = 1;
  const plan = [];
  for (const frame of collected) {
    const count = Math.min(frame.count, MAX_LABELS - next + 1);
    if (count > 0) plan.push({ frameId: frame.frameId, first: next, count });
    next += count;
  }
  const drawn = await Promise.all(
    plan.map(async (frame) => ({
      frame,
      labels: (
        await toFrame(tab.id, frame.frameId, {
          v: VERSION,
          type: "draw",
          first: frame.first,
          count: frame.count,
        })
      )?.labels ?? [],
    })),
  );
  if (current !== generation) {
    // Cancelled or replaced while drawing: remove what these frames painted,
    // unless newer labels own the screen now.
    if (!labels) {
      clearFrames(
        tab.id,
        plan.map((frame) => frame.frameId),
        "replace",
      );
    }
    return;
  }
  const frames = [];
  const all = [];
  for (const { frame, labels: drawnLabels } of drawn) {
    if (drawnLabels.length === 0) continue;
    frames.push({
      frame: frame.frameId,
      first: drawnLabels[0].n,
      count: drawnLabels.length,
    });
    all.push(...drawnLabels);
  }
  labels = { tabId: tab.id, frames };
  native({
    v: VERSION,
    type: "labeled",
    id,
    ms: Math.round(performance.now() - started),
    labels: all,
    frames,
  });
}

async function activate(id, n) {
  const frame = labels?.frames.find((f) => n >= f.first && n < f.first + f.count);
  if (!frame) {
    native({ v: VERSION, type: "activated", id, n, ok: false, reason: "unknown" });
    return;
  }
  const reply = await toFrame(labels.tabId, frame.frame, {
    v: VERSION,
    type: "activate",
    n,
  });
  // The labels are spent: hide them everywhere without telling Dilo again.
  clearLabels("activate", false);
  native({
    v: VERSION,
    type: "activated",
    id,
    n,
    ok: reply?.ok === true,
    reason: reply?.ok === true ? undefined : (reply?.code ?? "gone"),
  });
}

function onNative(message) {
  if (!message || message.v !== VERSION) return;
  switch (message.type) {
    case "ready":
      return;
    case "ping":
      native({ v: VERSION, type: "pong", id: message.id });
      return;
    case "labels":
      showLabels(message.id);
      return;
    case "activate":
      activate(message.id, message.n);
      return;
    case "clear":
      clearLabels("request", false);
      native({ v: VERSION, type: "cleared", id: message.id, reason: "request" });
      return;
  }
}

chrome.runtime.onMessage.addListener((message, sender) => {
  if (!message?.v || message.v !== VERSION) return false;
  const tabId = sender.tab?.id;
  const { frameId } = sender;
  switch (message.type) {
    case "hello":
      if (tabId !== undefined) {
        let frames = framesByTab.get(tabId);
        if (!frames) framesByTab.set(tabId, (frames = new Map()));
        frames.set(frameId, sender.documentId);
      }
      connect();
      return false;
    case "unload":
      // A frame is going away. Ignore an unload from an older document: a
      // navigating frame can deliver the new document's hello before the old
      // document's unload, and both share the same frameId.
      if (tabId !== undefined) {
        const frames = framesByTab.get(tabId);
        if (frames?.get(frameId) === sender.documentId) {
          if (frameId === 0) {
            framesByTab.delete(tabId);
            if (labels && labels.tabId === tabId) clearLabels("navigate", true);
          } else {
            frames.delete(frameId);
            if (frames.size === 0) framesByTab.delete(tabId);
          }
        }
      }
      return false;
    case "cleared":
      if (labels && labels.tabId === tabId) {
        clearLabels(message.reason ?? "unknown", true);
      }
      return false;
    default:
      return false;
  }
});

chrome.tabs.onActivated.addListener(() => {
  clearLabels("tab", true);
  connect();
});
chrome.windows.onFocusChanged.addListener(() => clearLabels("focus", true));
chrome.tabs.onRemoved.addListener((tabId) => {
  framesByTab.delete(tabId);
  if (labels?.tabId === tabId) clearLabels("close", true);
});

connect();
