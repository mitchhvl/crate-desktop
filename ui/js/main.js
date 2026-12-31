// Puts the page together: connect to the engine, draw what it knows, follow its events.

import { call, subscribe } from "./api.js";
import { $, $$, arrows, attempt, choose, plural, put, show, speed, toast } from "./dom.js";
import { openAccount, startAccounts, welcome } from "./accounts.js";
import { copying, updateCopies, updateCopyRows } from "./copies.js";
import { startDownload, updateReading } from "./download.js";
import { addLines, startLogs, watchLogs } from "./logs.js";
import { showPlaylists, startPlaylists, updatePairs } from "./playlists.js";
import { startQueue, updateJobs, updateTracks } from "./queue.js";
import { syncing, updateRound } from "./round.js";
import { scanning, startScan, updateScans } from "./scan.js";
import { drawHistory, installing, startSettings } from "./settings.js";
import { startSource } from "./source.js";
import { on, set } from "./state.js";
import { startZoom } from "./zoom.js";

function openTab(name) {
  choose($$("#tabs button"), $(`#tabs [data-tab="${name}"]`));
  for (const panel of $$("[data-panel]")) show(panel, panel.dataset.panel === name);
  watchLogs(name === "logs");
  showPlaylists(name === "playlists");
  if (name === "settings") drawHistory();
}

let downloads = 0;
let rate = 0;

function drawActivity() {
  const lists = syncing() ? "syncing playlists" : copying() && "copying a playlist";
  const busy = [scanning() && "scanning a set", lists];
  const parts = [downloads && plural(downloads, "active job"), ...busy, speed(rate)];
  put($("#activity"), "textContent", parts.filter(Boolean).map((part) => `· ${part}`).join(" "));
  $("#eq").classList.toggle("active", downloads > 0 || busy.some(Boolean));
}

function onEvent(event) {
  switch (event.type) {
    case "jobs":
      return updateJobs(event.jobs, event.removed);
    case "tracks":
      return updateTracks(event.job, event.tracks);
    case "scans":
      updateScans(event.scans, event.removed);
      return drawActivity();
    case "copies":
      return updateCopies(event.copies, event.removed);
    case "copy_rows":
      return updateCopyRows(event);
    case "pairs":
      return updatePairs(event.pairs, event.plans);
    case "round":
      return updateRound(event.round);
    case "reading":
      return updateReading(event);
    case "logs":
      return addLines(event.lines);
    case "accounts":
      return set("accounts", event.accounts);
    case "install":
      return installing(event.tool, event.progress);
  }
}

async function start() {
  const connection = subscribe(onEvent);
  const snapshot = await connection.snapshot;

  $("#tabs").addEventListener("click", (event) => {
    const button = event.target.closest("button");
    if (button) openTab(button.dataset.tab);
  });
  arrows($("#tabs"));
  document.addEventListener("open-tab", (event) => openTab(event.detail));
  document.addEventListener("click", (event) => {
    const help = event.target.closest("[data-help]");
    if (help) attempt(() => call("open_help", { topic: help.dataset.help }));
  });
  $("#theme-toggle").addEventListener("click", () => {
    const theme = document.documentElement.dataset.theme === "light" ? "dark" : "light";
    document.documentElement.dataset.theme = theme;
    localStorage.setItem("crate-theme", theme);
  });
  on("settings", (settings) => {
    if (!settings.show_logs && $("#tabs [data-tab=logs]").ariaSelected === "true") openTab("settings");
  });

  startQueue((active, bytes) => {
    [downloads, rate] = [active, bytes];
    drawActivity();
  });
  startSource(openAccount);
  startDownload(openAccount);
  startScan();
  startPlaylists(openAccount);
  on("copies", drawActivity);
  on("round", drawActivity);
  startAccounts(snapshot.settings);
  startSettings();
  startLogs();
  startZoom(snapshot.settings.zoom);
  openTab("download");

  put($("#version"), "textContent", `v${snapshot.version}`);
  set("settings", snapshot.settings);
  set("accounts", snapshot.accounts);
  updateJobs(snapshot.jobs);
  updateScans(snapshot.scans);
  updateRound(snapshot.round);
  updateCopies(snapshot.copies);
  updatePairs(snapshot.pairs, snapshot.plans);
  connection.begin();
  welcome();
}

start().catch((error) => toast(`Crate could not start: ${error.message}`, "error"));
