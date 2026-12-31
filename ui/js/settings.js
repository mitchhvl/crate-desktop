// The Settings tab, the folder in the header, and the programs Crate relies on.

import { call } from "./api.js";
import { $, $$, attempt, confirmed, el, plural, put, show, toast } from "./dom.js";
import { on, set, state } from "./state.js";

const TOOLS = {
  ytdlp: ["yt-dlp", "fetches the audio"],
  ffmpeg: ["ffmpeg", "converts it to your format"],
  js: ["JavaScript runtime", "YouTube needs one of these: deno, node or quickjs"],
};
const progress = new Map();

async function save(patch) {
  const settings = await attempt(() => call("update_settings", { patch }));
  // Also after a refusal, to put the old value back.
  set("settings", settings ?? state.settings);
  if (!settings) return;
  put($("#settings-saved"), "textContent", "Saved.");
  clearTimeout(save.timer);
  save.timer = setTimeout(() => put($("#settings-saved"), "textContent", ""), 2000);
}

async function pickFolder(event) {
  const settings = await attempt(() => call("pick_folder"), event.currentTarget);
  if (settings) set("settings", settings);
}

function drawSettings(settings) {
  for (const input of $$("[data-setting]")) {
    const value = settings[input.dataset.setting];
    if (input.type === "checkbox") input.checked = value;
    else if (input !== document.activeElement || input.value !== String(value)) input.value = value;
  }
  const path = settings.download_dir;
  const short = path.replace(/^\/(Users|home)\/[^/]+/, "~");
  put($("#folder-path"), "textContent", short.length > 34 ? `…${short.slice(-33)}` : short);
  put($("#folder-path"), "title", path);
  show($("#tabs [data-tab=logs]"), settings.show_logs);
}

/** Say how much Crate remembers. The number changes all the time, so it asks every time. */
export async function drawHistory() {
  const size = await call("history_size").catch(() => 0);
  const count = size === 1 ? "the track" : `the ${plural(size.toLocaleString("en"), "track")}`;
  const text = size
    ? `Crate skips what is in your folder, and ${count} it remembers, also after you moved or renamed the files.`
    : "Crate skips what is in your folder, and remembers what it downloaded.";
  put($("#history-size"), "textContent", text);
  put($("#history-forget"), "disabled", !size);
}

async function forgetHistory({ target }) {
  const text = "Tracks that are not in your download folder count as new from then on. Your music stays where it is.";
  if (!(await confirmed("Forget what was downloaded before?", text, "Forget"))) return;
  await attempt(() => call("forget_history"), target);
  drawHistory();
}

// ---- Tools ----

async function install(kind) {
  progress.set(kind, 0);
  drawTools();
  const tools = await attempt(() => call("install_tool", { kind }));
  progress.delete(kind);
  if (tools) {
    set("tools", tools);
    toast(`${TOOLS[kind][0]} is ready.`, "good");
  } else drawTools();
}

export function installing(kind, fraction) {
  if (!progress.has(kind)) return;
  progress.set(kind, fraction);
  drawTools();
}

function installButton(kind, text) {
  const fraction = progress.get(kind);
  const busy = fraction !== undefined;
  return el(
    "button",
    { class: "btn btn-small btn-primary", disabled: busy, onclick: () => install(kind) },
    busy ? `${Math.round(fraction * 100)}%` : text,
  );
}

function drawTools() {
  const tools = state.tools ?? [];
  $("#tool-list").replaceChildren(
    ...tools.map((tool) => {
      const [name, purpose] = TOOLS[tool.kind];
      const found = tool.version ? `${tool.name} ${tool.version}${tool.outdated ? ", out of date" : ""}` : "not found";
      return el(
        "div",
        { class: "account-card" },
        el(
          "div",
          { class: "grow" },
          name,
          el("small", { class: tool.version && !tool.outdated ? "" : "warn", title: tool.path }, `${found} · ${purpose}`),
        ),
        tool.version && !tool.managed && !tool.outdated
          ? el("span", { class: "hint", title: "Installed by you, so Crate leaves it alone" }, "your own")
          : installButton(tool.kind, tool.version ? "Update" : "Install"),
      );
    }),
  );
  // Without these nothing works, so say so where nobody can miss it.
  const missing = tools.filter((tool) => !tool.version);
  const banner = $("#tools-banner");
  show(banner, missing.length > 0);
  if (missing.length) {
    const names = missing.map((tool) => (tool.kind === "js" ? "a JavaScript runtime" : TOOLS[tool.kind][0]));
    banner.replaceChildren(
      el("span", { class: "grow" }, `Crate still needs ${names.join(" and ")} to download music.`),
      ...missing.map((tool) => installButton(tool.kind, `Install ${TOOLS[tool.kind][0]}`)),
    );
  }
}

export function startSettings() {
  on("settings", drawSettings);
  on("tools", drawTools);
  for (const input of $$("[data-setting]")) {
    input.addEventListener("change", () => {
      let value = input.type === "checkbox" ? input.checked : input.value.trim();
      if (input.type === "number") {
        value = input.valueAsNumber;
        if (Number.isNaN(value)) return set("settings", state.settings);
      }
      save({ [input.dataset.setting]: value });
    });
  }
  $("#folder-change").addEventListener("click", pickFolder);
  $("#settings-browse").addEventListener("click", pickFolder);
  $("#history-forget").addEventListener("click", forgetHistory);
  $("#folder-open").addEventListener("click", (e) => attempt(() => call("open_folder"), e.currentTarget));
  call("tools").then((tools) => set("tools", tools));
}
