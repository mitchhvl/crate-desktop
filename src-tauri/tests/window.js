// Runs inside the window; see window.rs. Every failed check ends up in the outcome.
(async () => {
  const failures = [];
  /** How far it got, and what took long to get there. */
  window.testStep = [];
  let before = performance.now();
  const check = (name, ok, detail = "") => {
    const took = Math.round(performance.now() - before);
    before += took;
    window.testStep = [...window.testStep.filter((step) => step.includes(" ms")), took > 700 ? `${name}: ${took} ms` : name];
    if (!ok) failures.push(`${name} ${detail}`);
  };
  const $ = (selector) => document.querySelector(selector);
  // Not with setTimeout: that runs once a second while the window is in the background.
  const tick = () =>
    new Promise((done) => {
      const { port1, port2 } = new MessageChannel();
      port1.onmessage = done;
      port2.postMessage(0);
    });
  const until = async (condition, ms = 10_000) => {
    const end = performance.now() + ms;
    while (!condition() && performance.now() < end) await tick();
    return Boolean(condition());
  };
  const wait = (ms) => until(() => false, ms);
  const refused = async (command, args) => {
    try {
      await window.__TAURI__.core.invoke(command, args);
      return false;
    } catch {
      return true;
    }
  };
  const fill = (selector, value, event = "input") => {
    $(selector).value = value;
    $(selector).dispatchEvent(new Event(event, { bubbles: true }));
  };

  try {
    // ---- The page works ----
    check("the styles are loaded", getComputedStyle(document.body).display === "flex");
    check("the engine is ready", /^v\d+\.\d+/.test($("#version").textContent));
    check("the clipboard is available", typeof navigator.clipboard?.writeText === "function");
    check("the first start asks about accounts", $("#welcome").open);
    $("#welcome-skip").click();

    fill("#link", "https://tidal.com/browse/track/1");
    check("links are recognised", await until(() => $("#link-platform").textContent === "TIDAL"));

    fill("[data-setting=download_dir]", window.testMusic, "change");
    check("settings are saved", await until(() => $("#folder-path").title === window.testMusic), $("#folder-path").title);
    fill("[data-setting=yt_concurrent]", "99", "change");
    check("nonsense is refused", await until(() => $("#toasts .toast-error")));
    check("and put back", $("[data-setting=yt_concurrent]").value !== "99");

    const before = $("[data-setting=show_logs]").checked;
    if (!before) $("[data-setting=show_logs]").click();
    check("the logs can be shown", await until(() => !$("[data-tab=logs]").hidden));
    $("[data-tab=logs]").click();
    check("log lines arrive", await until(() => $("#log-lines").childElementCount > 0));

    fill("#link", "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    $("#add").click();
    check("a download gets a card", await until(() => $(".card")));
    $(".card .card-head .btn").click();
    check("it can be cancelled", await until(() => $(".card-status")?.textContent === "cancelled"), $(".card")?.textContent);
    $("#queue-clear").click();
    check("finished cards can be cleared", await until(() => !$(".card")));

    // ---- Where the audio comes from ----
    const { set, state } = await import("./js/state.js");
    const song = "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT";
    check("there is a source for everyone", $("#audio-source").options.length === 5 && /kbps/.test($("#audio-source").textContent));
    fill("#link", song);
    check("it says where the audio comes from", await until(() => $("#link-hint").textContent.startsWith("Spotify tells")));
    $("#add").click();
    check("the first download asks for a source", await until(() => $("#source-dialog").open));
    check("with the quality of each", document.querySelectorAll("#source-choices .choice .pill").length === 4);
    $("#source-cancel").click();
    await wait(50);
    check("and can be called off", !$("#source-dialog").open && !$(".card") && $("#link").value === song);
    $("#add").click();
    await until(() => $("#source-dialog").open);
    $("#source-choices [value=soundcloud]").click();
    $("#source-always").checked = true;
    $("#source-dialog .btn-primary").click();
    check("then the download starts", await until(() => $(".card .pl-spotify")));
    check("the choice is remembered", state.settings.audio_source === "soundcloud" && $("#audio-source").value === "soundcloud");
    fill("#audio-source", "youtube", "change");
    check("another one for now", /Make this the default/.test($("#audio-source-hint").textContent) && $("#set-source").value === "soundcloud");
    $(".card .card-head .btn").click();
    await until(() => $(".card-status")?.textContent !== "preparing" && $(".card-status")?.textContent !== "queued");
    fill("#link", song);
    $("#add").click();
    check("it does not ask again", (await until(() => document.querySelectorAll(".card").length === 2)) && !$("#source-dialog").open);
    document.querySelectorAll(".card .card-head .btn").forEach((button) => button.click());
    await until(() => {
      $("#queue-clear").click();
      return !$(".card");
    });
    fill("[data-setting=audio_source]", "ask", "change");
    check("the default can be changed later", await until(() => state.settings.audio_source === "ask"));
    fill("#format", "aiff", "change");
    check("AIFF has no bitrate", $("#bitrates button").disabled && /AIFF/.test($("#format-hint").textContent));
    fill("#format", "mp3", "change");

    // ---- Signing in ----
    $("[data-tab=accounts]").click();
    const account = (name) => $(`#account-tabs [data-account=${name}]`).click();
    account("youtube");
    check("YouTube has its own page", !$("#site-setup").hidden && $("#site-login").textContent === "Sign in to YouTube");
    check("the TIDAL page is out of the way", $("[data-account-panel=tidal]").hidden);
    fill("#cookie-text", "# Netscape HTTP Cookie File\n.deezer.com\tTRUE\t/\tTRUE\t4000000000\tarl\tx\n");
    $("#cookie-add").click();
    check("cookies of another site are refused", await until(() => /no cookies of YouTube/.test($("#toasts").textContent)));
    account("bandcamp");
    $("#site-login").click();
    check("signing in opens a window", await until(() => !$("#site-waiting").hidden));
    // The engine knows about it before that window is there.
    while (await refused("login_reopen", { platform: "bandcamp" })) await tick();
    $("#site-cancel").click();
    check("which can be called off right away", await until(() => !$("#site-setup").hidden), $("#toasts").textContent);
    $("#site-login").click();
    await wait(300);
    $("#site-cancel").click();
    check("and later on", await until(() => !$("#site-setup").hidden), $("#toasts").textContent);
    account("deezer");
    $("#site-login").click();
    // The other side of this test, in window.rs, now signs in.
    check("the window notices a sign-in", await until(() => !$("#site-linked").hidden, 20_000), $("#toasts").textContent);
    check("and Crate shows it", $("#site-state").textContent.startsWith("signed in") && $("#account-pills .pl-deezer"));
    const green = () => [...document.querySelectorAll("#account-tabs .dot-on")].map((dot) => dot.parentNode.dataset.account).join();
    check("with a green dot, and only there", green() === "deezer" && document.querySelectorAll("#account-tabs .dot").length === 6, green());

    // ---- Copying playlists, while signed in there ----
    $("[data-tab=playlists]").click();
    check("all playlists or one of them", !$("#all-form").hidden && $("#copy-form").hidden && $("#kept").hidden && $("#round").hidden);
    $("#copy-mode [data-mode=one]").click();
    check("one at a time", $("#all-form").hidden && !$("#copy-form").hidden);
    fill("#copy-from", "link", "change");
    fill("#copy-link", "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M");
    fill("#copy-to", "tidal", "change");
    check("copying takes an account", $("#copy-start").disabled && /Sign in/.test($("#copy-to-hint").textContent));
    fill("#copy-to", "deezer", "change");
    check("a link and an account are enough", !$("#copy-start").disabled, $("#copy-to-hint").textContent);
    $("#copy-start").click();
    check("a copy gets a card", await until(() => $("#copies .copy .pl-spotify")), $("#toasts").textContent);
    const pressed = (text) => [...document.querySelectorAll("#copies .copy button")].find((b) => !b.hidden && b.textContent.includes(text))?.click();
    pressed("Stop");
    check("it can be stopped", await until(() => /Stopped/.test($("#copies .copy")?.textContent)), $("#copies .copy")?.textContent);
    pressed("Close");
    check("and taken off the list", await until(() => !$("#copies .copy")));
    fill("#copy-link", "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT");
    $("#copy-start").click();
    check("a track is not a playlist", (await until(() => /playlist/i.test($("#toasts .toast-error:last-child")?.textContent))) && !$("#copies .copy"));

    const { updateCopies, updateCopyRows } = await import("./js/copies.js");
    const mine = { service: "spotify", url: "https://open.spotify.com/playlist/1", title: "Mine", id: "1" };
    const offer = { id: "1", title: "Song", artist: "Artist", duration: 100, url: "https://tidal.com/track/1" };
    const row = (index, state) => ({ index, back: false, title: `Song ${index}`, artist: "Artist", duration: 100, url: null, state, offer: state === "missing" ? null : offer, error: null });
    updateCopies([{ id: 7, from: mine, service: "tidal", to: null, both_ways: false, status: "review", progress: 100, read: 3,
      counts: { found: 1, doubtful: 1, missing: 1 }, back: {}, note: null, error: null, created_at: 0, finished_at: null }]);
    // The card asks the engine for the tracks. That does not know this copy, and once it has said so, ours can come.
    check("the engine goes by its own list", await until(() => /This playlist/.test($("#toasts").textContent)), $("#toasts").textContent);
    updateCopyRows({ copy: 7, all: true, rows: [row(0, "found"), row(1, "doubtful"), row(2, "missing")] });
    const go = () => $("#copies .copy .btn-primary").textContent;
    check("what is certain is chosen", go() === "Copy 1 track to TIDAL", go());
    check("doubtful ones come first", document.querySelectorAll("#copies .copy .scan-track").length === 1 && $("#copies .copy .offer"));
    $("#copies .copy .scan-track input").click();
    check("and are up to the user", go() === "Copy 2 tracks to TIDAL", go());
    pressed("All");
    check("everything is in the list", document.querySelectorAll("#copies .copy .scan-track").length === 3);
    check("what is not there cannot be chosen", document.querySelectorAll("#copies .copy .scan-track input:disabled").length === 1);
    pressed("None");
    check("nothing chosen, nothing copied", $("#copies .copy .btn-primary").disabled, go());
    updateCopies([], [7]);

    // ---- All playlists in one go ----
    // Now and then the engine tells about the real accounts. That is for later, as long as there are others.
    let real = null;
    const setAccounts = (accounts, how) => {
      const plain = { value: accounts, writable: true, configurable: true };
      set("accounts", Object.defineProperty(state, "accounts", plain).accounts);
      if (how) Object.defineProperty(state, "accounts", { configurable: true, ...how });
    };
    const pretend = (changes) => {
      real ??= state.accounts;
      const accounts = { ...real, ...changes };
      setAccounts(accounts, { get: () => accounts, set: (latest) => (real = latest) });
    };
    const stopPretending = () => {
      setAccounts(real);
      real = null;
    };
    {
      const linked = { linked: true, ended: false, signing_in: false, profile: null, scopes: ["playlists.read"] };
      $("#copy-mode [data-mode=all]").click();
      fill("#all-from", "spotify", "change");
      check("all of them takes an account too", /Sign in to see your playlists on Spotify/.test($("#all-from-hint").textContent) && $("#all-start").disabled);
      pretend({ spotify: linked, tidal: linked });
      check("only services with an account can be ticked", document.querySelectorAll("#all-to input:enabled").length === 2 && $("#all-to [value=tidal]").checked);
      check("it says what TIDAL needs", /TIDAL has to let Crate search/.test($("#all-to-hint").textContent), $("#all-to-hint").textContent);
      check("it says so when a service gives no answer", await until(() => /to sign in/.test($("#all-hint").textContent)), $("#all-hint").textContent);
      const { foresee, updateRound } = await import("./js/round.js");
      const { updatePairs } = await import("./js/playlists.js");
      const place = (service, n) => ({ service, url: `https://${service}/${n}`, title: `List ${n}`, id: `${n}` });
      const lists = (kinds) => kinds.map((kind, n) => ({ place: place("spotify", n), tracks: n, targets: [{ service: "tidal", kind, title: null }] }));
      updatePairs([], [{ from: "spotify", to: "tidal", both_ways: false, left_out: ["https://spotify/3"] }]);
      foresee(lists(["new", "new", "same_name", "new", "paired", "new", "new", "new", "new"]));
      const start = () => $("#all-start").textContent;
      check("empty ones and what was left out before stay behind", start() === "⇄ Sync 7 playlists", start());
      check("it says what will happen", /2 tracks · same name on TIDAL/.test($("#all-rows").textContent) && /4 tracks · copied before to TIDAL/.test($("#all-rows").textContent), $("#all-rows").textContent);
      fill("#all-filter", "list 4");
      check("the list can be filtered", document.querySelectorAll("#all-rows > :not([hidden])").length === 1);
      [...document.querySelectorAll("#all-tools button")].at(-1).click();
      check("only what is in sight changes", start() === "⇄ Sync 6 playlists", start());
      fill("#all-filter", "");

      const view = { running: true, stopped: false, total: 6, done: 1, unchanged: 20, added: 5, made: 1, problems: [], started_at: 1, finished_at: null };
      updateRound(view);
      check("a round has one overview", !$("#round").hidden && /1 of 6 playlists · 1 new playlist · 5 tracks added · 20 unchanged/.test($("#round-status").textContent), $("#round-status").textContent);
      check("and one at a time is enough", $("#all-start").disabled && $("#sync-all").disabled && !$("#round-stop").hidden);
      const part = (id, status, counts) => ({ id, from: place("spotify", id), service: "tidal", to: place("tidal", id), both_ways: false, round: true, status, progress: 0, read: 0,
        counts, back: {}, note: null, error: null, created_at: id, finished_at: null });
      updateCopies([part(21, "matching", { waiting: 3, found: 1 }), part(22, "review", { added: 1, doubtful: 2 }), part(23, "review", { doubtful: 1 })]);
      check("it says what it is working on", /List 21 → TIDAL: Looking up the tracks: 3 of 4 to go/.test($("#round-status").textContent), $("#round-status").textContent);
      check("questions are counted together", $("#round-go").textContent === "Check 3 tracks", $("#round-go").textContent);
      updateRound({ ...view, running: false, done: 6 });
      updateCopies([part(21, "completed", { found: 0, added: 4 })]);
      updateCopyRows({ copy: 22, all: true, rows: [row(0, "added"), row(1, "doubtful"), row(2, "doubtful")] });
      updateCopyRows({ copy: 23, all: true, rows: [row(0, "doubtful")] });
      $("#round-go").click();
      check("and shown together", await until(() => document.querySelectorAll("#round-tracks .scan-track").length === 3), $("#round-tracks").textContent);
      check("under the name of their playlist", [...document.querySelectorAll("#round-tracks .copy-list")].map((n) => n.textContent).join() === "List 22 → TIDAL,List 23 → TIDAL");
      check("not looking is not a yes", $("#round-go").textContent === "Leave 3 tracks out", $("#round-go").textContent);
      $("#round-tracks input").click();
      check("the user decides", $("#round-go").textContent === "Add 1, leave 2 out", $("#round-go").textContent);
      $("#round-later").click();
      check("or does so later", $("#round-check").hidden && $("#round-go").textContent === "Check 3 tracks");
      $("#round-close").click();
      check("closing with open questions takes a second click", $("#confirm").open && /3 tracks/.test($("#confirm-text").textContent));
      $("#confirm-yes").click();
      await wait(50);

      const pair = (id, from, to, both_ways = false) => ({ id, from: place(from, id), to: place(to, id), both_ways, tracks: 3, synced_at: 1e12 + id });
      updatePairs([pair(1, "spotify", "tidal"), pair(2, "spotify", "tidal"), pair(3, "deezer", "spotify", true)], [{ from: "spotify", to: "tidal", both_ways: false, left_out: [] }]);
      const groups = () => [...document.querySelectorAll("#kept-list > .copy")];
      check("what is kept the same goes by service", groups().length === 2 && /2 playlists/.test(groups()[0].textContent) && !$("#sync-all").disabled, groups().length);
      check("and says which way it goes", /Spotify→TIDAL/.test(groups()[0].textContent) && /Deezer⇄Spotify/.test(groups()[1].textContent), $("#kept-list").textContent);
      groups()[0].querySelector("button").click();
      check("with the playlists behind it", groups()[0].querySelectorAll(".scan-track").length === 2 && !groups()[0].querySelector(".scan-tracks").parentNode.hidden);
      updatePairs([], []);
      updateRound(null);
      updateCopies([], [21, 22, 23]);
      check("nothing is left of it", $("#kept").hidden && $("#round").hidden && !$("#round-copies").childElementCount);

      // ---- Searching in one's own playlists ----
      const { foundOwn, updateReading } = await import("./js/download.js");
      $("[data-tab=download]").click();
      $("#sources [data-source=spotify]").click();
      check("one box for everything", /Search Spotify and your playlists/.test($("#query").placeholder) && $("#own").hidden, $("#query").placeholder);
      fill("#query", "care");
      check("typing is enough", await until(() => /to sign in/.test($("#own-state").textContent)), $("#own-state").textContent);
      const song = (n, within) => ({ kind: "track", title: `Song ${n}`, subtitle: "Artist", url: `https://open.spotify.com/track/${n}`, thumbnail: null, tracks: null, duration: 205, explicit: false, views: null, within });
      const hits = { playlists: [{ ...song(0), kind: "playlist", title: "Carefree days", subtitle: null, duration: null, tracks: 12 }],
        tracks: [...Array(9).keys()].map((n) => song(n + 1, "Friday, House")), more: 4, reading: [3, 40], error: null };
      foundOwn({ query: "care", source: "spotify", thorough: false, all: false, hits });
      const rows = () => [...document.querySelectorAll("#own-rows .scan-track")].map((node) => node.textContent);
      check("playlists come first", rows().length === 6 && /Carefree days12 tracks/.test(rows()[0]) && /Artist · 3:25 · in Friday, House/.test(rows()[1]), rows());
      check("it says how far it is", $("#own-state").textContent === "Reading your playlists: 3 of 40… Show all 10", $("#own-state").textContent);
      updateReading({ service: "tidal", reading: [1, 2], error: null });
      updateReading({ service: "spotify", reading: [4, 40], error: null });
      check("for this service", /4 of 40/.test($("#own-state").textContent), $("#own-state").textContent);
      $("#own-state .link").click();
      check("and the rest on request", rows().length === 10 && /There are 4 more/.test($("#own-state").textContent), $("#own-state").textContent);
      $("#sources [data-source=tidal]").click();
      check("without the right to search TIDAL, one's own playlists remain", !$("#search-form").hidden && /Search your playlists/.test($("#query").placeholder) && /only lets Crate search your own/.test($("#source-note").textContent));
      fill("#query", "");
      await until(() => $("#own").hidden);
      check("nothing to look for, nothing to show", $("#own").hidden);
      $("#sources [data-source=link]").click();
      stopPretending();
    }

    account("deezer");
    $("[data-tab=accounts]").click();
    $("#site-logout").click();
    check("signing out takes a second click", $("#confirm").open && /Sign out of Deezer/.test($("#confirm").textContent));
    $("#confirm-no").click();
    await wait(50);
    check("which can be called off", !$("#confirm").open && !$("#site-linked").hidden && green() === "deezer");
    $("#site-logout").click();
    $("#confirm-yes").click();
    check("signing out forgets it", await until(() => $("#site-linked").hidden && !$("#account-pills .pl-deezer") && !green()));

    account("tidal");
    fill("#tidal-client", "not a client id!");
    $("#tidal-login").click();
    check("it says what TIDAL is asked for", $("#tidal-asked").textContent === "playlists.read, playlists.write, collection.read");
    check("a wrong client id is refused", await until(() => !$("#tidal-setup").hidden && /TIDAL Client ID/.test($("#toasts").textContent)));
    const { less } = await import("./js/accounts.js");
    const steps = [];
    for (let scopes = ["playlists.read", "playlists.write", "collection.read", "search.read"]; scopes.length; scopes = less(scopes)) {
      steps.push(scopes.map((scope) => scope.replace(/(\w)\w+\.(\w)\w+/, "$1$2")).join(" "));
    }
    check("it asks for less and less", steps.join() === "pr pw cr sr,pr pw cr,pr pw,pr,cr", steps.join());

    // ---- Accounts that stop working ----
    const cookie = { platform: "youtube", label: "", signed_in: true, expired: false, expires_at: Date.now() + 9e10, created_at: 1,
      profile: { name: "Me", premium: true, plan: "Premium" } };
    const tidal = { linked: true, ended: false, signing_in: false, profile: null, scopes: ["playlists.read"] };
    pretend({ cookies: [cookie], tidal });
    check("both are green", green() === "tidal,youtube", green());
    check("it says what TIDAL allows", document.querySelectorAll("#tidal-rights li.off").length === 3 && !$("#tidal-more").hidden);
    account("youtube");
    check("Premium is seen", /256 kbps/.test($("#site-worth").textContent) && $("#site-setup").hidden);
    pretend({ cookies: [{ ...cookie, signed_in: false }], tidal: { ...tidal, ended: true } });
    check("a site that has enough of it turns red", !green() && document.querySelectorAll("#account-pills .pill-over").length === 2);
    check("the user hears about it", /YouTube does not accept your sign-in/.test($("#toasts").textContent));
    check("and can sign in again right there", !$("#site-setup").hidden && !$("#tidal-setup").hidden && $("#site-state").className === "bad");
    $("#account-pills .pl-tidal").click();
    check("the names at the top lead to the account", !$("[data-account-panel=tidal]").hidden);
    stopPretending();

    // ---- Zooming, while downloads are running ----
    const { updateJobs } = await import("./js/queue.js");
    const job = (id, more = {}) => ({
      id, platform: "youtube", status: "downloading", title: `Song ${id}`, owner: "Artist", thumbnail: null, is_list: id % 3 === 0,
      fmt: "mp3", bitrate: 320, progress: 12.3, speed: 1.2e6, eta: 65, total: 20, done: 3, skipped: 1, failed: 0, looking_up: false,
      active: ["Artist - One", "Artist - Two"], quality: null, signed_in: false, uncertain: 0, note: null, error: null,
      error_log: null, folder: null, created_at: 0, finished_at: null, can_open_source: true, source: null, bpm: null, key: null,
      elsewhere: 0, ...more,
    });
    const height = (selector) => $(selector).getBoundingClientRect().height;
    const zoomed = async (width) => (await until(() => Math.abs(innerWidth - width) < 3)) && (await wait(30), true);
    const width = innerWidth;
    const header = height(".topbar");
    updateJobs([...Array(30).keys()].map((n) => job(n + 1)));
    const cards = [...document.querySelectorAll(".card")];
    const box = $("#cards");
    check("the queue scrolls", box.scrollHeight > box.clientHeight * 2, `${box.scrollHeight} ${box.clientHeight}`);
    check("the header does not move when downloads start", height(".topbar") === header, `${header} ${height(".topbar")}`);
    const queued = job(99, { status: "queued", progress: 0, speed: null, eta: null, active: [], is_list: true });
    updateJobs([queued]);
    const calm = height(".card");
    const states = [
      { status: "downloading", progress: 1, active: [], is_list: true },
      { status: "downloading", progress: 40, is_list: true, folder: "a/b" },
      { status: "converting", progress: 95, is_list: true, quality: { codec: "opus", kbps: 133, sample_rate: 48000 } },
    ];
    for (const now of states) {
      updateJobs([job(99, now)]);
      check(`a card keeps its height (${now.status} ${now.progress})`, height(".card") === calm, `${calm} ${height(".card")}`);
    }
    updateJobs([], [99]);

    const place = (card) => card.getBoundingClientRect().top - box.getBoundingClientRect().top;
    box.scrollTop = cards[12].offsetTop - box.offsetTop + 20;
    const seen = cards.find((card) => place(card) + card.offsetHeight > 0);
    const where = place(seen);
    updateJobs([job(200), job(201)]);
    updateJobs([job(30, { note: "The site is limiting downloads." })]);
    check("what you read stays put when jobs are added", Math.abs(place(seen) - where) < 1.5, `${where} ${place(seen)}`);

    const press = (key) => dispatchEvent(new KeyboardEvent("keydown", { key, ctrlKey: true, bubbles: true }));
    /** Which part of that card is above the view. In a narrow window, the page scrolls as a whole. */
    const share = () => (Math.max(0, box.getBoundingClientRect().top) - seen.getBoundingClientRect().top) / seen.offsetHeight;
    const shared = share();
    press("+");
    check("Ctrl and + zooms in one small step", await zoomed(width / 1.1), `${width} ${innerWidth}`);
    /** Does it end up there? How fast that goes depends on the computer. */
    const stays = () => until(() => Math.abs(share() - shared) < 0.05, 3000);
    check("the same card is still on top", await stays(), `${shared} ${share()}`);
    // Updates keep coming in while the window is being zoomed.
    let ticks = 0;
    const feed = setInterval(() => updateJobs([job(1 + (ticks++ % 30), { progress: ticks % 100, active: ticks % 2 ? [] : ["x"] })]), 5);
    press("+");
    press("+");
    check("two quick steps end up right", await zoomed(width / 1.5), `${width} ${innerWidth}`);
    const edge = () => $(".panel").getBoundingClientRect().right;
    const hidden = [...document.querySelectorAll("#tabs button:not([hidden])")].filter((tab) => tab.getBoundingClientRect().right > edge());
    check("all tabs stay in sight", hidden.length === 0, hidden.map((tab) => tab.textContent));
    check("and nothing jumped during the downloads", await stays(), `${shared} ${share()}`);
    // Whatever the size of this screen: once so far that the layout changes, and back again.
    for (const [key, times, level, layout] of [["+", 2, 2, "visible"], ["-", 5, 1, "auto"], ["+", 3, 1.5]]) {
      for (let n = 0; n < times; n += 1) press(key);
      await zoomed(width / level);
      if (layout) check(`the layout fits ${level * 100}%`, getComputedStyle(box).overflowY === layout, innerWidth);
      check(`the same card is on top at ${level * 100}%`, await stays(), `${shared} ${share()}`);
    }
    const wheel = (deltaY) =>
      dispatchEvent(new WheelEvent("wheel", { deltaY, ctrlKey: true, clientX: 10, clientY: 10, bubbles: true, cancelable: true }));
    for (let n = 0; n < 12; n += 1) wheel(4);
    check("a trackpad zooms smoothly", (await until(() => innerWidth > width / 1.45)) && innerWidth < width / 0.9, innerWidth);
    clearInterval(feed);
    /** What is beyond the edge of the window, apart from what is in something that scrolls. */
    const beyond = () =>
      [...document.querySelectorAll("body, body *")]
        .filter((node) => node.getBoundingClientRect().right > innerWidth + 0.5 && !node.parentElement.closest(".panel, .cards"))
        .map((node) => `${node.tagName}.${node.className} ${node.getBoundingClientRect().right}`);
    for (const [key, times, level] of [["-", 9, 0.5], ["+", 12, 2]]) {
      for (let n = 0; n < times; n += 1) press(key);
      await zoomed(width / level);
      // One pixel of the screen can be lost in rounding. That is two of the page at 50%.
      const page = document.documentElement.scrollWidth;
      check(`nothing sticks out at ${level * 100}%`, page <= innerWidth + Math.ceil(1 / level), `${page} ${innerWidth} ${beyond().slice(0, 5)}`);
    }
    press("0");
    check("Ctrl and 0 goes back to normal", await zoomed(width), `${width} ${innerWidth}`);
    $("[data-tab=settings]").click();
    $("#zoom [data-zoom='1']").click();
    check("the buttons work too", (await zoomed(width / 1.1)) && $("#zoom-value").textContent === "110%");
    check("the size is remembered", await until(() => state.settings.zoom === 1.1), state.settings.zoom);
    const larger = $("#zoom [data-zoom='1']");
    larger.scrollIntoView({ block: "center" });
    for (let n = 0; n < 5; n += 1) larger.click();
    await zoomed(width / 2);
    const spot = () => larger.getBoundingClientRect();
    check("the buttons stay in sight", await until(() => spot().top >= 0 && spot().bottom <= innerHeight, 3000), `${spot().top} ${spot().bottom} ${innerHeight}`);
    $("#zoom-value").click();
    check("the number goes back to normal", await zoomed(width), `${width} ${innerWidth}`);
    const files = $("[data-setting=playlist_files]");
    check("lists come with a file for DJ software", files.checked && state.settings.playlist_files);
    files.click();
    check("unless one does not want that", await until(() => !state.settings.playlist_files));
    check("nothing was downloaded, so there is nothing to forget", /remembers what it downloaded/.test($("#history-size").textContent) && $("#history-forget").disabled, $("#history-size").textContent);
    updateJobs([], [...Array(30).keys(), 199, 200].map((n) => n + 1));

    // ---- The page is locked up ----
    ({}).constructor.prototype.polluted = true;
    check("nobody can change what all objects have in common", !("polluted" in {}));
    // The web view itself reports what the content policy stopped.
    const stopped = [];
    document.addEventListener("securitypolicyviolation", (event) => stopped.push(event.effectiveDirective));
    let ran = false;
    window.breakIn = () => (ran = true);
    const inline = document.createElement("script");
    inline.textContent = "window.breakIn()";
    document.body.append(inline);
    const holder = document.createElement("div");
    holder.innerHTML = '<img src="x" onerror="window.breakIn()"><a href="javascript:window.breakIn()">x</a>';
    document.body.append(holder);
    holder.querySelector("a").click();
    const scripts = () => stopped.filter((directive) => directive.startsWith("script-src")).length;
    check("injected scripts are stopped", (await until(() => scripts() >= 3)) && !ran, `${ran} ${stopped}`);
    let evaluated = false;
    try {
      evaluated = new Function("return true")();
    } catch {}
    check("text cannot be run as code", !evaluated);
    fetch("https://example.com/", { mode: "no-cors" }).catch(() => {});
    check("the page cannot reach the internet", await until(() => stopped.includes("connect-src")), stopped);
    new Image().src = "https://example.com/x.png";
    check("not even for a picture", await until(() => stopped.includes("img-src")), stopped);

    check("zooming is allowed", !(await refused("plugin:webview|set_webview_zoom", { value: 1 })));
    check("other links are refused", await refused("open_link", { url: "https://evil.example/" }));
    check("files are refused", await refused("open_link", { url: "file:///etc/passwd" }));
    check("unknown settings are refused", await refused("update_settings", { patch: { spotify_client_secret: "x" } }));
    for (const command of [
      "plugin:opener|open_url",
      "plugin:opener|open_path",
      "plugin:opener|reveal_item_in_dir",
      "plugin:dialog|open",
      "plugin:event|emit",
      "plugin:window|create",
      "plugin:webview|create_webview_window",
      "plugin:path|resolve_directory",
      "plugin:webview|webview_window_cookies",
    ]) {
      const args = { url: "https://example.com", path: "/", paths: ["/"], options: {}, event: "x", directory: 1 };
      check(`${command} is off limits`, await refused(command, args));
    }

    const here = location.href;
    location.href = "https://example.com/";
    await wait(400);
    check("the window cannot be taken elsewhere", location.href === here, location.href);
    check("and no other window can be opened", !window.open("https://example.com/"));
  } catch (error) {
    failures.push(`the script broke: ${error} ${error?.stack ?? ""}`);
  }
  window.testOutcome = JSON.stringify(failures);
})();
