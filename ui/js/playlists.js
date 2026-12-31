// The Playlists tab: bring playlists from one service to another, all of them or just one,
// and keep them the same later on.

import { call } from "./api.js";
import { follow } from "./copies.js";
import { $, $$, arrows, attempt, choose, confirmed, el, pill, plural, put, show, small, PLATFORMS } from "./dom.js";
import { LIKED } from "./download.js";
import { drawEverything, drawRound, lookAgain, startRound, syncing, updatePlans, warnings, SERVICES } from "./round.js";
import { on, signedIn, state } from "./state.js";

// ---- What the user has ----

/** "tidal own" → what is known about that shelf so far. */
const shelves = new Map();
const owners = {};

function shelf(service, name) {
  const key = `${service} ${name}`;
  if (!shelves.has(key)) {
    shelves.set(key, { entries: [], done: false, error: null });
    load(service, name, shelves.get(key));
  }
  return shelves.get(key);
}

async function load(source, name, known) {
  try {
    // There is an end to it, also if a service keeps sending us on.
    for (let page = 0, cursor = null; page < 60 && (page === 0 || cursor); page += 1) {
      const part = await call("shelf", { source, shelf: name, cursor });
      known.entries.push(...part.entries);
      cursor = part.next;
    }
  } catch (error) {
    known.error = error.message;
  }
  known.done = true;
  drawForm();
}

function forget(service) {
  for (const key of shelves.keys()) if (key.startsWith(`${service} `)) shelves.delete(key);
}

// ---- The form ----

let pairs = [];
let openAccounts = () => {};
let visible = false;
/** "all" playlists, or "one" of them. */
let mode = localStorage.getItem("crate-copy-mode") === "one" ? "one" : "all";

const from = () => $("#copy-from").value;
const to = () => $("#copy-to").value;
const link = () => (from() === "link" ? $("#copy-link").value.trim() : $("#copy-from-list").value);

const signIn = (service, text = "Sign in") => {
  const tab = service === "youtube_music" ? "youtube" : service;
  return el("button", { class: "link", type: "button", onclick: () => openAccounts(tab) }, text);
};

/** Fill a menu with playlists and keep what was chosen in it. */
function fill(select, first, entries, extra) {
  const chosen = select.value;
  const seen = new Set();
  const options = [...entries, ...(extra ? [extra] : [])].flatMap(({ url, title, tracks }) => {
    if (!url || seen.has(url)) return [];
    seen.add(url);
    return [el("option", { value: url }, tracks ? `${title} (${tracks})` : title)];
  });
  const contents = JSON.stringify([first, ...options.map((o) => [o.value, o.textContent])]);
  if (select.dataset.contents !== contents) {
    select.dataset.contents = contents;
    select.replaceChildren(el("option", { value: "" }, first), ...options);
    if (seen.has(chosen)) select.value = chosen;
  }
}

/** What is to be copied: all playlists or one? */
function setMode(next) {
  mode = next;
  localStorage.setItem("crate-copy-mode", mode);
  choose($$("#copy-mode button"), $(`#copy-mode [data-mode=${mode}]`), "aria-checked");
  show($("#all-form"), mode === "all");
  show($("#copy-form"), mode === "one");
  draw();
}

function draw() {
  drawEverything(visible && mode === "all");
  drawForm();
}

function drawForm() {
  if (!state.accounts || !visible || mode !== "one") return;
  const byLink = from() === "link";
  show($("#copy-link"), byLink);
  show($("#copy-from-list"), !byLink);
  let hint = ["Any playlist you can open, also of somebody else."];
  if (!byLink) {
    const ready = signedIn(from());
    const known = ready ? shelf(from(), "playlists") : { entries: [], done: true };
    const own = ready && LIKED[from()] ? [LIKED[from()]] : [];
    fill($("#copy-from-list"), known.done ? "Choose a playlist…" : "Loading…", [...own, ...known.entries]);
    $("#copy-from-list").disabled = !ready;
    if (!ready) hint = [signIn(from()), ` to choose from your own playlists on ${PLATFORMS[from()]}, or paste a link.`];
    else if (known.error) hint = [known.error, " ", again(from())];
    else hint = known.done ? [`${plural(known.entries.length, "playlist")}. `, again(from())] : ["Looking up your playlists…"];
  }
  $("#copy-from-hint").replaceChildren(...hint);

  const ready = signedIn(to());
  const known = ready ? shelf(to(), "own") : { entries: [], done: true };
  // The one it was copied to before is not always on the shelf.
  const pair = match();
  fill($("#copy-to-list"), "New playlist", known.entries, pair && { url: pair.url, title: pair.title ?? "Playlist" });
  $("#copy-to-list").disabled = !ready;
  hint = [];
  if (!ready) hint = [signIn(to()), ` to copy playlists to ${PLATFORMS[to()]}.`];
  else if (known.error) hint = [known.error, " ", again(to())];
  else hint = warnings([to()]);
  $("#copy-to-hint").replaceChildren(...hint);
  show($("#copy-to-hint"), hint.length > 0);
  $("#copy-start").disabled = !ready || !link();
}

const again = (service) =>
  el("button", { class: "link", type: "button", onclick: () => (forget(service), drawForm()) }, "Look again");

/** The playlist at the other service that belongs to the chosen one, if there is one. */
function match() {
  const chosen = link();
  for (const pair of pairs) {
    if (pair.from.url === chosen && pair.to.service === to()) return { ...pair.to, both: pair.both_ways };
    if (pair.to.url === chosen && pair.from.service === to()) return { ...pair.from, both: pair.both_ways };
  }
  return null;
}

/** Another playlist or service was chosen. */
function changed() {
  localStorage.setItem("crate-copy", JSON.stringify([from(), to()]));
  const pair = match();
  $("#copy-to-list").value = "";
  drawForm();
  if (pair) $("#copy-to-list").value = pair.url;
  $("#copy-both").checked = pair?.both ?? false;
}

async function start(event) {
  event.preventDefault();
  const order = { from: link(), to: to(), playlist: $("#copy-to-list").value || null, both_ways: $("#copy-both").checked };
  const id = await attempt(() => call("copy_playlist", { order }), $("#copy-start"));
  drawForm();
  if (id) follow(id);
}

// ---- What is kept the same ----

/** The two services whose playlists are on screen, if any. */
const unfolded = new Set();
const day = (ms) => new Date(ms).toLocaleString([], { day: "numeric", month: "short", hour: "2-digit", minute: "2-digit" });

/** Playlists go together by the two services they are at. */
function groupUp(plans) {
  const groups = new Map();
  const group = (from, to) => {
    const key = [from, to].sort().join(" ");
    if (!groups.has(key)) groups.set(key, { key, from, to, pairs: [], plan: null, ways: new Set() });
    return groups.get(key);
  };
  // A plan says best which way it goes.
  for (const plan of plans) {
    const found = group(plan.from, plan.to);
    found.plan ??= plan;
    found.ways.add(plan.both_ways ? "both" : plan.from);
  }
  for (const pair of pairs) {
    const found = group(pair.from.service, pair.to.service);
    found.pairs.push(pair);
    found.ways.add(pair.both_ways ? "both" : pair.from.service);
  }
  return [...groups.values()];
}

function pairRow(pair, mixed) {
  const { id } = pair;
  const both = el("input", { type: "checkbox", class: "switch", checked: pair.both_ways });
  both.addEventListener("change", async () => {
    const done = await attempt(() => call("update_pair", { id, bothWays: both.checked }).then(() => true), both);
    if (!done) both.checked = pair.both_ways;
  });
  const sync = small("↻", () => attempt(() => call("sync_pair", { id }).then(follow), sync), {
    title: "Compare these two now, and see what Crate finds",
    "aria-label": "Sync",
  });
  const remove = small("✕", () => attempt(() => call("remove_pair", { id }), remove), {
    title: "Do not keep these two the same any more. The playlists stay as they are.",
    "aria-label": "Remove",
  });
  const way = mixed && !pair.both_ways && `to ${PLATFORMS[pair.to.service]}`;
  const facts = [way, plural(pair.tracks, "track"), pair.synced_at && `synced ${day(pair.synced_at)}`];
  return el(
    "div",
    { class: "scan-track" },
    el(
      "div",
      { class: "scan-name grow" },
      el("div", { title: pair.from.title ?? "" }, pair.from.title ?? "Playlist"),
      el("div", {}, facts.filter(Boolean).join(" · ")),
    ),
    el("label", { class: "check" }, "Both ways", both),
    sync,
    remove,
  );
}

function groupCard(group) {
  const { key, from, to, plan } = group;
  const names = `${PLATFORMS[from]} and ${PLATFORMS[to]}`;
  const sync = small("↻ Sync", () => attempt(() => call("sync_route", { from, to }), sync), { disabled: syncing() });
  sync.classList.remove("btn-ghost");
  sync.dataset.sync = "";
  const toggle = small("", () => {
    unfolded[unfolded.has(key) ? "delete" : "add"](key);
    fold();
  });
  const later = el("input", { type: "checkbox", class: "switch", checked: Boolean(plan) });
  later.addEventListener("change", async () => {
    const done = await attempt(() => call("follow_route", { from, to, on: later.checked }).then(() => true), later);
    if (!done) later.checked = Boolean(plan);
  });
  const stop = small("Stop keeping these the same", async () => {
    const text = `Crate forgets which playlists at ${names} belong together. The playlists themselves stay as they are.`;
    if (await confirmed("Stop keeping these the same?", text, "Stop")) await attempt(() => call("remove_route", { from, to }), stop);
  });
  const last = Math.max(0, ...group.pairs.map((pair) => pair.synced_at));
  const facts = [plural(group.pairs.length, "playlist"), last && `synced ${day(last)}`];
  const two = group.ways.size > 1 || group.ways.has("both");
  const details = el(
    "div",
    { class: "stack-small" },
    el(
      "label",
      { class: "switch-row" },
      el("span", {}, "New playlists too", el("small", {}, `Also the ones you make from now on${two ? "" : ` on ${PLATFORMS[from]}`}.`)),
      later,
    ),
    group.pairs.length ? el("div", { class: "scan-tracks" }, ...group.pairs.map((pair) => pairRow(pair, two))) : null,
    el("div", { class: "row" }, stop),
  );
  const fold = () => {
    show(details, unfolded.has(key));
    put(toggle, "textContent", unfolded.has(key) ? "Hide" : "Show");
  };
  fold();
  return el(
    "div",
    { class: "copy" },
    el(
      "div",
      { class: "row" },
      el("span", { class: "row copy-route" }, pill(from), two ? "⇄" : "→", pill(to)),
      el("span", { class: "hint grow" }, facts.filter(Boolean).join(" · ")),
      toggle,
      sync,
    ),
    details,
  );
}

export function updatePairs(changed, plans) {
  pairs = changed;
  updatePlans(plans);
  const groups = groupUp(plans);
  show($("#kept"), groups.length > 0);
  // Keep one's place in a long list.
  const tops = new Map($$("#kept-list > .copy").map((node) => [node.dataset.key, $(".scan-tracks", node)?.scrollTop ?? 0]));
  $("#kept-list").replaceChildren(
    ...groups.map((group) => {
      const node = groupCard(group);
      node.dataset.key = group.key;
      return node;
    }),
  );
  for (const node of $$("#kept-list > .copy")) {
    const list = $(".scan-tracks", node);
    if (list) list.scrollTop = tops.get(node.dataset.key) ?? 0;
  }
  drawForm();
}

/** One round at a time. */
function drawSync() {
  put($("#sync-all"), "disabled", syncing());
  for (const button of $$("#kept-list [data-sync]")) put(button, "disabled", syncing());
}

/** The tab was opened or left. Lists are only looked up for who wants to see them. */
export function showPlaylists(on) {
  visible = on;
  draw();
}

export function startPlaylists(goToAccounts) {
  openAccounts = goToAccounts;
  const names = SERVICES.map((service) => [service, PLATFORMS[service]]);
  const options = (list) => list.map(([value, name]) => el("option", { value }, name));
  $("#copy-from").replaceChildren(...options([...names, ["link", "A link"]]));
  $("#copy-to").replaceChildren(...options(names));
  const [first, second] = JSON.parse(localStorage.getItem("crate-copy") ?? "[]");
  $("#copy-from").value = first ?? "spotify";
  $("#copy-to").value = second ?? "tidal";

  $("#copy-from").addEventListener("change", () => {
    $("#copy-from-list").value = "";
    changed();
  });
  for (const id of ["#copy-from-list", "#copy-to", "#copy-link"]) $(id).addEventListener("change", changed);
  $("#copy-link").addEventListener("input", drawForm);
  $("#copy-form").addEventListener("submit", start);
  $("#sync-all").addEventListener("click", () => attempt(() => call("sync_all"), $("#sync-all")).then(drawSync));
  $("#copy-mode").addEventListener("click", (event) => {
    const button = event.target.closest("button");
    if (button) setMode(button.dataset.mode);
  });
  arrows($("#copy-mode"));
  startRound(signIn);
  setMode(mode);

  on("copies", drawRound);
  on("round", drawSync);
  // Crate made a playlist there.
  on("made", forget);
  on("accounts", (accounts) => {
    // Somebody else's playlists are of no use.
    let other = false;
    for (const service of SERVICES) {
      const site = service === "youtube_music" ? "youtube" : service;
      const account = accounts[site] ?? accounts.cookies.find((c) => c.platform === site);
      const owner = JSON.stringify([signedIn(service), account?.profile?.name, account?.created_at]);
      if (owners[service] !== owner) {
        forget(service);
        other = true;
      }
      owners[service] = owner;
    }
    if (other) lookAgain();
    draw();
  });
}
