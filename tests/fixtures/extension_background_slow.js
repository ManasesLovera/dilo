// Runs the real extension/background.js in a small Chrome API simulation.
// One slow reply from the main frame must not forget that frame: the next
// labels request must recover all frames.
"use strict";

const fs = require("fs");
const vm = require("vm");

const source = fs.readFileSync(process.argv[2], "utf8");

function assert(condition, message) {
  if (!condition) throw new Error(message);
}

class FakePort {
  constructor() {
    this.messageListeners = [];
    this.disconnectListeners = [];
    this.posted = [];
    this.onMessage = { addListener: (fn) => this.messageListeners.push(fn) };
    this.onDisconnect = { addListener: (fn) => this.disconnectListeners.push(fn) };
  }
  postMessage(message) {
    this.posted.push(message);
  }
  deliver(message) {
    for (const listener of this.messageListeners) listener(message);
  }
}

const port = new FakePort();
let runtimeListener = null;
let slowMain = true;
const counts = new Map([
  [0, 14],
  [1, 3],
  [2, 3],
]);

const chrome = {
  runtime: {
    connectNative(name) {
      assert(name === "com.manaseslovera.dilo", `unexpected host ${name}`);
      return port;
    },
    getManifest() {
      return { version: "0.1.0" };
    },
    lastError: undefined,
    onMessage: {
      addListener(fn) {
        runtimeListener = fn;
      },
    },
  },
  tabs: {
    async query() {
      return [{ id: 7 }];
    },
    sendMessage(tabId, message, options) {
      assert(tabId === 7, `unexpected tab ${tabId}`);
      const frameId = options.frameId;
      if (message.type === "collect") {
        if (frameId === 0 && slowMain) {
          slowMain = false;
          return new Promise((resolve) => {
            setTimeout(() => resolve({ items: Array.from({ length: counts.get(0) }, () => ({})) }), 1200);
          });
        }
        return Promise.resolve({
          items: Array.from({ length: counts.get(frameId) ?? 0 }, () => ({})),
        });
      }
      if (message.type === "draw") {
        const labels = Array.from({ length: message.count }, (_, index) => ({
          n: message.first + index,
          x: index,
          y: 0,
          w: 10,
          h: 10,
        }));
        return Promise.resolve({ labels });
      }
      if (message.type === "clear") return Promise.resolve({});
      if (message.type === "activate") return Promise.resolve({ ok: true });
      return Promise.resolve(null);
    },
    onActivated: { addListener() {} },
    onRemoved: { addListener() {} },
  },
  windows: { onFocusChanged: { addListener() {} } },
};

vm.runInContext(source, vm.createContext({ chrome, setTimeout, clearTimeout, performance }), {
  filename: "background.js",
});

assert(typeof runtimeListener === "function", "background did not register onMessage");
for (const frameId of [0, 1, 2]) {
  runtimeListener(
    { v: 1, type: "hello" },
    { tab: { id: 7 }, frameId, documentId: `doc-${frameId}` },
  );
}

function labels(id) {
  return new Promise((resolve, reject) => {
    const deadline = setTimeout(() => reject(new Error(`no labeled reply for ${id}`)), 5000);
    const check = () => {
      const reply = port.posted.find((message) => message.type === "labeled" && message.id === id);
      if (reply) {
        clearTimeout(deadline);
        resolve(reply);
      } else {
        setTimeout(check, 10);
      }
    };
    port.deliver({ v: 1, id, type: "labels" });
    check();
  });
}

(async () => {
  const first = await labels(1);
  assert(first.labels.length === 6, `slow first reply should have 6 labels, got ${first.labels.length}`);
  const second = await labels(2);
  assert(second.labels.length === 20, `second reply should recover all 20 labels, got ${second.labels.length}`);
  const third = await labels(3);
  assert(third.labels.length === 20, `third reply should still have 20 labels, got ${third.labels.length}`);

  // A navigating iframe keeps its frameId: the new document's hello can arrive
  // before the old document's unload. The stale unload must not remove it.
  runtimeListener(
    { v: 1, type: "hello" },
    { tab: { id: 7 }, frameId: 2, documentId: "doc-2-new" },
  );
  runtimeListener(
    { v: 1, type: "unload" },
    { tab: { id: 7 }, frameId: 2, documentId: "doc-2-old" },
  );
  const fourth = await labels(4);
  assert(fourth.labels.length === 20, `stale iframe unload removed a live frame: ${fourth.labels.length}`);

  // The same race for the top-level document must not remove the tab's frames.
  runtimeListener(
    { v: 1, type: "hello" },
    { tab: { id: 7 }, frameId: 0, documentId: "doc-0-new" },
  );
  runtimeListener(
    { v: 1, type: "unload" },
    { tab: { id: 7 }, frameId: 0, documentId: "doc-0-old" },
  );
  const fifth = await labels(5);
  assert(fifth.labels.length === 20, `stale top-level unload removed live frames: ${fifth.labels.length}`);

  // An unload from the current document still removes that frame.
  runtimeListener(
    { v: 1, type: "unload" },
    { tab: { id: 7 }, frameId: 2, documentId: "doc-2-new" },
  );
  const sixth = await labels(6);
  assert(sixth.labels.length === 17, `current unload should remove 3 labels, got ${sixth.labels.length}`);
  console.log("background slow frame test passed");
  process.exit(0);
})().catch((error) => {
  console.error(error.stack || String(error));
  process.exit(1);
});
