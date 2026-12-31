// The Logs tab. Lines are only sent while it is open.

import { call } from "./api.js";
import { $, attempt, el, put, show } from "./dom.js";

const LEVELS = ["debug", "info", "warning", "error"];
const MOST = 2000;
let open = false;

const threshold = () => Number($("#log-level").value);
const rank = (line) => LEVELS.indexOf(line.level);

function row(line) {
  const time = new Date(line.ts).toLocaleTimeString("en-GB");
  const node = el(
    "div",
    { class: line.level },
    el("span", { class: "time" }, `${time} ${line.source.padEnd(8)} `),
    line.message,
  );
  node.rank = rank(line);
  show(node, node.rank >= threshold());
  return node;
}

function count() {
  const rows = [...$("#log-lines").children];
  put($("#log-count"), "textContent", `${rows.filter((r) => !r.hidden).length} of ${rows.length}`);
}

export function addLines(lines) {
  if (!open || !lines.length) return;
  const box = $("#log-lines");
  box.append(...lines.map(row));
  while (box.childElementCount > MOST) box.firstElementChild.remove();
  if ($("#log-scroll").checked) box.scrollTop = box.scrollHeight;
  count();
}

/** Called whenever the tab opens or closes. */
export async function watchLogs(on) {
  if (on === open) return;
  open = on;
  const lines = await attempt(() => call("watch_logs", { on }));
  if (!on || !open) return;
  $("#log-lines").replaceChildren();
  addLines(lines ?? []);
  count();
}

export function startLogs() {
  $("#log-level").addEventListener("change", () => {
    for (const node of $("#log-lines").children) show(node, node.rank >= threshold());
    count();
  });
  $("#log-clear").addEventListener("click", async () => {
    await attempt(() => call("clear_logs"));
    $("#log-lines").replaceChildren();
    count();
  });
  $("#log-copy").addEventListener("click", (event) => {
    const text = [...$("#log-lines").children].filter((r) => !r.hidden).map((r) => r.textContent);
    navigator.clipboard.writeText(text.join("\n"));
    event.target.textContent = "Copied";
    setTimeout(() => (event.target.textContent = "Copy"), 1500);
  });
}
