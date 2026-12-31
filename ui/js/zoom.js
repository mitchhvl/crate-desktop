// Zooming the way a browser does it: small steps, smooth on a trackpad, and whatever you
// are looking at stays where it is. The level is kept for the next time.

import { call } from "./api.js";
import { $, $$, put } from "./dom.js";
import { state } from "./state.js";

const LEVELS = [0.5, 0.67, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2];
const [LEAST, MOST] = [LEVELS[0], LEVELS.at(-1)];
/** Everything that scrolls, with what is in it. */
const SCROLLERS = {
  "html": ".panel, .card",
  ".panel": "[data-panel]:not([hidden]) > *",
  ".cards": ".card",
  ".track-list": ".track",
  ".scan-tracks": ".scan-track",
};

/** What the user wants, and what the window shows. */
let level = 1;
let applied = 1;
let busy = false;
let pointer = null;

const areaOf = (box) =>
  box === document.documentElement ? new DOMRect(0, 0, innerWidth, innerHeight) : box.getBoundingClientRect();

/** Note for everything that scrolls which part of it is where. */
function remember() {
  const places = [];
  for (const [selector, items] of Object.entries(SCROLLERS)) {
    for (const box of $$(selector, document)) {
      const area = areaOf(box);
      const { x, y } = pointer ?? { x: -1, y: -1 };
      const under = x >= area.left && x <= area.right && y >= area.top && y <= area.bottom;
      // Without a pointer to go by, hold on to what is at the top.
      if (!under && box.scrollTop <= 0) continue;
      const line = under ? y : area.top;
      const item = $$(items, box).find((node) => node.getBoundingClientRect().bottom > line);
      if (!item) continue;
      const rect = item.getBoundingClientRect();
      places.push({ box, item, y: under ? y : null, share: (line - rect.top) / Math.max(1, rect.height) });
    }
  }
  return places;
}

/** Put everything back, now that a pixel is `ratio` times what it was. */
function restore(places, ratio) {
  for (const { box, item, y, share } of places) {
    const rect = item.getBoundingClientRect();
    const line = y === null ? areaOf(box).top : y * ratio;
    box.scrollTop += rect.top + share * rect.height - line;
  }
}

/** Runs `action` once the page has its new size, right before it is drawn. */
function whenResized(action) {
  return new Promise((done) => {
    const finish = () => {
      removeEventListener("resize", finish);
      clearTimeout(timer);
      action();
      done();
    };
    const timer = setTimeout(finish, 250);
    addEventListener("resize", finish);
  });
}

async function apply() {
  if (busy) return;
  busy = true;
  try {
    // Only the last level counts when they come in faster than the window can follow.
    while (applied !== level) {
      const next = level;
      const places = remember();
      const ready = whenResized(() => restore(places, applied / next));
      await call("plugin:webview|set_webview_zoom", { value: next });
      await ready;
      applied = next;
    }
  } finally {
    busy = false;
  }
}

function save() {
  call("update_settings", { patch: { zoom: level } })
    .then((settings) => (state.settings = settings))
    .catch(() => {});
}

function announce() {
  const text = `${Math.round(level * 100)}%`;
  put($("#zoom-value"), "textContent", text);
  const note = $("#zoom-note");
  put(note, "textContent", text);
  note.classList.add("visible");
  clearTimeout(announce.timer);
  announce.timer = setTimeout(() => note.classList.remove("visible"), 900);
}

function zoomTo(wanted) {
  const next = Math.round(Math.min(MOST, Math.max(LEAST, wanted)) * 100) / 100;
  announce();
  if (next === level) return;
  level = next;
  announce();
  apply().catch(() => {});
  clearTimeout(save.timer);
  save.timer = setTimeout(save, 400);
}

/** One step up (1) or down (-1), or back to normal (0). */
function step(direction) {
  if (direction === 0) return zoomTo(1);
  const next =
    direction > 0 ? LEVELS.find((l) => l > level + 0.005) : LEVELS.findLast((l) => l < level - 0.005);
  zoomTo(next ?? level);
}

export function startZoom(saved) {
  level = applied = saved;
  put($("#zoom-value"), "textContent", `${Math.round(level * 100)}%`);

  addEventListener("keydown", (event) => {
    if (!(event.metaKey || event.ctrlKey) || event.altKey) return;
    const direction = { "+": 1, "=": 1, "-": -1, "_": -1, 0: 0 }[event.key];
    if (direction === undefined) return;
    event.preventDefault();
    pointer = null;
    step(direction);
  });

  // A mouse wheel moves in leaps and a trackpad in tiny bits; both should feel the same.
  const wheel = (event) => {
    if (!event.ctrlKey && !event.metaKey) return;
    event.preventDefault();
    const lines = event.deltaMode === 1 ? 16 : 1;
    const distance = Math.max(-120, Math.min(120, event.deltaY * lines));
    pointer = { x: event.clientX, y: event.clientY };
    zoomTo(level * Math.exp(-distance * (Math.abs(distance) < 40 ? 0.006 : 0.0009)));
  };
  addEventListener("wheel", wheel, { passive: false });

  // Pinching on a Mac.
  let from = 1;
  addEventListener("gesturestart", (event) => {
    event.preventDefault();
    from = level;
  });
  addEventListener("gesturechange", (event) => {
    event.preventDefault();
    pointer = { x: event.clientX, y: event.clientY };
    zoomTo(from * event.scale);
  });
  addEventListener("gestureend", (event) => {
    event.preventDefault();
    // Nobody can stop at exactly 100% by hand.
    if (Math.abs(level - 1) < 0.04) zoomTo(1);
  });

  $("#zoom").addEventListener("click", (event) => {
    const button = event.target.closest("[data-zoom]");
    if (!button) return;
    pointer = null;
    step(Number(button.dataset.zoom));
  });
}
