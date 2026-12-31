// All playlists in one go: which ones go along, how far Crate is, and the tracks it is not
// sure about.

import { call } from "./api.js";
import { cards, count, isRunning, offerRow, offerText } from "./copies.js";
import { $, $$, attempt, confirmed, el, pill, plural, put, show, small, PLATFORMS } from "./dom.js";
import { searchesTidal, set, signedIn, state } from "./state.js";

export const SERVICES = ["spotify", "tidal", "deezer", "youtube_music", "soundcloud"];

let signIn = () => null;
let visible = false;

/** What to know before copying to these services. */
export function warnings(to) {
  const slow = "YouTube Music takes about a second per track the first time. You can stop at any moment; the next sync goes on from there.";
  const parts = [
    to.includes("tidal") && !searchesTidal() && ["To find songs there, TIDAL has to let Crate search. ", signIn("tidal", "Switch that on first"), "."],
    to.includes("soundcloud") && ["On SoundCloud, Crate only adds to playlists it made itself."],
    to.includes("youtube_music") && [slow],
  ].filter(Boolean);
  return parts.flatMap((part, n) => (n ? [" ", ...part] : part));
}

// ---- Which playlists ----

/** What Crate would do for the services that are chosen: `lists` is null as long as it is not known. */
let outlook = { key: "", lists: null, busy: false, error: null };
/** The services the user ticked. */
let wanted = new Set(["tidal"]);
/** Playlists that stay out of it, by address, and the ones that have been in the list before. */
const leftOut = new Set();
const seen = new Set();
let plans = [];

const source = () => $("#all-from").value;
const targets = () => SERVICES.filter((service) => service !== source() && wanted.has(service) && signedIn(service));
const bothWays = () => $("#all-both").checked;
const order = (out) => ({ from: source(), to: targets(), both_ways: bothWays(), left_out: out, new_ones: $("#all-new").checked });

/** Nothing happens with a playlist that has nothing in it, unless the other one does. */
const isEmpty = ({ tracks, targets: all }) => tracks === 0 && !(bothWays() && all.some((target) => target.kind !== "new"));
const chosen = () => (outlook.lists ?? []).filter((list) => !leftOut.has(list.place.url) && !isEmpty(list));

function drawTargets() {
  const nodes = SERVICES.filter((service) => service !== source()).map((service) => {
    const ready = signedIn(service);
    const box = el("input", { type: "checkbox", value: service, checked: ready && wanted.has(service), disabled: !ready });
    return ready
      ? el("label", { class: "check" }, box, PLATFORMS[service])
      : el("span", { class: "check muted" }, box, PLATFORMS[service], signIn(service));
  });
  const now = JSON.stringify([source(), SERVICES.map(signedIn), [...wanted].sort()]);
  if ($("#all-to").dataset.now === now) return;
  $("#all-to").dataset.now = now;
  $("#all-to").replaceChildren(...nodes);
}

/** Draw the form, and find out what there is to choose from. */
export function drawEverything(shown = visible) {
  visible = shown;
  if (!state.accounts || !visible) return;
  const from = source();
  const ready = signedIn(from);
  drawTargets();
  $("#all-from-hint").replaceChildren(...(ready ? [] : [signIn(from), ` to see your playlists on ${PLATFORMS[from]}.`]));
  const to = targets();
  $("#all-to-hint").replaceChildren(...warnings(bothWays() && ready ? [...to, from] : to));
  if (ready && to.length) return look();
  outlook = { key: "", lists: null, busy: false, error: null };
  drawLists();
}

async function look() {
  const key = JSON.stringify([source(), targets(), bothWays()]);
  if (outlook.key === key) return;
  const mine = (outlook = { key, lists: outlook.lists, busy: true, error: null });
  drawLists();
  const answer = await call("forecast", { order: order([]) }).then((lists) => [lists], (error) => [null, error.message]);
  // The user may have chosen something else in the meantime.
  if (mine === outlook) foresee(...answer);
}

/** This is what there is to choose from. */
export function foresee(lists, error = null) {
  Object.assign(outlook, { lists, error, busy: false });
  // What the user left out the last time, stays out.
  for (const { place } of lists ?? []) {
    if (!seen.has(place.url) && plans.some((plan) => plan.left_out.includes(place.url))) leftOut.add(place.url);
    seen.add(place.url);
  }
  drawLists();
}

/** Something has changed, so ask again. */
export function lookAgain() {
  outlook.key = "";
  drawEverything();
}

const KINDS = [
  ["new", "new on"],
  ["same_name", "same name on"],
  ["paired", "copied before to"],
];

function listRow(list) {
  const { place, tracks, targets: all } = list;
  const empty = isEmpty(list);
  const box = el("input", { type: "checkbox", checked: !empty && !leftOut.has(place.url), disabled: empty });
  box.addEventListener("change", () => {
    leftOut[box.checked ? "delete" : "add"](place.url);
    drawStart();
  });
  const what = KINDS.map(([kind, words]) => {
    const names = all.filter((target) => target.kind === kind).map((target) => PLATFORMS[target.service]);
    return names.length ? `${words} ${names.join(" and ")}` : null;
  });
  const facts = empty ? ["empty"] : [typeof tracks === "number" && plural(tracks, "track"), ...what];
  return el(
    "div",
    { class: "scan-track", "data-url": place.url },
    el(
      "label",
      {},
      box,
      el(
        "div",
        { class: "scan-name" },
        el("div", {}, place.title ?? "Playlist"),
        el("div", {}, facts.filter(Boolean).join(" · ")),
      ),
    ),
    place.service === source() ? null : pill(place.service),
  );
}

function drawLists() {
  const { lists, busy, error } = outlook;
  show($("#all-lists"), Boolean(lists?.length));
  if (!busy && lists) $("#all-rows").replaceChildren(...lists.map(listRow));
  show($("#all-tools"), (lists?.length ?? 0) > 7);
  filter();
  const joins = lists?.some((list) => list.targets.some((target) => target.kind === "same_name"));
  const again = el("button", { class: "link", type: "button", onclick: lookAgain }, "Look again");
  const hint = $("#all-hint");
  if (error) hint.replaceChildren(error, " ", again);
  else if (busy) hint.replaceChildren("Looking up your playlists…");
  else if (!lists) hint.replaceChildren(signedIn(source()) ? "Tick the services your playlists should go to." : "");
  else if (!lists.length) hint.replaceChildren(`You made no playlists on ${PLATFORMS[source()]} yet. `, again);
  else {
    const text = joins ? "Where a playlist has the same name on both sides, Crate puts the two together. " : "";
    hint.replaceChildren(`${text}Liked songs and playlists of others are not in this list; those you can copy one at a time. `, again);
  }
  drawStart();
}

/** Only show what the user is looking for. */
function filter() {
  const words = $("#all-tools").hidden ? "" : $("#all-filter").value.trim().toLowerCase();
  for (const row of $("#all-rows").children) show(row, !words || row.textContent.toLowerCase().includes(words));
}

function tick(on) {
  for (const row of $("#all-rows").children) {
    const box = $("input", row);
    if (row.hidden || box.disabled) continue;
    box.checked = on;
    leftOut[on ? "delete" : "add"](row.dataset.url);
  }
  drawStart();
}

function drawStart() {
  const n = chosen().length;
  const button = $("#all-start");
  put(button, "textContent", syncing() ? "Syncing…" : n ? `⇄ Sync ${plural(n, "playlist")}` : "⇄ Sync playlists");
  put(button, "disabled", syncing() || outlook.busy || !n);
}

function remember() {
  const choice = { from: source(), to: [...wanted], both: bothWays(), later: $("#all-new").checked };
  localStorage.setItem("crate-sync", JSON.stringify(choice));
}

async function start(event) {
  event.preventDefault();
  const picked = new Set(chosen().map((list) => list.place.url));
  // An empty one that gets its first tracks later on can come along.
  const out = outlook.lists.filter((list) => !picked.has(list.place.url) && !isEmpty(list)).map((list) => list.place.url);
  await attempt(() => call("sync_everything", { order: order(out) }), $("#all-start"));
  drawStart();
}

// ---- How it goes ----

let round = null;
/** The tracks Crate is not sure about, while the user goes through them. */
let checks = null;

/** Is Crate working on it? */
export const syncing = () => Boolean(round?.running);
const ours = () => [...cards.values()].filter((card) => card.view.round);
const nameOf = ({ from, service }) => `${from.title ?? "Playlist"} → ${PLATFORMS[service]}`;

function heading(open) {
  const { running, stopped, done, total, added, made, problems } = round;
  if (running) return "Syncing your playlists";
  if (stopped) return "Stopped";
  if (problems.length || done < total) return "Not everything could be synced";
  if (open) return "Synced, with some tracks to check";
  return added || made ? "Your playlists are synced" : "Everything is up to date";
}

export function drawRound() {
  show($("#round"), Boolean(round));
  if (!round) return;
  const { running, stopped, done, total, unchanged, added, made, problems } = round;
  const all = ours();
  const settled = all.filter((card) => !isRunning(card.view));
  const sum = (state) => settled.reduce((n, card) => n + count(card.view, state), 0);
  const [open, missing, failed] = [sum("doubtful"), sum("missing"), sum("failed")];

  put($("#round-title"), "textContent", heading(open));
  show($("#round-bar"), running);
  $("#round-fill").style.transform = `scaleX(${total ? done / total : 0})`;
  const facts = [
    running && total && `${done} of ${plural(total, "playlist")}`,
    made && plural(made, "new playlist"),
    added && `${plural(added, "track")} added`,
    unchanged && `${unchanged} unchanged`,
    missing && `${missing} not found`,
    failed && `${failed} failed`,
    open && `${open} to check`,
  ].filter(Boolean);
  const lines = [facts.join(" · ")];
  if (running && !total) lines.push("Looking what has changed…");
  for (const { view, describe } of all) if (isRunning(view)) lines.push(`${nameOf(view)}: ${describe()}`);
  if (!running && (stopped || done < total)) lines.push("The next sync goes on where this one ended.");
  put($("#round-status"), "textContent", lines.filter(Boolean).join("\n"));
  put($("#round-problems"), "textContent", problems.join("\n"));
  show($("#round-problems"), problems.length > 0);

  show($("#round-stop"), running);
  show($("#round-close"), !running && !checks);
  show($("#round-toggle"), settled.length > 0 && !checks);
  put($("#round-toggle"), "textContent", $("#round-copies").hidden ? `Show playlists (${settled.length})` : "Hide playlists");
  if (!settled.length) show($("#round-copies"), false);
  show($("#round-go"), Boolean(checks) || open > 0);
  show($("#round-later"), Boolean(checks));
  if (!checks) put($("#round-go"), "textContent", `Check ${plural(open, "track")}`);
}

export function updateRound(view) {
  const before = round;
  round = view;
  if (!view) closeChecks();
  drawRound();
  if (view && !before) $("#round").scrollIntoView({ block: "nearest" });
  if (Boolean(before?.running) !== syncing()) {
    set("round", view);
    // What was new is there now.
    if (syncing()) drawStart();
    else lookAgain();
  }
}

// ---- What Crate is not sure about ----

function closeChecks() {
  checks = null;
  $("#round-tracks").replaceChildren();
  show($("#round-check"), false);
}

async function openChecks() {
  const found = [];
  for (const card of ours()) {
    if (isRunning(card.view) || !count(card.view, "doubtful")) continue;
    const { turn } = card;
    for (const row of await card.peek()) {
      if (row.state === "doubtful" && row.offer) found.push({ card, turn, row, on: false });
    }
  }
  checks = found;
  let last = "";
  const nodes = found.flatMap((item) => {
    const { view } = item.card;
    const target = PLATFORMS[item.row.back ? view.from.service : view.service];
    item.box = el("input", { type: "checkbox" });
    item.box.addEventListener("change", () => {
      item.on = item.box.checked;
      drawChecks();
    });
    const offer = el("div", { class: "offer" }, offerText(item.row.offer, target));
    const name = `${view.from.title ?? "Playlist"} → ${target}`;
    const head = name === last ? [] : [el("div", { class: "copy-list" }, name)];
    last = name;
    return [...head, offerRow(item.row, target, item.box, offer)];
  });
  $("#round-tracks").replaceChildren(...nodes);
  show($("#round-copies"), false);
  show($("#round-check"), true);
  drawChecks();
  drawRound();
}

function drawChecks() {
  const n = checks.filter((item) => item.on).length;
  const rest = checks.length - n;
  const text = !n ? `Leave ${plural(rest, "track")} out` : rest ? `Add ${n}, leave ${rest} out` : `Add ${plural(n, "track")}`;
  put($("#round-go"), "textContent", text);
}

function tickChecks(on) {
  for (const item of checks) [item.on, item.box.checked] = [on, on];
  drawChecks();
}

async function decide() {
  const answers = new Map();
  for (const { card, turn, row, on } of checks) {
    // Somebody may have dealt with it on its own card.
    if (card.turn !== turn || !card.node.isConnected) continue;
    if (!answers.has(card)) answers.set(card, []);
    if (on) answers.get(card).push(row.index);
  }
  for (const [card, picked] of answers) {
    const sure = (await card.peek()).filter((row) => row.state === "found").map((row) => row.index);
    await call("confirm_copy", { id: card.id, chosen: [...picked, ...sure] });
  }
}

async function go() {
  const button = $("#round-go");
  if (!checks) return attempt(openChecks, button);
  await attempt(decide, button);
  closeChecks();
  drawRound();
}

async function close() {
  const open = ours().reduce((n, card) => n + count(card.view, "doubtful"), 0);
  const text = `You did not check ${plural(open, "track")} yet. Crate asks again the next time it syncs.`;
  if (open && !(await confirmed("Close this overview?", text, "Close"))) return;
  await attempt(() => call("close_round"), $("#round-close"));
}

/** These are kept the same, also when there is something new. */
export function updatePlans(changed) {
  plans = changed;
}

export function startRound(signInLink) {
  signIn = signInLink;
  const saved = JSON.parse(localStorage.getItem("crate-sync") ?? "{}");
  $("#all-from").replaceChildren(...SERVICES.map((service) => el("option", { value: service }, PLATFORMS[service])));
  $("#all-from").value = SERVICES.includes(saved.from) ? saved.from : "spotify";
  wanted = new Set(saved.to ?? ["tidal"]);
  $("#all-both").checked = saved.both ?? false;
  $("#all-new").checked = saved.later ?? true;

  const changed = () => {
    remember();
    drawEverything();
  };
  for (const id of ["#all-from", "#all-both", "#all-new"]) $(id).addEventListener("change", changed);
  $("#all-to").addEventListener("change", ({ target }) => {
    wanted[target.checked ? "add" : "delete"](target.value);
    changed();
  });
  $("#all-filter").addEventListener("input", filter);
  $("#all-tools").append(small("All", () => tick(true)), small("None", () => tick(false)));
  $("#all-form").addEventListener("submit", start);

  $("#round-tools").append(small("Tick all", () => tickChecks(true)), small("None", () => tickChecks(false)));
  $("#round-go").addEventListener("click", go);
  $("#round-later").addEventListener("click", () => (closeChecks(), drawRound()));
  $("#round-stop").addEventListener("click", () => attempt(() => call("cancel_round"), $("#round-stop")));
  $("#round-close").addEventListener("click", close);
  $("#round-toggle").addEventListener("click", () => {
    show($("#round-copies"), $("#round-copies").hidden);
    drawRound();
  });
}
