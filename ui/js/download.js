// The New Download tab: paste links, or search one of the services.

import { call } from "./api.js";
import { $, $$, arrows, attempt, choose, clock, el, image, plural, put, show, small, toast, PLATFORMS } from "./dom.js";
import { describeQuality, withSource } from "./source.js";
import { on, searchesTidal, signedIn, state } from "./state.js";

const KIND = { track: "♪", album: "◉", playlist: "≡" };
/** Nothing gets lost in these, so there is no bitrate to choose. */
const LOSSLESS = new Set(["flac", "wav", "aiff"]);
/** Services that only tell what the music is; the audio comes from somewhere else. */
const MATCHED = new Set(["spotify", "tidal", "deezer"]);
/** The one list that is not among the user's playlists. */
export const LIKED = {
  tidal: { kind: "playlist", title: "Liked tracks", url: "https://tidal.com/my-collection/tracks" },
  spotify: { kind: "playlist", title: "Liked songs", url: "https://open.spotify.com/collection/tracks" },
  youtube_music: { kind: "playlist", title: "Liked music", url: "https://music.youtube.com/playlist?list=LM" },
};

let source = "link";
let bitrate = Number(localStorage.getItem("crate-bitrate")) || 320;
let request = 0;
let openAccounts = () => {};

/** What is chosen in the form, with audio from `from`. */
export function options(from, subfolder = $("#subfolder").value) {
  return { fmt: $("#format").value, bitrate, subfolder: subfolder.trim() || null, source: from };
}

export function describeOptions() {
  const format = $("#format").value;
  return LOSSLESS.has(format) ? format.toUpperCase() : `${format.toUpperCase()} ${bitrate}k`;
}

async function add(text) {
  const added = await withSource((from) => call("add_links", { text, options: options(from) }));
  if (added?.refused.length) toast(added.refused.join("\n"), "error");
  return added;
}

function entryRow(entry, platform) {
  const queue = el("button", { class: "btn btn-small btn-primary" }, "↓ Queue");
  queue.addEventListener("click", async () => {
    if (await attempt(() => add(entry.url), queue)) queue.textContent = "✓ Queued";
  });
  const facts = [entry.subtitle, entry.tracks && plural(entry.tracks, "track"), entry.explicit && "explicit"];
  if (entry.views) facts.push(`${new Intl.NumberFormat("en", { notation: "compact" }).format(entry.views)} views`);
  return el(
    "div",
    { class: "result" },
    el(
      "div",
      { class: "result-art" },
      entry.thumbnail ? image(entry.thumbnail) : el("span", { "aria-hidden": "true" }, KIND[entry.kind]),
      entry.duration && entry.kind === "track" ? el("span", { class: "duration mono" }, clock(entry.duration)) : null,
    ),
    el(
      "div",
      { class: "grow" },
      el("div", { class: "result-title" }, entry.title),
      el("div", { class: "result-facts" }, facts.filter(Boolean).join(" · ")),
      el(
        "div",
        { class: "row" },
        queue,
        el(
          "button",
          { class: "btn btn-small btn-ghost", onclick: () => attempt(() => call("open_link", { url: entry.url })) },
          MATCHED.has(platform) ? `↗ Open in ${PLATFORMS[platform]}` : "▶ Listen",
        ),
      ),
    ),
  );
}

function message(text) {
  $("#results").replaceChildren(el("p", { class: "hint center" }, text));
}

/** Load something into the results, unless the user has moved on by the time it is here. */
async function load(action, button) {
  const mine = ++request;
  message("Searching…");
  let failure = "Nothing to show.";
  button.disabled = true;
  const result = await action().catch((error) => ((failure = error.message), undefined));
  button.disabled = false;
  if (mine !== request) return undefined;
  if (!result) message(failure);
  return result;
}

// ---- In the user's own playlists ----

/** Rows to begin with. The rest comes when asked for. */
const FIRST = 6;
/** What was found, for the source and the words of that moment. */
let own = null;
let ownRequest = 0;
let again = 0;
/** What Crate said last about reading the playlists at a service. */
const news = new Map();
const queued = new Set();

const hasOwn = () => signedIn(source) && source !== "youtube";
/** TIDAL can keep its whole catalogue from being searched. */
const onlyOwn = () => source === "tidal" && !searchesTidal();

async function searchOwn() {
  clearTimeout(again);
  again = 0;
  const query = $("#query").value.trim();
  const mine = ++ownRequest;
  if (!hasOwn() || !query) {
    own = null;
    return drawOwn();
  }
  const same = own?.query === query && own.source === source;
  const [thorough, all] = same ? [own.thorough, own.all] : [own?.source === source && own.thorough, false];
  const from = source;
  const before = news.get(from);
  const nothing = { playlists: [], tracks: [], more: 0, reading: null };
  const hits = await call("search_own", { source: from, query, thorough }).catch((error) => ({ ...nothing, error: error.message }));
  if (mine !== ownRequest) return;
  foundOwn({ query, source: from, thorough, all, hits });
  // The news that it is done can be here before this answer, even in the same millisecond.
  const last = news.get(from);
  if (hits.reading && last !== before && !last.reading) searchOwn();
}

/** This is what the user has with these words in it. */
export function foundOwn(found) {
  own = found;
  drawOwn();
}

function ownRow(entry) {
  const { url, kind, title } = entry;
  const queue = el("button", { class: "btn btn-small btn-primary", type: "button" }, queued.has(url) ? "✓ Queued" : "↓ Queue");
  queue.addEventListener("click", async () => {
    if (!(await attempt(() => add(url), queue))) return;
    queued.add(url);
    queue.textContent = "✓ Queued";
  });
  const facts = [
    entry.subtitle,
    entry.duration && clock(entry.duration),
    kind === "playlist" && (typeof entry.tracks === "number" ? plural(entry.tracks, "track") : "playlist"),
    entry.within && `in ${entry.within}`,
  ].filter(Boolean).join(" · ");
  return el(
    "div",
    { class: "scan-track" },
    el("div", { class: "scan-name grow" }, el("div", { title }, `${KIND[kind]} ${title}`), el("div", { title: facts }, facts)),
    url && queue,
    url && small("↗", () => attempt(() => call("open_link", { url })), { title: `Open in ${PLATFORMS[own.source]}`, "aria-label": "Open" }),
  );
}

function drawOwn() {
  show($("#own"), Boolean(own));
  show($("#results-label"), Boolean(own) && !onlyOwn());
  if (!own) return;
  const { hits, all } = own;
  const rows = $("#own-rows");
  const top = rows.scrollTop;
  rows.replaceChildren(...[...hits.playlists, ...hits.tracks].slice(0, all ? undefined : FIRST).map(ownRow));
  rows.scrollTop = top;
  show(rows, rows.childElementCount > 0);
  drawOwnState();
}

/** How far Crate is, and what else there is. */
function drawOwnState() {
  const { hits, all, thorough } = own;
  const found = hits.playlists.length + hits.tracks.length;
  const [done, total] = hits.reading ?? [];
  const button = (text, onclick) => el("button", { class: "link", type: "button", onclick }, text);
  const reading = total ? `Reading your playlists: ${done} of ${total}…` : "Looking up your playlists…";
  // SoundCloud only tells what is in a playlist one track at a time.
  const inside = own.source === "soundcloud" && !thorough && !hits.reading && !hits.error;
  const parts = [
    hits.reading && reading,
    hits.error,
    !found && !hits.reading && !hits.error && `Nothing in your playlists on ${PLATFORMS[own.source]}.`,
    !all && found > FIRST && button(`Show all ${found}`, () => ((own.all = true), drawOwn())),
    all && hits.more > 0 && `There are ${hits.more} more. Add a word to find the right one.`,
    inside && button("Look inside your playlists too (takes a while)", () => ((own.thorough = true), searchOwn())),
  ].filter(Boolean);
  $("#own-state").replaceChildren(...parts.flatMap((part, n) => (n ? [" ", part] : [part])));
}

/** Crate got further with reading the user's playlists. */
export function updateReading({ service, reading, error }) {
  news.set(service, { reading });
  if (!own || own.source !== service) return;
  Object.assign(own.hits, { reading, error });
  if (!reading) return void searchOwn();
  drawOwnState();
  // Show what turns up along the way, now and then.
  again ||= setTimeout(() => ((again = 0), searchOwn()), 1500);
}

// ---- Everything there is at a service ----

async function runSearch(event) {
  event.preventDefault();
  const query = $("#query").value.trim();
  if (!query) return;
  searchOwn();
  if (onlyOwn()) return;
  const from = source;
  const hits = await load(() => call("search", { source: from, query }), $("#search-button"));
  if (!hits) return;
  if (!hits.length) return message(`Nothing found on ${PLATFORMS[from]}.`);
  $("#results").replaceChildren(...hits.map((hit) => entryRow(hit, from)));
}

async function openShelf(shelf, button) {
  const from = source;
  if (shelf === "tracks") {
    request += 1;
    return $("#results").replaceChildren(entryRow(LIKED[from], from));
  }
  const page = await load(() => call("shelf", { source: from, shelf, cursor: null }), button);
  if (!page) return;
  if (!page.entries.length) return message(`You have no ${shelf} on ${PLATFORMS[from]}.`);
  $("#results").replaceChildren();
  addPage(from, shelf, page);
}

function addPage(from, shelf, page) {
  const box = $("#results");
  box.append(...page.entries.map((entry) => entryRow(entry, from)));
  if (!page.next) return;
  const more = el("button", { class: "btn btn-ghost btn-wide" }, "Show more");
  more.addEventListener("click", async () => {
    const next = await attempt(() => call("shelf", { source: from, shelf, cursor: page.next }), more);
    if (!next || !more.isConnected) return;
    more.remove();
    addPage(from, shelf, next);
  });
  box.append(more);
}

function setSource(next) {
  const other = next !== source;
  source = next;
  if (other) {
    request += 1;
    $("#results").replaceChildren();
    searchOwn();
  }
  localStorage.setItem("crate-source", next);
  choose($$("#sources button"), $(`#sources [data-source="${next}"]`), "aria-checked");
  show($("#link-form"), next === "link");
  show($("#add"), next === "link");
  show($("#search"), next !== "link");
  drawNote();
}

/** What the user needs to know, or do first, before using a source. */
function drawNote() {
  const accounts = state.accounts;
  if (!accounts) return;
  const note = $("#source-note");
  const connect = (tab, text) => el("button", { class: "link", type: "button", onclick: () => openAccounts(tab) }, text);
  let usable = true;
  let content = null;
  const ready = signedIn(source);
  if (source === "tidal") {
    usable = ready;
    if (!usable) content = ["Sign in to search TIDAL and to use your playlists, albums and liked tracks. ", connect("tidal", "Sign in")];
    else if (onlyOwn()) content = ["TIDAL only lets Crate search your own playlists. To search all of TIDAL, ", connect("tidal", "switch that on"), "."];
  } else if (source === "spotify") {
    usable = ready || accounts.spotify_keys;
    if (!usable) content = ["Sign in to search Spotify and to use your own playlists. Spotify links work without an account. ", connect("spotify", "Sign in")];
  } else if (source === "deezer" && !ready) {
    content = ["Sign in to see your own playlists, albums and favourite tracks. ", connect("deezer", "Sign in")];
  } else if (source === "youtube_music" && !ready) {
    content = ["Sign in to see your own playlists. ", connect("youtube", "Sign in")];
  } else if (source === "soundcloud" && !ready) {
    content = ["Sign in to see your own playlists and likes. ", connect("soundcloud", "Sign in")];
  }
  show(note, Boolean(content));
  note.replaceChildren(...(content ?? []));
  show($("#search-form"), usable);
  show($("#shelves"), ready && source !== "youtube");
  const what = onlyOwn() ? "your playlists" : hasOwn() ? `${PLATFORMS[source]} and your playlists` : PLATFORMS[source];
  put($("#query"), "placeholder", `Search ${what}: artist, title…`);
  put($("#results-label"), "textContent", `On ${PLATFORMS[source]}`);
  if (own && !hasOwn()) searchOwn();
  show($("#shelves [data-shelf=tracks]"), Boolean(LIKED[source]));
  show($("#shelves [data-shelf=albums]"), MATCHED.has(source));
}

/** What will happen with the link that was pasted. */
function linkHint(platform) {
  if (!platform) return "Tracks, albums, playlists. One link per line to add several at once.";
  if (MATCHED.has(platform)) return `${PLATFORMS[platform]} tells which tracks these are; the audio comes from the source you choose below.`;
  if (platform === "bandcamp") return "Downloaded from Bandcamp itself: what the page plays, MP3 at 128 kbps.";
  const site = state.accounts?.sources.find((s) => s.source === platform);
  return site ? `Downloaded from ${PLATFORMS[platform]} itself: ${describeQuality(site)}.` : "Downloaded from the page itself.";
}

function drawOptions() {
  const format = $("#format").value;
  const fixed = LOSSLESS.has(format);
  for (const button of $$("#bitrates button")) button.disabled = fixed;
  choose($$("#bitrates button"), fixed ? null : $(`#bitrates [data-bitrate="${bitrate}"]`), "aria-checked");
  const hint = {
    aiff: "AIFF is uncompressed and plays on every CDJ, with all tags and the cover: about 11 MB per minute. It cannot sound better than what the source sends.",
    wav: "WAV is uncompressed: about 11 MB per minute. Some programs do not read tags from WAV files; AIFF is the safer choice.",
    flac: "FLAC loses nothing and is about half the size of AIFF and WAV. It cannot sound better than what the source sends.",
  }[format];
  show($("#format-hint"), Boolean(hint));
  put($("#format-hint"), "textContent", hint ?? "");
}

export function startDownload(goToAccounts) {
  openAccounts = goToAccounts;
  const link = $("#link");
  let detecting = 0;

  const onLink = async () => {
    const text = link.value.trim();
    $("#add").disabled = !text;
    const mine = ++detecting;
    const platform = text ? await call("detect", { text }).catch(() => "unknown") : null;
    if (mine !== detecting) return;
    put($("#link-hint"), "textContent", linkHint(platform));
    const badge = $("#link-platform");
    show(badge, Boolean(platform));
    if (platform) {
      badge.replaceChildren(PLATFORMS[platform]);
      badge.className = `pill pl-${platform}`;
    }
  };
  link.addEventListener("input", onLink);
  link.addEventListener("keydown", (event) => {
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      $("#link-form").requestSubmit();
    }
  });
  $("#link-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    if (!link.value.trim()) return;
    if (await attempt(() => add(link.value), $("#add"))) {
      link.value = "";
      $("#subfolder").value = "";
    }
    onLink();
  });

  // Paste a link anywhere in the window.
  document.addEventListener("paste", (event) => {
    if (event.target.closest?.("input, textarea")) return;
    const text = event.clipboardData?.getData("text")?.trim() ?? "";
    if (!/^https?:\/\//.test(text)) return;
    document.dispatchEvent(new CustomEvent("open-tab", { detail: "download" }));
    setSource("link");
    link.value = text;
    link.focus();
    onLink();
  });

  $("#sources").addEventListener("click", (event) => {
    const button = event.target.closest("button");
    if (button) setSource(button.dataset.source);
  });
  arrows($("#sources"));
  $("#search-form").addEventListener("submit", runSearch);
  let typing = 0;
  $("#query").addEventListener("input", () => {
    clearTimeout(typing);
    typing = setTimeout(searchOwn, 200);
  });
  $("#shelves").addEventListener("click", (event) => {
    const button = event.target.closest("button");
    if (button) openShelf(button.dataset.shelf, button);
  });

  const format = $("#format");
  format.value = localStorage.getItem("crate-format") ?? "mp3";
  if (!format.value) format.value = "mp3";
  format.addEventListener("change", () => {
    localStorage.setItem("crate-format", format.value);
    drawOptions();
  });
  $("#bitrates").addEventListener("click", (event) => {
    const button = event.target.closest("button");
    if (!button) return;
    bitrate = Number(button.dataset.bitrate);
    localStorage.setItem("crate-bitrate", bitrate);
    drawOptions();
  });
  arrows($("#bitrates"));

  on("accounts", drawNote);
  on("accounts", onLink);
  drawOptions();
  const saved = localStorage.getItem("crate-source");
  setSource($(`#sources [data-source="${CSS.escape(saved ?? "")}"]`) ? saved : "link");
}


