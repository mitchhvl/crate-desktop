// Small helpers for building the page. Text from the outside world only ever goes in as
// text, never as HTML.

export const $ = (selector, root = document) => root.querySelector(selector);
export const $$ = (selector, root = document) => [...root.querySelectorAll(selector)];

export function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(props)) {
    if (value === undefined || value === null || value === false) continue;
    if (key === "class") node.className = value;
    else if (key.startsWith("on")) node.addEventListener(key.slice(2), value);
    else if (key in node) node[key] = value;
    else node.setAttribute(key, value === true ? "" : value);
  }
  node.append(...children.flat().filter((c) => c !== null && c !== undefined && c !== false));
  return node;
}

export const small = (text, onclick, props = {}) =>
  el("button", { type: "button", class: "btn btn-small btn-ghost", onclick, ...props }, text);

/** Change a property only when it is different: writing to the page is what costs time. */
export function put(node, key, value) {
  if (node[key] !== value) node[key] = value;
}

export const show = (node, visible) => put(node, "hidden", !visible);

export function image(url, className) {
  const node = el("img", { class: className, alt: "", loading: "lazy", decoding: "async", referrerPolicy: "no-referrer" });
  node.addEventListener("error", () => node.classList.add("broken"));
  node.addEventListener("load", () => node.classList.remove("broken"));
  node.src = url;
  return node;
}

/** Mark one of a group of buttons as the chosen one. */
export function choose(buttons, chosen, attribute = "aria-selected") {
  for (const button of buttons) {
    const on = button === chosen;
    button.setAttribute(attribute, String(on));
    button.tabIndex = on ? 0 : -1;
  }
}

/** Let the arrow keys move through a group of buttons, as people expect from tabs. */
export function arrows(container) {
  container.addEventListener("keydown", (event) => {
    const step = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[event.key];
    if (!step) return;
    const buttons = $$("button", container).filter((b) => !b.hidden && !b.disabled);
    const next = buttons[(buttons.indexOf(document.activeElement) + step + buttons.length) % buttons.length];
    event.preventDefault();
    next?.focus();
    next?.click();
  });
}

export function toast(message, kind = "info") {
  const node = el("div", { class: `toast toast-${kind}` }, message);
  const box = $("#toasts");
  box.append(node);
  while (box.children.length > 4) box.firstChild.remove();
  node.addEventListener("click", () => node.remove());
  setTimeout(() => node.remove(), kind === "error" ? 9000 : 3000);
}

/** Ask before doing something that cannot be undone with one click. */
export function confirmed(title, text, yes) {
  const dialog = $("#confirm");
  put($("#confirm-title"), "textContent", title);
  put($("#confirm-text"), "textContent", text);
  put($("#confirm-yes"), "textContent", yes);
  $("#confirm-yes").onclick = () => dialog.close("yes");
  $("#confirm-no").onclick = () => dialog.close("no");
  dialog.returnValue = "";
  dialog.showModal();
  $("#confirm-no").focus();
  // Also when the user presses Escape.
  return new Promise((done) => dialog.addEventListener("close", () => done(dialog.returnValue === "yes"), { once: true }));
}

/** Run something the user asked for and tell them if it fails. */
export async function attempt(action, button) {
  if (button) button.disabled = true;
  try {
    return await action();
  } catch (error) {
    if (!error.cancelled) toast(error.message, "error");
    return undefined;
  } finally {
    if (button) button.disabled = false;
  }
}

export async function copy(text, button) {
  await navigator.clipboard.writeText(text);
  button.classList.add("copied");
  setTimeout(() => button.classList.remove("copied"), 1500);
}

export const PLATFORMS = {
  youtube: "YouTube",
  youtube_music: "YT Music",
  spotify: "Spotify",
  tidal: "TIDAL",
  deezer: "Deezer",
  soundcloud: "SoundCloud",
  bandcamp: "Bandcamp",
  unknown: "Other site",
};

export const pill = (platform) => el("span", { class: `pill pl-${platform}` }, PLATFORMS[platform] ?? platform);

export function clock(seconds) {
  const total = Math.max(0, Math.round(seconds ?? 0));
  const pad = (n) => String(n).padStart(2, "0");
  const [h, m, s] = [Math.floor(total / 3600), Math.floor(total / 60) % 60, total % 60];
  return h ? `${h}:${pad(m)}:${pad(s)}` : `${m}:${pad(s)}`;
}

export function speed(bytes) {
  if (!bytes) return "";
  return bytes >= 1e6 ? `${(bytes / 1e6).toFixed(1)} MB/s` : `${Math.round(bytes / 1e3)} kB/s`;
}

export const plural = (n, word) => `${n} ${word}${n === 1 ? "" : "s"}`;
