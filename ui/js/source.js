// Where the audio comes from, for music that is only known by name. There is a default
// in the settings; the form can differ from it, and the first download asks.

import { call } from "./api.js";
import { $, attempt, el } from "./dom.js";
import { on, set, state } from "./state.js";

export const SOURCES = {
  auto: "Best match",
  youtube_music: "YouTube Music",
  youtube: "YouTube",
  soundcloud: "SoundCloud",
};

/** What the user chose in the form, until the app closes. */
let chosen = null;
let openAccounts = () => {};

const usual = () => state.settings?.audio_source ?? "ask";
export const audioSource = () => chosen ?? usual();
const facts = (source) => state.accounts?.sources.find((s) => s.source === source);

/** "256 kbps with your account (Sam, Premium)" */
export function describeQuality({ quality, account }) {
  return account ? `up to ${quality}, with your account (${account})` : `up to ${quality}`;
}

function fill(select, value, first) {
  const options = Object.entries(SOURCES).map(([id, name]) => {
    const known = facts(id);
    return el("option", { value: id }, known ? `${name} · up to ${known.quality}` : name);
  });
  if (first) options.unshift(el("option", { value: "ask" }, first));
  select.replaceChildren(...options);
  select.value = value;
}

function drawHint(node, source, ...more) {
  const known = facts(source);
  const parts = known
    ? [known.detail, known.account && ` Uses your account (${known.account}).`, known.tip && ` ${known.tip}`, signIn(known)]
    : ["Crate asks you at the next download."];
  node.replaceChildren(...[...parts, ...more].flat().filter(Boolean));
}

/** The way to the account that makes a source better. */
const signIn = ({ improve }) =>
  improve && [" ", el("button", { class: "link", type: "button", onclick: () => openAccounts(improve) }, "Sign in")];

function draw() {
  if (!state.settings || !state.accounts) return;
  const current = audioSource();
  fill($("#audio-source"), current, usual() === "ask" && !chosen ? "Ask me at the next download" : null);
  const keep = el("button", { class: "link", type: "button", onclick: () => remember(current) }, "Make this the default");
  drawHint($("#audio-source-hint"), current, chosen && chosen !== usual() ? " " : null, chosen && chosen !== usual() ? keep : null);
  fill($("#set-source"), usual(), "Ask me at the next download");
  drawHint($("#set-source-hint"), usual());
}

async function remember(source) {
  const settings = await attempt(() => call("update_settings", { patch: { audio_source: source } }));
  if (!settings) return;
  chosen = null;
  set("settings", settings);
}

// ---- The question ----

let asking = null;

function choice(view, checked) {
  return el(
    "label",
    { class: "choice" },
    el("input", { type: "radio", name: "source", value: view.source, checked }),
    el(
      "span",
      { class: "grow" },
      el("b", {}, SOURCES[view.source]),
      el("small", {}, view.detail),
      view.account ? el("small", { class: "good" }, `Uses your account: ${view.account}`) : null,
      view.tip ? el("small", {}, view.tip) : null,
    ),
    el("span", { class: "pill pl-star" }, view.quality),
  );
}

/** Ask where the audio should come from. Resolves with nothing if the user backs out. */
function ask() {
  asking ??= new Promise((resolve) => {
    const dialog = $("#source-dialog");
    $("#source-choices").replaceChildren(...state.accounts.sources.map((view, n) => choice(view, n === 0)));
    $("#source-always").checked = false;
    const done = new AbortController();
    const finish = (source) => {
      done.abort();
      dialog.close();
      asking = null;
      resolve(source);
    };
    const { signal } = done;
    $("#source-form").addEventListener(
      "submit",
      async (event) => {
        event.preventDefault();
        const source = $("#source-choices input:checked").value;
        chosen = source;
        if ($("#source-always").checked) await remember(source);
        draw();
        finish(source);
      },
      { signal },
    );
    $("#source-cancel").addEventListener("click", () => finish(null), { signal });
    // The Escape key.
    dialog.addEventListener("cancel", () => finish(null), { signal });
    dialog.showModal();
  });
  return asking;
}

/** Do something that needs a source. Resolves with nothing if the user backs out. */
export async function withSource(action) {
  const result = await action(audioSource());
  if (!result.choose_source) return result;
  const source = await ask();
  return source ? action(source) : null;
}

export function startSource(goToAccounts) {
  openAccounts = goToAccounts;
  on("settings", draw);
  on("accounts", draw);
  $("#audio-source").addEventListener("change", (event) => {
    chosen = event.target.value;
    if (chosen === usual() || chosen === "ask") chosen = null;
    draw();
  });
}
