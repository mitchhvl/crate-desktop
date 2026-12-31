// The Accounts tab. Secrets go to the engine once and never come back to this page.

import { call } from "./api.js";
import { $, $$, arrows, attempt, choose, confirmed, copy, el, pill, plural, put, show, toast, PLATFORMS } from "./dom.js";
import { on, set, standing, state } from "./state.js";

/** Sites where Crate signs in through a window of its own. They share one panel. */
const SITES = {
  youtube: {
    address: "youtube.com",
    why: "For better sound: 256 kbps instead of 160 with YouTube Premium. Also for fewer interruptions, and for your own playlists on YouTube Music.",
    trouble: "Does Google say that this browser or app may not be secure? Then it does not allow signing in here, and a cookies.txt file is the way to do it.",
    file: " Do that in a private window and close it right after, without signing out: YouTube renews the sign-in of a window you keep using, and then the file stops working.",
    worth: { true: "This account has YouTube Premium: music comes in at up to 256 kbps.", false: "This account has no YouTube Premium, so music comes in at up to 160 kbps." },
  },
  soundcloud: {
    address: "soundcloud.com",
    why: "For the original file (often WAV) where the artist offers it as a download, 256 kbps with Go+, and your own playlists.",
    trouble: "Do the buttons of Google, Apple or Facebook not work here? Use your email address, or a cookies.txt file.",
    worth: { true: "This account has Go+: music comes in at up to 256 kbps." },
  },
  deezer: {
    address: "deezer.com",
    why: "For your own playlists, albums and favourite tracks. Deezer links and searching work without an account. The audio comes from the source you choose, as Deezer does not let other apps download its music.",
    trouble: "Do the buttons of Google, Apple or Facebook not work here? Use your email address, or a cookies.txt file.",
  },
  bandcamp: {
    address: "bandcamp.com",
    why: "Only for pages that are not open to everyone. Bandcamp gives the full quality to those who buy the music there.",
    trouble: "Does it not work here? Then use a cookies.txt file.",
  },
};
const SERVICES = ["tidal", "spotify", ...Object.keys(SITES)];
let site = "youtube";
/** Sites with a sign-in window open. */
const waiting = new Set();

export function openAccount(name) {
  document.dispatchEvent(new CustomEvent("open-tab", { detail: "accounts" }));
  choose($$("#account-tabs button"), $(`#account-tabs [data-account="${name}"]`));
  const panelName = name in SITES ? "site" : name;
  for (const panel of $$("[data-account-panel]")) show(panel, panel.dataset.accountPanel === panelName);
  if (name in SITES && name !== site) {
    site = name;
    $("#cookie-text").value = "";
    $("#cookie-add").disabled = true;
    $("#site-file").open = false;
    if (state.accounts) drawSite(state.accounts);
  }
}

/** Run a command that answers with the new state of the accounts. */
async function change(command, args, button) {
  const accounts = await attempt(() => call(command, args), button);
  if (accounts) set("accounts", accounts);
  return Boolean(accounts);
}

async function signOut(service, button) {
  const name = PLATFORMS[service];
  const text = `Crate forgets this sign-in and removes it from this computer. Your downloads and your playlists at ${name} stay as they are.`;
  if (!(await confirmed(`Sign out of ${name}?`, text, "Sign out"))) return;
  const command = service in SITES ? "remove_cookies" : "logout";
  if (await change(command, { platform: service }, button)) toast(`You are signed out of ${name}.`);
}

/** Services with an official way to sign in: the browser opens and the engine waits for it. */
function drawLinked(service, { linked, ended, signing_in, profile }) {
  show($(`#${service}-linked`), linked && !signing_in);
  show($(`#${service}-setup`), !signing_in && (!linked || ended));
  show($(`#${service}-waiting`), signing_in);
  const who = [profile?.username, profile?.country].filter(Boolean).join(" · ");
  put($(`#${service}-user`), "textContent", who || PLATFORMS[service]);
  const line = $(`#${service}-state`);
  put(line, "textContent", ended ? `${PLATFORMS[service]} ended this sign-in; sign in again below` : "signed in");
  put(line, "className", ended ? "bad" : "good");
}

async function signIn(service, command, args) {
  drawLinked(service, { ...state.accounts[service], signing_in: true });
  if (await change(command, args)) toast(`You are signed in to ${PLATFORMS[service]}.`, "good");
  else set("accounts", await call("accounts"));
}

function startSignIn() {
  document.addEventListener("click", (event) => {
    const { loginReopen, loginCancel } = event.target.closest("[data-login-reopen], [data-login-cancel]")?.dataset ?? {};
    if (loginReopen) attempt(() => call("login_reopen", { platform: loginReopen }), event.target);
    if (loginCancel) attempt(() => call("login_cancel", { platform: loginCancel }), event.target);
  });
  for (const service of ["tidal", "spotify"]) {
    $(`#${service}-logout`).addEventListener("click", (event) => signOut(service, event.target));
  }
}

// ---- TIDAL ----

/** What Crate can ask for, and what it is good for. */
const RIGHTS = {
  "playlists.read": "your playlists",
  "playlists.write": "copying playlists to TIDAL",
  "collection.read": "your albums and liked tracks",
  "search.read": "searching TIDAL, and finding songs there when copying",
};
const BASICS = ["playlists.read", "playlists.write", "collection.read"];
/** What it asks for right now. */
let asked = BASICS;

/** TIDAL refuses everything if one thing is not switched on, and does not say which. So
 *  leave out one at a time, starting with what is missed the least. */
export function less(scopes) {
  if (scopes.length > 1) {
    const extra = ["search.read", "collection.read", "playlists.write"].find((scope) => scopes.includes(scope));
    return scopes.filter((scope) => scope !== extra);
  }
  return scopes[0] === "playlists.read" ? ["collection.read"] : [];
}

function drawTidal(account) {
  drawLinked("tidal", account);
  put($("#tidal-redirect-check"), "textContent", $("#tidal-redirect").value.trim());
  const allowed = account.scopes;
  show($("#tidal-rights"), Boolean(allowed) && !account.ended);
  if (!allowed) return;
  const right = ([scope, purpose]) =>
    el("li", { class: allowed.includes(scope) ? null : "off" }, `${purpose} `, el("span", { class: "mono hint" }, scope));
  $("#tidal-rights-list").replaceChildren(...Object.entries(RIGHTS).map(right));
  show($("#tidal-missing"), Object.keys(RIGHTS).some((scope) => !allowed.includes(scope)));
}

function connectTidal(scopes) {
  const clientId = $("#tidal-client").value.trim();
  const redirectUri = $("#tidal-redirect").value.trim();
  if (!clientId) return toast("Fill in the Client ID of your TIDAL app first.", "error");
  asked = scopes;
  put($("#tidal-asked"), "textContent", scopes.join(", "));
  // With a redirect address elsewhere the browser cannot come back to us by itself.
  const automatic = /^http:\/\/(127\.0\.0\.1|localhost|\[::1\])[:/]/.test(redirectUri);
  show($("#tidal-paste-form"), !automatic);
  $("#tidal-paste").value = "";
  signIn("tidal", "tidal_login", { clientId, redirectUri, scopes });
}

/** Sign in from the start, with all that should work. */
function beginTidal(scopes) {
  show($("#tidal-nothing"), false);
  show($("#tidal-less"), true);
  connectTidal(scopes);
}

function startTidal(settings) {
  $("#tidal-client").value = settings.tidal_client_id;
  $("#tidal-redirect").value = settings.tidal_redirect_uri;
  put($("#tidal-redirect-copy"), "textContent", settings.tidal_redirect_uri);
  $("#tidal-search").checked = settings.tidal_scopes.includes("search.read");
  $("#tidal-setup").addEventListener("submit", (event) => {
    event.preventDefault();
    beginTidal($("#tidal-search").checked ? [...BASICS, "search.read"] : BASICS);
  });
  $("#tidal-more").addEventListener("click", () => beginTidal(Object.keys(RIGHTS)));
  $("#tidal-less").addEventListener("click", () => {
    const rest = less(asked);
    // Nothing is left to leave out, so the user has to switch something on first.
    show($("#tidal-nothing"), !rest.length);
    show($("#tidal-less"), rest.length > 0);
    connectTidal(rest.length ? rest : BASICS);
  });
  $("#tidal-paste-form").addEventListener("submit", (event) => {
    event.preventDefault();
    attempt(() => call("tidal_paste", { address: $("#tidal-paste").value.trim() }), event.submitter);
  });
  $("#tidal-redirect-copy").addEventListener("click", (event) => copy($("#tidal-redirect").value, event.target));
  $("#tidal-redirect").addEventListener("input", (event) => {
    put($("#tidal-redirect-copy"), "textContent", event.target.value.trim());
  });
}

// ---- Spotify ----

function drawSpotify(account, keys) {
  drawLinked("spotify", account);
  show($("#spotify-keys"), !account.linked && !account.signing_in);
  const status = $("#spotify-status");
  show(status, keys);
  put(status, "textContent", "Keys saved");
  put(status, "className", "pill pl-spotify");
  show($("#spotify-remove"), keys);
  put($("#spotify-secret"), "placeholder", keys ? "saved; fill in to replace" : "Client Secret");
}

function startSpotify(settings) {
  $("#spotify-id").value = settings.spotify_client_id;
  $("#spotify-setup").addEventListener("submit", (event) => {
    event.preventDefault();
    const clientId = $("#spotify-id").value.trim();
    if (!clientId) return toast("Fill in the Client ID of your Spotify app first.", "error");
    signIn("spotify", "spotify_login", { clientId });
  });
  $("#spotify-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    const [id, secret] = [$("#spotify-id").value.trim(), $("#spotify-secret").value.trim()];
    if (await change("set_spotify", { id, secret }, $("#spotify-save"))) {
      $("#spotify-secret").value = "";
      toast("Your Spotify keys work and are saved.", "good");
    }
  });
  $("#spotify-remove").addEventListener("click", async ({ target }) => {
    const text = "Crate removes the Client ID and the Client Secret from this computer. Your app at Spotify stays.";
    if (!(await confirmed("Remove your Spotify keys?", text, "Remove"))) return;
    if (await change("remove_spotify", {}, target)) $("#spotify-id").value = "";
  });
  $("#spotify-redirect").addEventListener("click", (event) => copy(event.target.textContent, event.target));
}

// ---- YouTube, SoundCloud, Deezer and Bandcamp ----

/** How the sign-in of a site is doing, and whether that is good. */
function condition(cookie) {
  const name = PLATFORMS[cookie.platform];
  if (cookie.expired) return ["this sign-in has expired; sign in again", "bad"];
  if (!cookie.signed_in) return [`${name} does not accept this sign-in any more; sign in again`, "bad"];
  // Sites end most sign-ins long before the date they come with, so only an end that is
  // near says something.
  const days = cookie.expires_at ? Math.ceil((cookie.expires_at - Date.now()) / 864e5) : Infinity;
  return days <= 14 ? [`signed in, for another ${plural(days, "day")}`, "warn"] : ["signed in", "good"];
}

function drawSite({ cookies }) {
  const { address, why, trouble, worth, file } = SITES[site];
  const name = PLATFORMS[site];
  const cookie = cookies.find((c) => c.platform === site);
  const busy = waiting.has(site);
  const good = standing(site) === "on";

  show($("#site-linked"), Boolean(cookie) && !busy);
  if (cookie) {
    const { profile } = cookie;
    const [text, className] = condition(cookie);
    $("#site-pill").replaceChildren(pill(site));
    put($("#site-user"), "textContent", [profile?.name ?? name, profile?.plan].filter(Boolean).join(" · "));
    put($("#site-state"), "textContent", text);
    put($("#site-state"), "className", className);
  }
  const value = (good && !busy && worth?.[cookie.profile?.premium]) || "";
  show($("#site-worth"), Boolean(value));
  put($("#site-worth"), "textContent", value);
  put($("#site-why"), "textContent", why);
  show($("#site-setup"), !busy && !good);
  put($("#site-login"), "textContent", `Sign in to ${name}${cookie ? " again" : ""}`);
  put(
    $("#site-how"),
    "textContent",
    `Crate opens a window with ${name}'s own page. It sees by itself that you are signed in, keeps only the cookies of ${address}, and closes the window. Your password stays between you and ${name}.`,
  );
  show($("#site-waiting"), busy);
  put($("#site-trouble"), "textContent", trouble);
  show($("#site-file"), !good);
  put($("#site-file-hint"), "textContent", file ?? "");
  put($("#site-name"), "textContent", address);
}

async function signInToSite(platform) {
  waiting.add(platform);
  drawSite(state.accounts);
  const accounts = await attempt(() => call("site_login", { platform }));
  waiting.delete(platform);
  if (accounts) toast(`You are signed in to ${PLATFORMS[platform]}.`, "good");
  set("accounts", accounts ?? state.accounts);
}

function startSites() {
  $("#site-login").addEventListener("click", () => signInToSite(site));
  $("#site-show").addEventListener("click", (e) => attempt(() => call("login_reopen", { platform: site }), e.target));
  $("#site-cancel").addEventListener("click", (e) => attempt(() => call("login_cancel", { platform: site }), e.target));
  $("#site-logout").addEventListener("click", (e) => signOut(site, e.target));

  const text = $("#cookie-text");
  const check = () => put($("#cookie-add"), "disabled", !text.value.trim());
  text.addEventListener("input", check);
  $("#cookie-upload").addEventListener("click", () => $("#cookie-file").click());
  $("#cookie-file").addEventListener("change", async (event) => {
    const file = event.target.files[0];
    event.target.value = "";
    if (!file) return;
    if (file.size > 5e6) return toast("That file is too large to be a cookies.txt.", "error");
    text.value = await file.text();
    check();
  });
  $("#cookie-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    const platform = site;
    const added = await attempt(() => call("add_cookies", { platform, text: text.value }), $("#cookie-add"));
    if (added) {
      text.value = "";
      // What is wrong with it is said below, so not twice.
      known[platform] = undefined;
      set("accounts", added.accounts);
      toast(added.warning ?? `You are signed in to ${PLATFORMS[platform]}.`, added.warning ? "error" : "good");
    }
    check();
  });
}

// ----

/** How every account was doing the last time. */
const known = {};

function drawAccounts(accounts) {
  drawTidal(accounts.tidal);
  drawSpotify(accounts.spotify, accounts.spotify_keys);
  drawSite(accounts);
  put($("#keeper"), "textContent", `Everything here is stored encrypted on this computer. The key is kept in ${accounts.keeper}.`);

  const shown = [];
  for (const service of SERVICES) {
    const name = PLATFORMS[service];
    const now = standing(service);
    const keys = service === "spotify" && accounts.spotify_keys;
    const says = { on: "signed in", over: "sign in again", off: keys ? "not signed in, but Crate has your keys" : "not signed in" }[now];
    const tab = $(`#account-tabs [data-account="${service}"]`);
    put(tab, "title", `${name}: ${says}`);
    $(".dot", tab).setAttribute("aria-label", says);
    $(".dot", tab).classList.toggle("dot-on", now === "on");
    if (now !== "off" || keys) {
      const look = `pill pl-${service}${now === "over" ? " pill-over" : ""}`;
      shown.push(el("button", { class: look, type: "button", title: `${name}: ${says}`, onclick: () => openAccount(service) }, name));
    }
    if (known[service] === "on" && now === "over") {
      toast(`${name} does not accept your sign-in any more. Sign in again under Accounts → ${name}.`, "error");
    }
    known[service] = now;
  }
  $("#account-pills").replaceChildren(...shown);
}

export function startAccounts(settings) {
  startSignIn();
  startTidal(settings);
  startSpotify(settings);
  startSites();
  $("#account-tabs").addEventListener("click", (event) => {
    const button = event.target.closest("button");
    if (button) openAccount(button.dataset.account);
  });
  arrows($("#account-tabs"));
  choose($$("#account-tabs button"), $("#account-tabs [data-account=tidal]"));
  on("accounts", drawAccounts);
}

/** Ask once, on the first start, whether the user wants to add an account. */
export function welcome() {
  const { settings, accounts } = state;
  if (settings.account_prompt_dismissed || accounts.tidal.linked || accounts.spotify.linked || accounts.spotify_keys || accounts.cookies.length) return;
  const dialog = $("#welcome");
  dialog.addEventListener("close", () => {
    call("update_settings", { patch: { account_prompt_dismissed: true } }).catch(() => {});
  });
  $("#welcome-skip").addEventListener("click", () => dialog.close());
  $("#welcome-accounts").addEventListener("click", () => {
    dialog.close();
    openAccount("youtube");
  });
  dialog.showModal();
}
