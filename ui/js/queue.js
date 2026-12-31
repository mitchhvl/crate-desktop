// The queue on the right. Every card is built once and after that only the parts that
// changed are touched, so a playlist of a thousand tracks stays smooth.

import { call } from "./api.js";
import { $, attempt, clock, el, image, pill, plural, put, show, small, speed } from "./dom.js";
import { SOURCES } from "./source.js";

const cards = new Map();
const FINAL = new Set(["completed", "skipped", "failed", "cancelled"]);
let onActivity = () => {};

const STATUS_CLASS = {
  completed: "good",
  skipped: "good",
  failed: "bad",
  cancelled: "muted",
  downloading: "cue",
  converting: "warn",
};

const LABEL = { skipped: "already there", "fetching metadata": "preparing" };
const GONE = "Crate downloaded this before, but the file is not in your download folder any more";

/** "OPUS · 130k · 48kHz" */
function quality(q) {
  if (!q?.codec) return "";
  const parts = [q.codec.toUpperCase()];
  if (q.kbps) parts.push(`${q.kbps}k`);
  if (q.sample_rate) parts.push(`${Math.round(q.sample_rate / 1000)}kHz`);
  if (q.original) parts.push("original");
  return parts.join(" · ");
}

/** For a whole list: "128–256k" */
function range([least, most]) {
  return least === most ? `${most}k` : `${least}–${most}k`;
}

/** "126.43 BPM · 8A · Am" */
function beat({ bpm, key }, unit = " BPM") {
  const tempo = bpm && `${Number(bpm.toFixed(2))}${unit}`;
  return [tempo, key].filter(Boolean).join(" · ");
}

function name(artist, title) {
  return artist && title ? `${artist} — ${title}` : (title ?? artist ?? "");
}

class Bar {
  constructor(className = "") {
    this.fill = el("div");
    this.node = el("div", { class: `progress ${className}` }, this.fill);
  }
  set(percent, status) {
    const scale = `scaleX(${(Math.min(100, percent) / 100).toFixed(4)})`;
    if (this.scale !== scale) this.fill.style.transform = this.scale = scale;
    const state = FINAL.has(status) ? (STATUS_CLASS[status] ?? "") : status === "queued" ? "" : "active";
    if (this.state !== state) this.node.dataset.state = this.state = state;
  }
}

class Row {
  constructor(jobId, track) {
    this.title = el("span", { class: "track-title" });
    this.doubt = el("span", { class: "doubt", hidden: true }, "check");
    this.beat = el("span", { class: "track-beat mono" });
    this.sound = el("span", { class: "track-beat mono" });
    this.bar = new Bar("progress-small");
    this.status = el("span", { class: "track-status mono" });
    this.open = small("↗", () => attempt(() => call("reveal_job", { id: jobId, track: track.index })), {
      title: "Show this file",
      disabled: true,
    });
    this.node = el(
      "div",
      { class: "track" },
      el("span", { class: "track-number mono" }, track.index + 1),
      this.title,
      this.doubt,
      this.beat,
      this.sound,
      this.bar.node,
      this.status,
      this.open,
    );
    this.update(track);
  }

  update(track) {
    put(this.title, "textContent", name(track.artist, track.title) || "…");
    this.bar.set(track.progress, track.status);
    let status = LABEL[track.status] ?? track.status;
    if (track.status === "downloading") status = `${Math.floor(track.progress)}%`;
    if (track.gone) status = "had before";
    put(this.status, "textContent", status);
    put(this.status, "className", `track-status mono ${STATUS_CLASS[track.status] ?? ""}`);
    put(this.node, "title", track.error ?? (track.gone ? GONE : ""));
    put(this.beat, "textContent", beat(track, ""));
    const kbps = track.quality?.kbps;
    put(this.sound, "textContent", kbps ? `${kbps}k` : "");
    put(this.sound, "title", kbps ? `${quality(track.quality)}: how it came from the site` : "");
    put(this.open, "disabled", !track.file);
    show(this.doubt, track.uncertain);
    if (track.uncertain) put(this.doubt, "title", `Not sure this is the right version. Found: ${track.matched}`);
  }
}

class Card {
  constructor(job) {
    const id = job.id;
    this.id = id;
    this.thumb = el("div", { class: "thumb" });
    this.title = el("span", { class: "card-title" });
    this.status = el("span");
    this.cancel = small("Cancel", () => attempt(() => call("cancel_job", { id }), this.cancel));

    this.counts = el("span", { class: "grow" });
    this.toggle = small("Show tracks", () => this.expand(!this.rows));
    this.list = el("div", { class: "track-list", hidden: true });
    this.active = el("div", { class: "card-active" });
    this.listPart = el("div", { class: "row-between card-list", hidden: true }, this.counts, this.toggle);

    this.bar = new Bar();
    this.percent = el("span");
    this.rate = el("span");
    this.eta = el("span");
    this.beat = el("span", { class: "beat", title: "Measured from the music, and written into the file" });
    this.quality = el("span", { class: "pill", hidden: true });
    this.folder = el("span");
    this.numbers = el(
      "div",
      { class: "row-between card-numbers mono" },
      this.percent,
      el("div", { class: "row" }, this.rate, this.eta, this.beat, this.quality, this.folder),
    );
    this.note = el("p", { class: "card-note", hidden: true });

    this.error = el("div", { class: "card-error" });
    this.log = el("pre", { hidden: true });
    this.details = el("button", { class: "link", hidden: true, onclick: () => show(this.log, this.log.hidden) }, "Details");
    this.errorPart = el("div", { hidden: true }, this.error, this.details, this.log);

    this.reveal = small("Open folder", () => attempt(() => call("reveal_job", { id, track: null })), { hidden: true });
    this.retry = el(
      "button",
      { class: "btn btn-small btn-primary", hidden: true, onclick: () => attempt(() => call("retry_job", { id, source: null }), this.retry) },
      "↻ Retry",
    );
    this.elsewhere = small("Try other sources", () => attempt(() => call("retry_job", { id, source: "auto" }), this.elsewhere), {
      hidden: true,
      title: "Look for what was not found on YouTube Music, YouTube and SoundCloud",
    });
    this.again = small("", () => attempt(() => call("download_again", { id }), this.again), { hidden: true, title: GONE });
    this.playlist = small("♫ Playlist file", () => attempt(() => call("reveal_playlist", { id }), this.playlist), { hidden: true });
    this.news = small("↻ Look for new", () => this.lookForNew(), {
      hidden: true,
      title: "Read the list again, and only download what was added since",
    });
    this.source = small("↗ Open source", () => attempt(() => call("open_job_source", { id })), { hidden: true });

    this.node = el(
      "article",
      { class: "card" },
      el("header", { class: "card-head" }, this.thumb, pill(job.platform), this.title, this.status, this.cancel),
      this.listPart,
      this.active,
      this.list,
      this.bar.node,
      this.numbers,
      this.note,
      this.errorPart,
      el("footer", { class: "row" }, this.reveal, this.playlist, this.retry, this.elsewhere, this.again, this.news, this.source),
    );
    this.update(job);
  }

  update(job) {
    this.job = job;
    const final = FINAL.has(job.status);
    if (job.thumbnail && this.shown !== job.thumbnail) {
      this.shown = job.thumbnail;
      this.thumb.replaceChildren(image(job.thumbnail));
    }
    const title = name(job.owner, job.title) || (job.looking_up ? "Looking up the link…" : "Waiting…");
    put(this.title, "textContent", title);
    put(this.title, "title", title);
    put(this.status, "textContent", LABEL[job.status] ?? job.status);
    put(this.status, "className", `card-status mono ${STATUS_CLASS[job.status] ?? ""}`);
    show(this.cancel, !final);

    show(this.listPart, job.is_list);
    if (job.is_list) {
      const parts = [`${job.done + job.skipped}/${job.total} tracks`];
      if (job.looking_up) parts.push("still reading the list");
      if (job.skipped && !job.looking_up) parts.push(`${job.total - job.skipped || "nothing"} new`);
      if (job.skipped > job.gone) parts.push(`${job.skipped - job.gone} already there`);
      if (job.gone) parts.push(`${job.gone} downloaded before`);
      if (job.failed) parts.push(`${job.failed} failed`);
      if (job.uncertain) parts.push(`${job.uncertain} to check`);
      put(this.counts, "textContent", parts.join(" · "));
      put(this.toggle, "textContent", this.rows ? "Hide tracks" : "Show tracks");
    }
    // The line keeps its place between two tracks, so the card does not bounce.
    show(this.active, job.is_list && !this.rows && !final);
    put(this.active, "textContent", job.active.join("  ·  "));

    this.bar.set(job.progress, job.status);
    put(this.percent, "textContent", job.progress > 0 ? `${job.progress.toFixed(job.progress < 100 ? 1 : 0)}%` : "");
    put(this.rate, "textContent", final ? "" : speed(job.speed));
    put(this.eta, "textContent", !final && job.eta ? `${clock(job.eta)} left` : "");
    const q = quality(job.quality) || (job.kbps ? range(job.kbps) : "");
    show(this.quality, Boolean(q));
    put(this.quality, "textContent", (job.signed_in && q ? "★ " : "") + q);
    put(this.quality, "className", `pill ${job.signed_in ? "pl-star" : "pl-unknown"}`);
    const via = job.source && job.source !== "auto" ? ` from ${SOURCES[job.source]}` : "";
    put(this.quality, "title", `Quality of the audio${via} as the site delivers it${job.signed_in ? ", with your account" : ""}`);
    put(this.beat, "textContent", beat(job));
    put(this.folder, "textContent", job.folder ? `→ ${job.folder}` : "");

    show(this.note, Boolean(job.note));
    put(this.note, "textContent", job.note ?? "");
    show(this.errorPart, Boolean(job.error));
    put(this.error, "textContent", job.error ?? "");
    show(this.details, Boolean(job.error_log));
    put(this.log, "textContent", job.error_log ?? "");

    show(this.reveal, job.done + job.skipped > 0);
    show(this.retry, final && (job.failed > 0 || job.status === "failed" || job.status === "cancelled"));
    show(this.elsewhere, final && job.elsewhere > 0);
    show(this.again, final && job.gone > 0);
    put(this.again, "textContent", `Download ${job.gone === 1 ? "that one" : `those ${job.gone}`} again`);
    show(this.playlist, Boolean(job.playlist_file));
    put(
      this.playlist,
      "title",
      `${job.playlist_file}: the tracks of this list in the right order. In rekordbox, choose File › Import › Import Playlist.`,
    );
    show(this.news, final && job.is_list && job.can_open_source && !job.error);
    show(this.source, job.can_open_source);
  }

  /** The list may get shorter too, so close it first. */
  async lookForNew() {
    if (this.rows) await this.expand(false);
    await attempt(() => call("look_for_new", { id: this.id }), this.news);
  }

  async expand(open) {
    if (!open) {
      this.rows = null;
      this.list.replaceChildren();
      show(this.list, false);
      call("unwatch_job", { id: this.id }).catch(() => {});
    } else {
      const tracks = await attempt(() => call("watch_job", { id: this.id }), this.toggle);
      if (!tracks) return;
      this.rows = tracks.map((track) => new Row(this.id, track));
      this.list.replaceChildren(...this.rows.map((row) => row.node));
      show(this.list, true);
    }
    this.update(this.job);
  }

  updateTracks(tracks) {
    if (!this.rows) return;
    const added = [];
    for (const track of tracks) {
      if (this.rows[track.index]) {
        this.rows[track.index].update(track);
      } else if (track.index === this.rows.length) {
        const row = new Row(this.id, track);
        this.rows.push(row);
        added.push(row.node);
      }
    }
    if (added.length) this.list.append(...added);
  }
}

/** Let `change` do its work without what the user is reading moving away. */
function keepPlace(change) {
  const list = $("#cards");
  // In a narrow window the page scrolls as a whole.
  const box = list.scrollTop > 0 ? list : document.scrollingElement;
  const top = box === list ? list.getBoundingClientRect().top : 0;
  const passed = box.scrollTop > 0 && (box === list || list.getBoundingClientRect().top < 0);
  const anchor = passed ? [...list.children].find((card) => card.getBoundingClientRect().bottom > top) : null;
  const before = anchor?.getBoundingClientRect().top;
  change();
  if (anchor?.isConnected) box.scrollTop += anchor.getBoundingClientRect().top - before;
}

export const updateJobs = (jobs, removed) => keepPlace(() => drawJobs(jobs, removed));

function drawJobs(jobs, removed = []) {
  const box = $("#cards");
  for (const id of removed) {
    cards.get(id)?.node.remove();
    cards.delete(id);
  }
  for (const job of jobs) {
    const card = cards.get(job.id);
    if (card) {
      card.update(job);
    } else {
      const fresh = new Card(job);
      cards.set(job.id, fresh);
      box.prepend(fresh.node);
    }
  }
  summary();
}

export const updateTracks = (id, tracks) => cards.get(id)?.updateTracks(tracks);

function summary() {
  let [active, finished, rate] = [0, 0, 0];
  for (const { job } of cards.values()) {
    if (FINAL.has(job.status)) finished += 1;
    else {
      active += 1;
      rate += job.speed ?? 0;
    }
  }
  put($("#queue-count"), "textContent", cards.size ? plural(cards.size, "job") : "");
  put($("#queue-clear"), "disabled", finished === 0);
  show($("#queue-empty"), cards.size === 0);
  onActivity(active, rate);
}

export function startQueue(activity) {
  onActivity = activity;
  $("#queue-clear").addEventListener("click", () => attempt(() => call("clear_finished")));
}
