// Test fixture shared by the pages: it reports each element's rectangle and
// every click, focus or pointerdown to the test's local server. `data-hidden`
// marks elements the page expects Dilo not to label.
(() => {
  "use strict";

  const page = document.documentElement.dataset.page;
  const report = (body) =>
    fetch("/report", { method: "POST", body: JSON.stringify({ page, ...body }) });

  // The first button's row depends on the page name, so frames differ.
  const first = document.querySelector('[data-id="f-btn"]');
  if (first) {
    const base = 10 + 15 * page.length;
    first.style.top = `${base}px`;
    document.querySelector('[data-id="f-link"]').style.top = `${base + 50}px`;
    document.querySelector('[data-id="f-in"]').style.top = `${base + 100}px`;
  }

  const listen = (root) => {
    root.addEventListener("click", (event) => {
      const target = event.target.closest("[data-id]");
      if (target) report({ event: "click", id: target.dataset.id });
    });
    root.addEventListener("focus", (event) => {
      const target = event.target.closest("[data-id]");
      if (target) report({ event: "focus", id: target.dataset.id });
    }, true);
    root.addEventListener("pointerdown", (event) => {
      const target = event.target.closest("[data-id]");
      if (target) report({ event: "pointerdown", id: target.dataset.id });
    });
  };
  listen(document);
  const extra = window.fixtureExtra ? window.fixtureExtra(listen) : [];

  // Report when Dilo's label overlay enters or leaves this document.
  let overlayShown = false;
  const checkOverlay = () => {
    const shown = document.getElementById("dilo-labels-host") !== null;
    if (shown === overlayShown) return;
    overlayShown = shown;
    report({ event: "overlay", id: shown ? "shown" : "hidden" });
  };
  new MutationObserver(checkOverlay).observe(document.documentElement, {
    childList: true,
  });

  const rect = (element) => {
    const box = element.getBoundingClientRect();
    return {
      id: element.dataset.id,
      x: box.left,
      y: box.top,
      w: box.width,
      h: box.height,
      visible: element.dataset.hidden !== "1",
    };
  };
  const elements = [...document.querySelectorAll("[data-id]"), ...extra].map(rect);
  report({ elements });
})();
