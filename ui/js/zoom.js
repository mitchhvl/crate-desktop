// Zooming the way a browser does it: small steps, smooth on a trackpad, and whatever you
// are looking at stays where it is. The level is kept for the next time.

import { call } from "./api.js";
import { $, $$, put } from "./dom.js";
import { state } from "./state.js";

const LEVELS = [0.5, 0.67, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2];
const [LEAST, MOST] = [LEVELS[0], LEVELS.at(-1)];
/** Everything that scrolls, with what is in it. */
const SCROLLERS = {
  ".panel": "[data-panel]:not([hidden]) > *",
  ".cards": ".card",
  ".track-list": ".track",
  ".scan-tracks": ".scan-track",
};

/** What the user wants, and what the window shows. */
let level = 1;
let applied = 1;
let busy = false;
/** Tells where the user is pointing right now, if anywhere. */
let pointer = () => null;

/** What moves when you scroll in this list. In a narrow window, that is the page as a whole. */
const scrollerOf = (list) =>
  list.matches(".panel, .cards") && getComputedStyle($("#cards")).overflowY === "visible"
    ? document.scrollingElement
    : list;

const areaOf = (box) =>
  box === document.scrollingElement ? new DOMRect(0, 0, innerWidth, innerHeight) : box.getBoundingClientRect();

const holds = (area, { x, y }) => x >= area.left && x <= area.right && y >= area.top && y <= area.bottom;

/** Note for every list which part of it is where. */
function remember() {
  const places = [];
  const at = pointer();
  for (const [selector, items] of Object.entries(SCROLLERS)) {
    for (const list of $$(selector, document)) {
      const box = scrollerOf(list);
      const area = areaOf(box);
      const under = at !== null && holds(area, at) && holds(list.getBoundingClientRect(), at);
      // Without a pointer to go by, hold on to what is at the top.
      if (!under && box.scrollTop <= 0) continue;
      const line = under ? at.y : area.top;
      const item = $$(items, list).find((node) => node.getBoundingClientRect().bottom > line);
      if (!item) continue;
      const rect = item.getBoundingClientRect();
      // On a page that scrolls as a whole, the queue can still be far below.
      if (rect.top > line + 100) continue;
      // The pointer stays at the same part of the window, whatever the size of a pixel.
      places.push({ list, item, y: under ? at.y / innerHeight : null, share: (line - rect.top) / Math.max(1, rect.height) });
    }
  }
  // The layout can change, after which one page scrolls what were two lists. Then the last
  // one counts: what the user points at, or else the queue.
  return places.sort((a, b) => (a.y !== null) - (b.y !== null));
}

/** Put everything back, now that the page has another size. */
function restore(places) {
  for (const { list, item, y, share } of places) {
    if (!item.isConnected) continue;
    const box = scrollerOf(list);
    const rect = item.getBoundingClientRect();
    const line = y === null ? areaOf(box).top : y * innerHeight;
    box.scrollTop += rect.top + share * rect.height - line;
  }
}

/** Show everything at another level. Done once the page has its new size, right before it is drawn. */
async function show(next) {
  const ratio = applied / next;
  const width = innerWidth * ratio;
  // Sizes are in whole pixels.
  const fits = () => Math.abs(innerWidth - width) <= 1 + ratio;
  let look;
  // This can also be about the step before, so go by the size.
  const resized = new Promise((done) => addEventListener("resize", (look = () => fits() && done())));
  const answered = async () => {
    await call("plugin:webview|set_webview_zoom", { value: next });
    // A window that is out of sight does not tell that its size has changed. And if the user
    // resizes the window meanwhile, it never gets the size that was expected.
    if (!fits()) await new Promise((done) => setTimeout(done, 250));
  };
  try {
    await Promise.race([resized, answered()]);
  } finally {
    removeEventListener("resize", look);
  }
}

async function apply() {
  if (busy) return;
  busy = true;
  try {
    // Only the last level counts when they come in faster than the window can follow.
    while (applied !== level) {
      const next = level;
      const places = remember();
      await show(next);
      restore(places);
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
    pointer = () => null;
    step(direction);
  });

  const follow = (event) => {
    const [x, y] = [event.clientX / innerWidth, event.clientY / innerHeight];
    pointer = () => ({ x: x * innerWidth, y: y * innerHeight });
  };

  // A mouse wheel moves in leaps and a trackpad in tiny bits; both should feel the same.
  const wheel = (event) => {
    if (!event.ctrlKey && !event.metaKey) return;
    event.preventDefault();
    const lines = event.deltaMode === 1 ? 16 : 1;
    const distance = Math.max(-120, Math.min(120, event.deltaY * lines));
    follow(event);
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
    follow(event);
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
    // The button stays where it is, to be pressed again.
    pointer = () => {
      const { x, y, width, height } = button.getBoundingClientRect();
      return { x: x + width / 2, y: y + height / 2 };
    };
    step(Number(button.dataset.zoom));
  });
}
