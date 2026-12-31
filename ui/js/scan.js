// The DJ Set tab: find out what is in a mix and queue the tracks you like.

import { call } from "./api.js";
import { $, attempt, clock, el, image, pill, plural, put, show } from "./dom.js";
import { describeOptions, options } from "./download.js";
import { withSource } from "./source.js";

const RUNNING = new Set(["queued", "downloading", "scanning"]);
const LABEL = {
  queued: "Waiting for the previous scan…",
  downloading: "Fetching the audio…",
  completed: "Done",
  failed: "Failed",
  cancelled: "Stopped",
};

const scans = new Map();
/** Tracks the user does not want, by name, so the choice survives new results. */
const unwanted = new Set();
let current = null;
let drawn = "";

const nameOf = (scan, track) => `${scan.id}\n${track.artist}\n${track.title}`;

const view = {
  title: el("div", { class: "scan-title" }),
  badge: el("span"),
  status: el("span", { class: "hint grow" }),
  percent: el("span", { class: "hint mono" }),
  fill: el("div"),
  note: el("p", { class: "card-note", hidden: true }),
  error: el("p", { class: "card-error", hidden: true }),
  count: el("span", { class: "label" }),
  list: el("div", { class: "scan-tracks" }),
  queue: el("button", { class: "btn btn-primary btn-wide" }),
};
view.bar = el("div", { class: "progress" }, view.fill);
const every = (wanted) => () => {
  const scan = scans.get(current);
  for (const track of scan.tracks) unwanted[wanted ? "delete" : "add"](nameOf(scan, track));
  drawn = "";
  draw();
};
view.tracks = el(
  "div",
  { class: "stack-small", hidden: true },
  el(
    "div",
    { class: "row-between" },
    view.count,
    el(
      "div",
      { class: "row" },
      el("button", { class: "btn btn-small btn-ghost", onclick: every(true) }, "All"),
      el("button", { class: "btn btn-small btn-ghost", onclick: every(false) }, "None"),
    ),
  ),
  view.list,
  view.queue,
);
view.root = el(
  "div",
  { class: "scan" },
  el("div", { class: "row" }, view.badge, view.title),
  view.bar,
  el("div", { class: "row-between" }, view.status, view.percent),
  view.note,
  view.error,
  view.tracks,
);

function trackRow(scan, track, index) {
  const name = nameOf(scan, track);
  const box = el("input", { type: "checkbox", checked: !unwanted.has(name) });
  box.addEventListener("change", () => {
    unwanted[box.checked ? "delete" : "add"](name);
    drawQueueButton();
  });
  const art = el("div", { class: "thumb" }, track.thumbnail ? image(track.thumbnail) : null);
  return el(
    "div",
    { class: "scan-track" },
    el(
      "label",
      {},
      box,
      el("span", { class: "scan-time mono", title: `until ${clock(track.end)}` }, clock(track.start)),
      art,
      el("div", { class: "scan-name" }, el("div", {}, track.title), el("div", {}, track.artist)),
    ),
    el(
      "button",
      {
        class: "btn btn-small btn-ghost",
        title: "Look it up on YouTube",
        onclick: () => attempt(() => call("open_scan_track", { id: scan.id, track: index })),
      },
      "▶",
    ),
  );
}

const chosen = (scan) => scan.tracks.flatMap((t, i) => (unwanted.has(nameOf(scan, t)) ? [] : [i]));

function drawQueueButton() {
  const scan = scans.get(current);
  const running = RUNNING.has(scan.status);
  const count = chosen(scan).length;
  put(view.queue, "disabled", running || count === 0);
  const text = running ? "You can queue these when the scan is done" : `↓ Queue ${plural(count, "track")} · ${describeOptions()}`;
  put(view.queue, "textContent", text);
}

function statusText(scan) {
  if (scan.status !== "scanning") return LABEL[scan.status];
  const left = scan.eta > 90 ? `, about ${Math.round(scan.eta / 60)} min left` : scan.eta > 5 ? `, about ${Math.round(scan.eta / 10) * 10 || 10} s left` : "";
  const what = scan.chunks_done >= scan.chunks_total ? "Taking a second look" : `Listening: part ${scan.chunks_done} of ${scan.chunks_total}`;
  return what + left;
}

function draw() {
  const scan = scans.get(current);
  const running = Boolean(scan && RUNNING.has(scan.status));
  put($("#scan-start"), "textContent", running ? "■ Stop" : "◎ Scan set");
  $("#scan-start").classList.toggle("btn-primary", !running);
  put($("#scan-start"), "disabled", !running && !$("#scan-url").value.trim());
  show($("#scan-clear"), Boolean(scan) && !running);
  if (!scan) return $("#scan").replaceChildren();
  if (!view.root.isConnected) $("#scan").replaceChildren(view.root);

  view.badge.replaceChildren(pill(scan.platform));
  put(view.title, "textContent", scan.title ?? "");
  put(view.status, "textContent", statusText(scan));
  put(view.percent, "textContent", running ? `${Math.round(scan.progress)}%` : "");
  view.fill.style.transform = `scaleX(${scan.progress / 100})`;
  view.bar.dataset.state = { completed: "good", failed: "bad", cancelled: "muted" }[scan.status] ?? "";
  show(view.note, Boolean(scan.note));
  put(view.note, "textContent", scan.note ?? "");
  const nothing = scan.status === "completed" && !scan.tracks.length ? "Shazam did not recognise anything in this set." : null;
  show(view.error, Boolean(scan.error ?? nothing));
  put(view.error, "textContent", scan.error ?? nothing ?? "");

  show(view.tracks, scan.tracks.length > 0);
  put(view.count, "textContent", plural(scan.tracks.length, "track"));
  // Redraw the list only if there is something new in it.
  const contents = JSON.stringify([scan.id, scan.tracks]);
  if (contents !== drawn) {
    drawn = contents;
    const top = view.list.scrollTop;
    view.list.replaceChildren(...scan.tracks.map((track, index) => trackRow(scan, track, index)));
    view.list.scrollTop = top;
  }
  drawQueueButton();
}

export function updateScans(changed, removed = []) {
  removed.forEach((id) => scans.delete(id));
  for (const scan of changed) scans.set(scan.id, scan);
  if (!scans.has(current)) current = Math.max(...scans.keys(), 0) || null;
  draw();
}

/** Is a set being scanned? */
export const scanning = () => [...scans.values()].some((scan) => RUNNING.has(scan.status));

export function startScan() {
  const url = $("#scan-url");
  const chunk = $("#scan-chunk");
  const onChunk = () => put($("#scan-chunk-value"), "textContent", `${chunk.value}s`);
  chunk.value = localStorage.getItem("crate-chunk") ?? 60;
  onChunk();
  chunk.addEventListener("input", onChunk);
  chunk.addEventListener("change", () => localStorage.setItem("crate-chunk", chunk.value));
  url.addEventListener("input", draw);

  $("#scan-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    const scan = scans.get(current);
    if (scan && RUNNING.has(scan.status)) {
      await attempt(() => call("cancel_scan", { id: scan.id }));
      return;
    }
    const id = await attempt(() => call("start_scan", { url: url.value.trim(), chunkSeconds: Number(chunk.value) }));
    if (!id) return;
    // One set on screen at a time.
    for (const old of scans.keys()) if (old !== id) call("remove_scan", { id: old }).catch(() => {});
    current = id;
    draw();
  });
  $("#scan-clear").addEventListener("click", () => attempt(() => call("remove_scan", { id: current })));
  view.queue.addEventListener("click", async () => {
    const scan = scans.get(current);
    const tracks = chosen(scan);
    // The tracks of a set belong together, in a folder with its name.
    const queue = (from) => call("queue_scan", { id: scan.id, tracks, options: options(from, scan.title ?? "") });
    await attempt(() => withSource(queue), view.queue);
    if (scans.has(current)) drawQueueButton();
  });
  for (const id of ["#format", "#bitrates"]) $(id).addEventListener("click", () => setTimeout(draw));
  $("#format").addEventListener("change", draw);
}
