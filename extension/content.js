// Dilo content script. It numbers the visible links, buttons and inputs of its
// frame, draws the labels and activates a numbered element when the service
// worker asks. It reports only numbers and rectangles: no page text or URLs.
//
// Messages carry `v`, the protocol version, shared with background.js.

(() => {
  "use strict";

  const VERSION = 1;
  const HOST_ID = "dilo-labels-host";
  const MIN_SIZE = 2;
  const PAINT_TIMEOUT_MS = 100;
  const CONTEXT_CHECK_MS = 2000;
  const SELECTOR = [
    "a[href]",
    "area[href]",
    "button",
    "input",
    "select",
    "textarea",
    "summary",
    '[role="button"]',
    '[role="link"]',
    '[role="checkbox"]',
    '[role="radio"]',
    '[role="tab"]',
    '[role="menuitem"]',
    '[role="switch"]',
    '[role="option"]',
  ].join(",");
  const EDITABLE_TYPES = new Set([
    "text",
    "search",
    "email",
    "url",
    "tel",
    "password",
    "number",
  ]);
  const HOST_STYLE =
    "all:initial;display:block;position:fixed;top:0;left:0;right:0;bottom:0;" +
    "z-index:2147483647;pointer-events:none;";
  const LABEL_STYLE =
    "all:initial;position:fixed;box-sizing:border-box;pointer-events:none;" +
    "font:bold 12px/16px sans-serif;color:#000;background:#ffd400;" +
    "border:1px solid #000;border-radius:3px;padding:0 3px;";

  /** Elements that were numbered, in numbering order. */
  let candidates = [];
  /** Number of `candidates[0]`, or 0 when nothing is shown. */
  let first = 0;
  /** The overlay host while labels are shown. */
  let overlay = null;
  /** Elements found by the last `collect`, reused by `draw`. */
  let found = [];

  function send(message) {
    return chrome.runtime.sendMessage(message).catch(() => {});
  }

  function* deep(root) {
    for (const element of root.querySelectorAll("*")) {
      yield element;
      // Only open shadow roots are reachable; closed ones stay hidden.
      if (element.shadowRoot) yield* deep(element.shadowRoot);
    }
  }

  function isDisabled(element) {
    return element.disabled === true || element.getAttribute("aria-disabled") === "true";
  }

  /** Whether `hit` is `element`, inside it, or inside one of its shadow trees. */
  function within(hit, element) {
    for (let node = hit; node; ) {
      if (node === element) return true;
      const root = node.getRootNode();
      node = node.parentElement ?? (root instanceof ShadowRoot ? root.host : null);
    }
    return false;
  }

  /** The part of `element` that is visible in the viewport, or null. */
  function visibleRect(element, opacity) {
    const box = element.getBoundingClientRect();
    if (box.width < MIN_SIZE || box.height < MIN_SIZE) return null;
    const style = getComputedStyle(element);
    if (style.visibility !== "visible") return null;
    // An opacity of 0 on the element or on any ancestor hides it.
    for (let node = element; node; node = node.parentElement ?? hostOf(node)) {
      let value = opacity.get(node);
      if (value === undefined) {
        value = Number.parseFloat(getComputedStyle(node).opacity);
        opacity.set(node, value);
      }
      if (value === 0) return null;
    }
    const x = Math.max(box.left, 0);
    const y = Math.max(box.top, 0);
    const width = Math.min(box.right, window.innerWidth) - x;
    const height = Math.min(box.bottom, window.innerHeight) - y;
    if (width < MIN_SIZE || height < MIN_SIZE) return null;
    // Something else drawn over the center means the element is covered.
    if (!uncovered(element, x + width / 2, y + height / 2)) return null;
    return {
      x: Math.round(x),
      y: Math.round(y),
      w: Math.round(width),
      h: Math.round(height),
    };
  }

  /** Whether `(x, y)` hits `element` (checking each enclosing shadow root). */
  function uncovered(element, x, y) {
    let target = element;
    while (target) {
      const root = target.getRootNode();
      const hit = typeof root.elementFromPoint === "function" ? root.elementFromPoint(x, y) : null;
      if (hit && !within(hit, target)) return false;
      target = root instanceof ShadowRoot ? root.host : null;
    }
    return true;
  }

  function hostOf(node) {
    const root = node.getRootNode();
    return root instanceof ShadowRoot ? root.host : null;
  }

  function isEditable(element) {
    if (element instanceof HTMLTextAreaElement || element.isContentEditable) return true;
    return element instanceof HTMLInputElement && EDITABLE_TYPES.has(element.type);
  }

  /** Whether this frame is on screen, judged from its element in the parent
   * page. Only same-origin frames can see that element; the top frame and
   * frames from other origins count as on screen. */
  function frameOnScreen() {
    for (let frame = window.frameElement; frame; frame = frame.ownerDocument.defaultView.frameElement) {
      const box = frame.getBoundingClientRect();
      const parent = frame.ownerDocument.defaultView;
      const style = getComputedStyle(frame);
      if (box.width < MIN_SIZE || box.height < MIN_SIZE) return false;
      if (box.right <= 0 || box.bottom <= 0 || box.left >= parent.innerWidth || box.top >= parent.innerHeight) {
        return false;
      }
      if (style.visibility !== "visible" || Number.parseFloat(style.opacity) === 0) return false;
    }
    return true;
  }

  /** Visible, enabled target elements in document order, with their rectangles. */
  function collect() {
    const opacity = new Map();
    const items = [];
    if (!frameOnScreen()) return items;
    for (const element of deep(document)) {
      if (element.id === HOST_ID) continue;
      if (!element.matches(SELECTOR) || isDisabled(element)) continue;
      const rect = visibleRect(element, opacity);
      if (rect) items.push({ element, rect });
    }
    return items;
  }

  function clear() {
    if (!overlay) return;
    overlay.remove();
    overlay = null;
    candidates = [];
    first = 0;
  }

  function clearAndReport(reason) {
    if (!overlay) return;
    clear();
    send({ v: VERSION, type: "cleared", reason });
  }

  function draw(start, count) {
    clear();
    const items = found.slice(0, count);
    const host = document.createElement("div");
    host.id = HOST_ID;
    host.style.cssText = HOST_STYLE;
    const root = host.attachShadow({ mode: "closed" });
    const fragment = document.createDocumentFragment();
    const labels = [];
    const shown = [];
    for (const item of items) {
      // Measure again: the page may have moved since `collect`.
      const rect = visibleRect(item.element, new Map());
      if (!rect) continue;
      const number = start + labels.length;
      const label = document.createElement("div");
      label.textContent = String(number);
      label.style.cssText = `${LABEL_STYLE}left:${rect.x}px;top:${rect.y}px;`;
      fragment.appendChild(label);
      labels.push({ n: number, ...rect });
      shown.push(item);
    }
    root.appendChild(fragment);
    document.documentElement.appendChild(host);
    overlay = host;
    candidates = shown;
    first = start;
    return labels;
  }

  /** Resolves after the next paint, or after a short wait in a hidden frame. */
  function painted() {
    return new Promise((resolve) => {
      const timeout = setTimeout(resolve, PAINT_TIMEOUT_MS);
      const frame = () =>
        requestAnimationFrame(() => {
          clearTimeout(timeout);
          resolve();
        });
      requestAnimationFrame(frame);
    });
  }

  function mouse(type, x, y) {
    return new MouseEvent(type, {
      bubbles: true,
      cancelable: true,
      composed: true,
      button: 0,
      clientX: x,
      clientY: y,
    });
  }

  function pointer(type, x, y) {
    return new PointerEvent(type, {
      bubbles: true,
      cancelable: true,
      composed: true,
      pointerId: 1,
      isPrimary: true,
      pointerType: "mouse",
      button: 0,
      clientX: x,
      clientY: y,
    });
  }

  /** Activates a numbered element the way a mouse click would. */
  function activate(number) {
    const item = candidates[number - first];
    if (!item) return { ok: false, code: "unknown" };
    const element = item.element;
    const rect = element.isConnected ? visibleRect(element, new Map()) : null;
    if (!rect) return { ok: false, code: "gone" };
    clear();
    const x = rect.x + rect.w / 2;
    const y = rect.y + rect.h / 2;
    element.dispatchEvent(pointer("pointerdown", x, y));
    element.dispatchEvent(mouse("mousedown", x, y));
    if (typeof element.focus === "function") element.focus({ preventScroll: true });
    element.dispatchEvent(pointer("pointerup", x, y));
    element.dispatchEvent(mouse("mouseup", x, y));
    if (!isEditable(element)) {
      if (element instanceof HTMLElement) element.click();
      else element.dispatchEvent(mouse("click", x, y));
    }
    return { ok: true };
  }

  chrome.runtime.onMessage.addListener((message, sender, reply) => {
    if (!message || message.v !== VERSION) return false;
    switch (message.type) {
      case "collect":
        try {
          found = collect();
          reply({ items: found.map((item) => item.rect) });
        } catch {
          found = [];
          reply({ items: [] });
        }
        return false;
      case "draw": {
        let labels;
        try {
          labels = draw(message.first, message.count);
        } catch {
          clear();
          labels = [];
        }
        painted().then(() => reply({ labels }));
        return true;
      }
      case "clear":
        clear();
        reply({});
        return false;
      case "activate":
        try {
          reply(activate(message.n));
        } catch {
          reply({ ok: false, code: "error" });
        }
        return false;
      default:
        return false;
    }
  });

  // Labels are positions on screen, so anything that moves the page ends them.
  window.addEventListener("scroll", () => clearAndReport("scroll"), {
    capture: true,
    passive: true,
  });
  window.addEventListener("resize", () => clearAndReport("resize"), { passive: true });
  window.addEventListener("pagehide", () => {
    clearAndReport("navigate");
    send({ v: VERSION, type: "unload" });
  });
  window.addEventListener("pageshow", (event) => {
    if (event.persisted) send({ v: VERSION, type: "hello" });
  });
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) clearAndReport("hide");
  });
  window.addEventListener(
    "keydown",
    (event) => {
      if (event.key === "Escape") clearAndReport("escape");
    },
    true,
  );
  // An updated or reloaded extension leaves this script without a service worker.
  setInterval(() => {
    try {
      chrome.runtime.getManifest();
    } catch {
      clear();
    }
  }, CONTEXT_CHECK_MS);

  send({ v: VERSION, type: "hello" });
})();
