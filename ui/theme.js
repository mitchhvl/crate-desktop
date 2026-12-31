// Runs before everything else.

// Nothing may change how all objects behave. Tauri can do this too, but does it to every
// window, and the sign-in pages of SoundCloud and Deezer do not survive that.
Object.freeze(Object.prototype);

// Before the page is drawn, so it never flashes in the wrong colours.
(() => {
  const saved = localStorage.getItem("crate-theme");
  const light = matchMedia("(prefers-color-scheme: light)").matches;
  document.documentElement.dataset.theme = saved === "light" || saved === "dark" ? saved : light ? "light" : "dark";
})();
