// The cards of playlists that are being copied: how far they are, and which tracks there are
// to decide about.

import { call } from "./api.js";
import { $, $$, attempt, choose, clock, el, pill, plural, put, show, small, PLATFORMS } from "./dom.js";
import { set } from "./state.js";

const RUNNING = new Set(["queued", "reading", "matching", "writing"]);
/** Rows the user can still decide about. */
const OPEN = new Set(["found", "doubtful", "skipped", "failed"]);
const LABEL = {
  present: "there already",
  found: "found",
  doubtful: "check",
  missing: "not found",
  skipped: "left out",
  failed: "failed",
  added: "added",
};
const LOOKS = { added: "good", found: "good", doubtful: "warn", failed: "bad", missing: "bad" };
/** In the order in which they matter. */
const COUNTED = ["added", "found", "doubtful", "missing", "failed", "skipped", "present"];
const GROUPS = {
  check: { name: "To check", states: ["doubtful"] },
  missing: { name: "Not found", states: ["missing", "failed"] },
  all: { name: "All", states: Object.keys(LABEL) },
};
/** Long lists come in parts. */
const PART = 100;

const sum = (counts, states) => states.reduce((total, name) => total + (counts[name] ?? 0), 0);
const wording = { ...LABEL, doubtful: "to check" };
const tell = (counts) =>
  COUNTED.filter((name) => counts[name]).map((name) => `${counts[name]} ${wording[name]}`).join(" · ") || "nothing";
const facts = (item) => [item.artist, item.duration && clock(item.duration)].filter(Boolean).join(" · ");

/** How many tracks of a copy are in one of these states, in both directions. */
export const count = (view, ...states) => sum(view.counts, states) + sum(view.back, states);
export const isRunning = (view) => RUNNING.has(view.status);

/** What a track is at the other service, with a way to listen to it. */
export function offerRow({ title, artist, duration, offer, url }, target, box, ...extra) {
  const link = offer?.url ?? url;
  return el(
    "div",
    { class: "scan-track" },
    el("label", {}, box, el("div", { class: "scan-name" }, el("div", {}, title), el("div", {}, facts({ artist, duration })), ...extra)),
    link
      ? small("▶", () => attempt(() => call("open_link", { url: link })), { title: `Listen to it on ${target}` })
      : null,
  );
}

export const offerText = (offer, target) => `On ${target}: ${offer.title} · ${facts(offer)}`;

/** All copies there are, by number. */
export const cards = new Map();
/** The copy the user asked for last. */
let started = null;

class Card {
  constructor(view) {
    const { id } = view;
    this.id = id;
    this.rows = null;
    /** Changes that got here before the rows themselves. */
    this.early = [];
    this.choices = new Map();
    /** The rows on screen, by number. */
    this.nodes = new Map();
    this.group = null;
    this.shown = PART;
    /** Goes up when Crate starts working on it again. */
    this.turn = 0;

    this.route = el("span", { class: "row copy-route" });
    this.title = el("span", { class: "card-title" });
    this.fill = el("div");
    this.bar = el("div", { class: "progress" }, this.fill);
    this.status = el("p", { class: "hint" });
    this.note = el("p", { class: "card-note", hidden: true });
    this.error = el("p", { class: "card-error", hidden: true });
    this.groups = el("div", { class: "segments", role: "radiogroup", "aria-label": "Which tracks to show" });
    this.groups.append(
      ...Object.keys(GROUPS).map((name) => el("button", { type: "button", role: "radio", "data-group": name, onclick: () => this.look(name) })),
    );
    this.list = el("div", { class: "scan-tracks" });
    this.tools = el("div", { class: "row" }, small("Tick all", () => this.tick(true)), small("None", () => this.tick(false)));
    this.part = el("div", { class: "stack-small", hidden: true }, this.groups, this.tools, this.list);

    this.go = el("button", { type: "button", class: "btn btn-primary grow", onclick: () => this.confirm() });
    this.stop = small("■ Stop", () => attempt(() => call("cancel_copy", { id }), this.stop));
    this.retry = small("", () => attempt(() => call("retry_copy", { id }), this.retry));
    this.toggle = small("", () => this.open(!this.rows));
    this.close = small("Close", () => attempt(() => call("remove_copy", { id }), this.close));
    this.node = el(
      "article",
      { class: "copy" },
      el("header", { class: "row" }, this.route, this.title),
      this.bar,
      this.status,
      this.note,
      this.error,
      this.part,
      el("footer", { class: "row" }, this.go, this.stop, this.retry, this.toggle, this.close),
    );
    this.update(view);
  }

  update(view) {
    const before = this.view?.status;
    this.view = view;
    const { status, counts, back, both_ways: both } = view;
    const running = isRunning(view);
    if (running && !(before && RUNNING.has(before))) this.turn += 1;
    // One of many only gets a place once there is something to see.
    this.settled ||= !running;
    show(this.node, !view.round || this.settled);
    if (view.to && this.made === false) set("made", view.service);
    this.made = Boolean(view.to);

    const route = [pill(view.from.service), both ? "⇄" : "→", pill(view.service)];
    if (this.route.childElementCount === 0 || this.both !== both) this.route.replaceChildren(...route);
    this.both = both;
    put(this.title, "textContent", view.from.title ?? "Playlist");
    put(this.title, "title", view.from.title ?? "");
    show(this.bar, running);
    this.fill.style.transform = `scaleX(${view.progress / 100})`;
    put(this.status, "textContent", this.describe());
    show(this.note, Boolean(view.note));
    put(this.note, "textContent", view.note ?? "");
    show(this.error, Boolean(view.error));
    put(this.error, "textContent", view.error ?? "");

    const failed = count(view, "failed");
    const over = status === "failed" || status === "cancelled";
    show(this.stop, running);
    show(this.close, !running);
    show(this.retry, over || (!running && failed > 0));
    put(this.retry, "textContent", over ? "↻ Try again" : "↻ Look up again");
    show(this.toggle, !running && COUNTED.some((name) => counts[name] || back[name]));

    // Show the tracks when there is something to decide, and get them out of the way after.
    if (before !== status && status === "review" && !view.round) this.open(true);
    if (before && before !== status && status === "completed") this.open(false);
    if (before !== status && status === "matching") this.choices.clear();
    this.drawPart();
  }

  /** How it is doing, in words. */
  describe = () => {
    const { status, counts, back, read, service, from: first, both_ways: both } = this.view;
    const there = PLATFORMS[service];
    if (status === "queued") return "Waiting for its turn…";
    if (status === "reading") return `Reading the playlist${both ? "s" : ""}…${read ? ` ${plural(read, "track")} so far` : ""}`;
    const all = [counts, back].map((each) => Object.values(each).reduce((sum, n) => sum + n, 0));
    if (status === "matching") {
      return `Looking up the tracks: ${count(this.view, "waiting")} of ${all[0] + all[1]} to go`;
    }
    if (status === "writing") return "Adding the tracks…";
    if (status === "failed") return "";
    const state = both
      ? `To ${there}: ${tell(counts)}\nTo ${PLATFORMS[first.service]}: ${tell(back)}`
      : tell(counts);
    if (status === "cancelled") return `Stopped. ${all[0] + all[1] ? state : ""}`;
    const same = status === "completed" && COUNTED.every((name) => name === "present" || !(counts[name] || back[name]));
    return same ? `Up to date: ${tell(counts)}` : state;
  };

  // ---- Its tracks ----

  /** Everything that is in it, whether it is open or not. */
  async peek() {
    if (this.rows) return this.rows;
    const rows = await call("watch_copy", { id: this.id });
    if (!this.rows && !this.waiting) call("unwatch_copy", { id: this.id }).catch(() => {});
    return rows;
  }

  async open(wanted) {
    if (!wanted) {
      if (this.rows) call("unwatch_copy", { id: this.id }).catch(() => {});
      this.rows = null;
      return this.drawPart();
    }
    this.waiting = true;
    const rows = await attempt(() => call("watch_copy", { id: this.id }));
    this.waiting = false;
    const early = this.early.splice(0);
    if (!rows) return;
    this.rows = rows;
    early.forEach((changes) => this.take(changes));
    this.group = null;
    this.drawPart();
    this.drawRows();
  }

  take(changes) {
    const { all, rows } = changes;
    if (this.waiting) return void this.early.push(changes);
    if (all) {
      this.rows = [];
      this.choices.clear();
    }
    if (!this.rows) return;
    for (const row of rows) this.rows[row.index] = row;
    this.drawPart();
    // In the other groups, a change can mean that a row does not belong there any more.
    if (all || this.group !== "all") return this.drawRows();
    for (const row of rows) {
      const old = this.nodes.get(row.index);
      if (!old) continue;
      this.nodes.set(row.index, this.row(row));
      old.replaceWith(this.nodes.get(row.index));
    }
  }

  decidable = (row) => Boolean(row.offer) && OPEN.has(row.state) && !isRunning(this.view);
  wanted = (row) => this.choices.get(row.index) ?? row.state === "found";
  chosen = () => (this.rows ?? []).filter((row) => this.decidable(row) && this.wanted(row)).map((row) => row.index);
  inGroup = (name) => (this.rows ?? []).filter((row) => GROUPS[name].states.includes(row.state));

  look(name) {
    this.group = name;
    this.shown = PART;
    this.drawPart();
    this.drawRows();
  }

  tick(on) {
    for (const row of this.inGroup(this.group)) if (this.decidable(row)) this.choices.set(row.index, on);
    this.drawPart();
    this.drawRows();
  }

  /** Everything around the rows. */
  drawPart() {
    const { status, service, to: target, both_ways: both } = this.view;
    const running = isRunning(this.view);
    const visible = Boolean(this.rows) && (!running || status === "writing");
    show(this.part, visible);
    put(this.toggle, "textContent", this.rows ? "Hide tracks" : "Show tracks");
    const decide = visible && this.rows.some(this.decidable);
    show(this.go, decide);
    if (!visible) return;

    this.group ??= ["check", "missing"].find((name) => status === "review" && this.inGroup(name).length) ?? "all";
    for (const button of $$("button", this.groups)) {
      const { group } = button.dataset;
      put(button, "textContent", `${GROUPS[group].name} (${this.inGroup(group).length})`);
    }
    choose($$("button", this.groups), $(`[data-group=${this.group}]`, this.groups), "aria-checked");
    show(this.tools, this.inGroup(this.group).some(this.decidable));
    const n = this.chosen().length;
    put(this.go, "textContent", n || !target ? `Copy ${plural(n, "track")}${both ? "" : ` to ${PLATFORMS[service]}`}` : "Leave these out");
    put(this.go, "disabled", !n && !target);
  }

  drawRows() {
    if (!this.rows) return;
    const rows = this.inGroup(this.group);
    const nodes = [];
    this.nodes.clear();
    let side = null;
    for (const row of rows.slice(0, this.shown)) {
      if (this.view.both_ways && row.back !== side) {
        side = row.back;
        const target = side ? this.view.from.service : this.view.service;
        nodes.push(el("div", { class: "copy-side label" }, `To ${PLATFORMS[target]}`));
      }
      this.nodes.set(row.index, this.row(row));
      nodes.push(this.nodes.get(row.index));
    }
    if (rows.length > this.shown) {
      const more = () => ((this.shown += PART * 2), this.drawRows());
      nodes.push(el("button", { type: "button", class: "btn btn-ghost btn-wide", onclick: more }, `Show more (${rows.length - this.shown})`));
    }
    if (!nodes.length) nodes.push(el("p", { class: "hint copy-side" }, "None."));
    const top = this.list.scrollTop;
    this.list.replaceChildren(...nodes);
    this.list.scrollTop = top;
  }

  row(row) {
    const { offer } = row;
    const box = el("input", { type: "checkbox", checked: row.state === "added" || this.wanted(row), disabled: !this.decidable(row) });
    box.addEventListener("change", () => {
      this.choices.set(row.index, box.checked);
      this.drawPart();
    });
    const target = PLATFORMS[row.back ? this.view.from.service : this.view.service];
    // What it found needs a look only if it may be something else.
    const look = offer && ["doubtful", "skipped", "failed"].includes(row.state);
    const found = offer && offerText(offer, target);
    const node = offerRow(
      { ...row, url: null },
      target,
      box,
      look ? el("div", { class: "offer" }, found) : null,
      row.error ? el("div", { class: "offer bad" }, row.error) : null,
    );
    node.append(el("span", { class: `copy-state ${LOOKS[row.state] ?? "muted"}`, title: found || null }, LABEL[row.state] ?? "…"));
    return node;
  }

  async confirm() {
    const chosen = this.chosen();
    const done = await attempt(() => call("confirm_copy", { id: this.id, chosen }).then(() => true), this.go);
    if (!done) return;
    this.choices.clear();
    // From here on there is something to follow, not to choose.
    this.look("all");
  }
}

/** Show this one as soon as it is there: the card can be there already, or still be on its way. */
export function follow(id) {
  started = id;
  cards.get(id)?.node.scrollIntoView({ block: "nearest" });
}

export function updateCopies(copies, removed = []) {
  for (const id of removed) {
    cards.get(id)?.node.remove();
    cards.delete(id);
  }
  for (const view of copies) {
    const card = cards.get(view.id);
    if (card) {
      card.update(view);
      continue;
    }
    cards.set(view.id, new Card(view));
    if (view.round) $("#round-copies").append(cards.get(view.id).node);
    else $("#copies").prepend(cards.get(view.id).node);
    if (view.id === started) follow(view.id);
  }
  set("copies", cards);
}

export const updateCopyRows = (changes) => cards.get(changes.copy)?.take(changes);
/** Is Crate working on a playlist? */
export const copying = () => [...cards.values()].some((card) => isRunning(card.view));
