// What several parts of the page need to know. Anyone can listen for changes.

export const state = { settings: null, accounts: null, tools: null };

const listeners = {};

export function on(key, listener) {
  (listeners[key] ??= []).push(listener);
}

export function set(key, value) {
  state[key] = value;
  for (const listener of listeners[key] ?? []) listener(value);
}

/** How the account at a service is doing: "on", "off", or "over" if it has stopped working. */
export function standing(service) {
  const site = service === "youtube_music" ? "youtube" : service;
  const { accounts } = state;
  if (!accounts) return "off";
  const linked = accounts[site];
  if (linked) return !linked.linked ? "off" : linked.ended ? "over" : "on";
  const cookie = accounts.cookies.find((c) => c.platform === site);
  if (!cookie) return "off";
  return cookie.signed_in && !cookie.expired ? "on" : "over";
}

/** Can Crate get at the user's own things there? */
export const signedIn = (service) => standing(service) === "on";

/** TIDAL only lets an app search, and find songs there, if the user switched that on. */
export const searchesTidal = () => Boolean(state.accounts?.tidal.scopes?.includes("search.read"));
