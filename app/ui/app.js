// The window. Everything here is display and intent; every decision that
// matters is the engine's, reached through the same request surface the CLI
// and the browser extension use.
//
// No framework and no build step. The whole project has no npm dependency,
// which for a download manager is a supply chain worth not having, and this
// is a list, a graph and a form — well inside what plain DOM handles.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);

/** Last known snapshot, so a click can act without waiting for the next tick. */
let latest = { jobs: [], settings: null, paired: [], pending: [] };

// The chosen download folder, kept here rather than read from a control
// because it is not one: it is picked in a system dialog. saveSettings sends
// the whole object and the engine treats any missing field as its default, so
// leaving this out of a save would reset the folder every time any other
// setting was changed.
let downloadDir = "";

// Browsers taken off the list. Same reason as the folder above: the engine
// treats any field missing from a save as its default, so leaving this out of
// one would un-hide everything whenever any other setting was changed.
let hiddenBrowsers = [];

/** How this window looks. Kept and applied by look.js; see there for why. */
let look = window.appearance.read();

const wantsStillness = window.matchMedia("(prefers-reduced-motion: reduce)");

/** Whether things may move: asked for here, and not declined in Windows. */
const motion = () => look.motion && !wantsStillness.matches;

// What the browser list was last built from, so it is rebuilt only when that
// changes.
let browserSignature = "";

/** Rolling throughput samples for the graph. */
const SAMPLES = 120;
const history = [];

/**
 * The fastest downloading has gone since it began, and which stretch of it
 * that belongs to.
 *
 * The engine's, because it is there when this window is hidden. The samples
 * above are only the last minute, and the top of those went down as a fast
 * start scrolled off the end of the graph. This window's own readings count
 * too, so that the figure is never below the speed shown beside it.
 */
const top = { run: 0, speed: 0 };

function noteSpeed(now) {
  const engine = latest?.top_speed;
  if (engine && engine.run !== top.run) {
    top.run = engine.run;
    top.speed = 0;
  }
  top.speed = Math.max(top.speed, engine?.bytes_per_sec ?? 0, now);
  $("stat-peak").textContent = rate(top.speed);
}

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

function bytes(value) {
  if (!Number.isFinite(value) || value <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  const power = Math.min(Math.floor(Math.log(value) / Math.log(1024)), units.length - 1);
  const scaled = value / 1024 ** power;
  // One decimal below 100 keeps the number legible without it jittering by a
  // digit every tick.
  return `${scaled >= 100 || power === 0 ? Math.round(scaled) : scaled.toFixed(1)} ${units[power]}`;
}

function bits(value) {
  if (!Number.isFinite(value) || value <= 0) return "0 bps";
  const bitValue = value * 8;
  const units = ["bps", "Kbps", "Mbps", "Gbps", "Tbps"];
  const power = Math.min(Math.floor(Math.log(bitValue) / Math.log(1000)), units.length - 1);
  const scaled = bitValue / 1000 ** power;
  return `${scaled >= 100 || power === 0 ? Math.round(scaled) : scaled.toFixed(1)} ${units[power]}`;
}

const rate = (value) => (look.speed === "bits" ? bits(value) : `${bytes(value)}/s`);

function duration(seconds) {
  if (!Number.isFinite(seconds) || seconds <= 0) return "\u2014";
  const whole = Math.ceil(seconds);
  if (whole < 60) return `${whole}s`;

  // Each unit is worked out from a total rounded once, at that unit's own
  // precision. Rounding the remainder instead is how "1h 60m" gets written:
  // 3599.6 seconds has 59 whole minutes and a remainder that rounds up to 60.
  const total = whole;
  if (total < 3600) return `${Math.floor(total / 60)}m ${total % 60}s`;

  const minutes = Math.round(total / 60);
  if (minutes < 24 * 60) return `${Math.floor(minutes / 60)}h ${minutes % 60}m`;

  // Past a day, hours are the useful precision: "2d 3h" says how long this is
  // going to take, and minutes on top would be noise at that scale. This is
  // for a long download on a slow link, where "51h 20m" makes the reader do
  // the arithmetic to find out it is more than two days.
  const hours = Math.round(total / 3600);
  return `${Math.floor(hours / 24)}d ${hours % 24}h`;
}

function toast(message, bad = false) {
  const element = $("toast");
  element.textContent = message;
  element.classList.toggle("bad", bad);
  // A problem interrupts a screen reader's queue; a confirmation waits its
  // turn. Both are still spoken without anyone having to be looking at it.
  element.setAttribute("aria-live", bad ? "assertive" : "polite");
  element.hidden = false;
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => (element.hidden = true), 4200);
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Icons
// ---------------------------------------------------------------------------

const SVG_NS = "http://www.w3.org/2000/svg";

// Drawn rather than typed. An eye, a pause bar or a play triangle written as a
// Unicode character is left to whatever font the WebView falls back to, and the
// eye came out as a small white blob. These are the same everywhere, take the
// button's text colour, and are built with DOM calls instead of markup so
// nothing here is ever parsed as HTML.
const ICONS = {
  pause: [
    ["rect", { x: "6", y: "5", width: "4", height: "14", rx: "1", fill: "currentColor" }],
    ["rect", { x: "14", y: "5", width: "4", height: "14", rx: "1", fill: "currentColor" }],
  ],
  play: [["path", { d: "M8 5v14l11-7z", fill: "currentColor" }]],
  folder: [
    [
      "path",
      {
        d: "M3 6.5A1.5 1.5 0 0 1 4.5 5h4.3a1.5 1.5 0 0 1 1.1.48L11 7h8.5A1.5 1.5 0 0 1 21 8.5v10a1.5 1.5 0 0 1-1.5 1.5h-15A1.5 1.5 0 0 1 3 18.5z",
      },
    ],
  ],
  trash: [
    ["path", { d: "M4 7h16" }],
    ["path", { d: "M9 7V4.5A1.5 1.5 0 0 1 10.5 3h3A1.5 1.5 0 0 1 15 4.5V7" }],
    ["path", { d: "M18.5 7 17.6 19.2a2 2 0 0 1-2 1.8H8.4a2 2 0 0 1-2-1.8L5.5 7" }],
    ["path", { d: "M10 11v6" }],
    ["path", { d: "M14 11v6" }],
  ],
  close: [
    ["path", { d: "M6 6l12 12" }],
    ["path", { d: "M18 6 6 18" }],
  ],
  check: [["path", { d: "m5 12.5 4.5 4.5L19 7.5" }]],
  // The three other things a download can have turned out to be. Shapes, not
  // only colours: which of these a row is must survive being looked at by
  // someone who cannot tell the red one from the green one.
  warn: [
    ["path", { d: "M12 4.2 2.6 20.2h18.8z" }],
    ["path", { d: "M12 10v4.4" }],
    ["path", { d: "M12 17.3v.2" }],
  ],
  bang: [
    ["circle", { cx: "12", cy: "12", r: "8.6" }],
    ["path", { d: "M12 7.4v5.4" }],
    ["path", { d: "M12 16.2v.2" }],
  ],
  hollow: [["circle", { cx: "12", cy: "12", r: "8.6" }]],
  more: [
    ["circle", { cx: "12", cy: "5.4", r: "1.5", fill: "currentColor", stroke: "none" }],
    ["circle", { cx: "12", cy: "12", r: "1.5", fill: "currentColor", stroke: "none" }],
    ["circle", { cx: "12", cy: "18.6", r: "1.5", fill: "currentColor", stroke: "none" }],
  ],
  pencil: [
    ["path", { d: "M4 20l1-4.5L16 4.5a2 2 0 0 1 2.8 0l.7.7a2 2 0 0 1 0 2.8L8.5 19z" }],
    ["path", { d: "m14 6.5 3.5 3.5" }],
  ],
  chevron: [["path", { d: "m9.5 5 7 7-7 7" }]],
  clock: [
    ["circle", { cx: "12", cy: "12", r: "8.5" }],
    ["path", { d: "M12 7v5l3.5 2" }],
  ],
  link: [
    ["path", { d: "M10 13a5 5 0 0 0 7.1.1l3-3a5 5 0 0 0-7.1-7.1L11.3 4.7" }],
    ["path", { d: "M14 11a5 5 0 0 0-7.1-.1l-3 3a5 5 0 0 0 7.1 7.1l1.7-1.7" }],
  ],
  speed: [
    ["path", { d: "M12 4v11" }],
    ["path", { d: "m7 11 5 5 5-5" }],
    ["path", { d: "M5 20h14" }],
  ],
  // `speed` mirrored, for the one figure in this app that measures bytes
  // leaving: an arrow rising into a line above it, where the download glyph
  // falls onto a line below. The same pair the Import and Export buttons
  // already use, so the direction means the same thing wherever it appears.
  upload: [
    ["path", { d: "M12 20V9" }],
    ["path", { d: "m7 14 5-5 5 5" }],
    ["path", { d: "M5 4h14" }],
  ],
};

function icon(name) {
  const svg = document.createElementNS(SVG_NS, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("width", "16");
  svg.setAttribute("height", "16");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "2");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  for (const [tag, attributes] of ICONS[name]) {
    const part = document.createElementNS(SVG_NS, tag);
    for (const [key, value] of Object.entries(attributes)) part.setAttribute(key, value);
    svg.append(part);
  }
  return svg;
}

/**
 * A button with an icon and its own visible label, never the icon alone:
 * the same symbol can be read differently by different people, and a title
 * tooltip is invisible until a mouse happens to sit still over it.
 */
function iconButton(iconName, label, { quiet = false } = {}) {
  const button = document.createElement("button");
  button.className = quiet ? "icon quiet" : "icon";
  button.append(icon(iconName), document.createElement("span"));
  button.lastChild.textContent = label;
  button.title = label;
  return button;
}

/**
 * One figure with the thing it measures drawn beside it.
 *
 * The icon here is decoration over a label that is already there in words,
 * which is the one case where a symbol carries no meaning of its own and so
 * cannot be misread.
 */
function fact(iconName, text) {
  const span = document.createElement("span");
  span.className = "fact";
  span.append(icon(iconName));
  const label = document.createElement("span");
  label.textContent = text;
  span.append(label);
  return span;
}

/** The six groupings the engine already sorts downloads into. */
const CATEGORIES = [
  ["Video", "mp4 mkv avi mov wmv flv webm m4v mpg mpeg ts m2ts vob ogv 3gp"],
  ["Audio", "mp3 flac wav aac m4a ogg oga opus wma aiff ape"],
  ["Documents", "pdf doc docx odt rtf txt xls xlsx ods csv ppt pptx odp epub mobi azw3 djvu"],
  ["Programs", "exe msi msix appx dmg pkg deb rpm appimage apk jar"],
  ["Archives", "zip rar 7z tar gz bz2 xz zst tgz iso img cab"],
  ["Images", "jpg jpeg png gif webp bmp tiff tif svg heic avif"],
];

function categoryOf(filename) {
  const extension = filename.includes(".") ? filename.split(".").pop().toLowerCase() : "";
  // `film.r00` and `film.7z.002`: the engine puts these with the archives too.
  const isPart = /^[r-z]\d\d$/.test(extension) || /\.(7z|zip|rar)\.\d{3}$/i.test(filename);
  const found = CATEGORIES.find(([name, list]) =>
    isPart ? name === "Archives" : list.split(" ").includes(extension),
  );
  // A torrent is often named after a folder, and "A.Show.S01.1080p" does not
  // end in an extension however much it looks like one.
  if (!extension || (!found && /^\d+p$|[^a-z0-9]/.test(extension))) {
    return { category: "other", extension: "file" };
  }
  return { category: found ? found[0] : "other", extension };
}

/**
 * The tile at the left of a download, carrying the file's own extension.
 *
 * A drawn glyph for "archive" is a guess at the word the reader already
 * uses; the three letters they named it are not. Colour groups it, the
 * letters say it, so neither is doing the job alone.
 */
function fileTile(filename) {
  const { category, extension } = categoryOf(filename);
  const tile = document.createElement("div");
  tile.className = `job-icon ${category}`;
  tile.title = category === "other" ? "File" : category;

  // The shell's own icon where we have it by now, the letters until then
  // and for good where the shell has none -- so the tile is never empty
  // and never waiting on anything to be useful.
  const known = shellIcons.get(extension);
  if (known) {
    const image = document.createElement("img");
    image.src = known;
    image.alt = "";
    tile.append(image);
    tile.classList.add("has-icon");
  } else {
    tile.textContent = extension.slice(0, 4);
    askShellForIcon(extension);
  }
  return tile;
}

/**
 * What Explorer draws for each extension, asked once and kept.
 *
 * A value of `null` means the shell had nothing, which is as worth
 * remembering as an icon: it stops every later row asking again.
 */
const shellIcons = new Map();
const iconAsked = new Set();

function askShellForIcon(extension) {
  if (!extension || extension === "file" || iconAsked.has(extension)) return;
  iconAsked.add(extension);
  invoke("file_icon", { extension })
    .then(({ width, height, rgba }) => {
      const canvas = document.createElement("canvas");
      canvas.width = width;
      canvas.height = height;
      canvas
        .getContext("2d")
        .putImageData(new ImageData(new Uint8ClampedArray(rgba), width, height), 0, 0);
      shellIcons.set(extension, canvas.toDataURL());
      // Rows are only rebuilt when something about them changes, and this
      // is one of those things. See `cardShape`.
      renderJobs(latest.jobs ?? []);
    })
    .catch(() => shellIcons.set(extension, null));
}

function render(snapshot) {
  latest = snapshot;
  storeError = snapshot.store_error ?? null;
  takeQueues(snapshot.queues ?? []);
  renderPairing(snapshot.pending ?? []);
  renderJobs(snapshot.jobs ?? []);
  renderSettings(snapshot.settings);
  // Only when something that changes the list has changed. The snapshot
  // arrives twice a second, and the list is built from the registry as well
  // as from this, so rebuilding it on every tick would be needless work and
  // would close a Manage panel the user was in the middle of reading.
  const signature = JSON.stringify([snapshot.paired, snapshot.settings?.hidden_browsers]);
  if (signature !== browserSignature) {
    browserSignature = signature;
    refreshBrowsers();
  }

  renderArmed(snapshot.armed ?? null);
  renderUpdate(snapshot.update_available ?? null);
  renderAllowance(snapshot.allowance ?? null);
  renderCopied(snapshot.copied ?? null);
  renderListening(snapshot);

  const all = snapshot.jobs ?? [];
  const running = all.filter((job) => job.state === "running");
  const total = running.reduce((sum, job) => sum + (job.bytes_per_sec ?? 0), 0);
  const connections = running.reduce((sum, job) => sum + (job.connections ?? 0), 0);

  // Four numbers, each one the engine measures, and all four about coming
  // down. A seeding torrent's upload is shown on its own row instead: up
  // here it would read 0 B/s almost always, and a meter pinned at zero
  // reads as broken rather than as idle.
  showSpeed(total);
  noteSpeed(total);
  $("speed-conns").textContent = String(connections);
  $("stat-active").textContent = String(all.filter((job) => !settled(job)).length);
  $("stat-done").textContent = String(all.filter((job) => job.state === "completed").length);

  $("engine-text").className = "";
  // A torrent held on the file question is running in the engine's sense and
  // fetching nothing, so it is not one of the things this counts.
  const fetching = running.filter((job) => !job.torrent?.choosing);
  $("engine-text").textContent = fetching.length ? `${fetching.length} downloading` : "";

  updateActivity(all);
  // After the list, so the card behind the dialog is already drawn when it
  // goes up: a modal over a stale row is a modal about the wrong download.
  updatePicker(all);

  // History is a list of finished things, so a thing finishing while the
  // pane is open should appear without leaving the tab and coming back.
  const nowSettled = all.filter(settled).map((job) => job.id);
  if (nowSettled.some((id) => !seenSettled.has(id)) && !$("panel-history").hidden) {
    showHistory();
  }
  seenSettled = new Set(nowSettled);

  sayWhatFailed(snapshot.jobs ?? []);
}

/** Which jobs had already finished at the last snapshot. */
let seenSettled = new Set();

function renderPairing(pending) {
  const box = $("pairing");
  box.hidden = pending.length === 0;
  if (!pending.length) return;

  box.replaceChildren(
    ...pending.map((request) => {
      const row = document.createElement("div");
      row.className = "pair-row";

      const text = document.createElement("p");
      // textContent, never innerHTML: the label is chosen by the extension,
      // which is exactly the input that should not be able to write markup
      // into the window that approves it.
      text.append("A browser is asking to send downloads here: ");
      const name = document.createElement("strong");
      name.textContent = request.label;
      text.append(name);

      const approve = document.createElement("button");
      approve.textContent = "Approve";
      approve.onclick = () => act("approve_pairing", { requestId: request.request_id });

      const deny = document.createElement("button");
      deny.className = "ghost";
      deny.textContent = "Deny";
      deny.onclick = () => act("deny_pairing", { requestId: request.request_id });

      row.append(text, approve, deny);
      return row;
    }),
  );
}

/**
 * What a download's state is called.
 *
 * One state, one name: History calls a finished download "Finished", so
 * calling the same thing "Complete" over here left two words for one state
 * and no way to tell they meant it. The rest were the enum as the engine
 * spells it, which is why they alone were lower case.
 */
function stateLabel(job) {
  // Two things a torrent can be doing that the engine has no state for, and
  // deliberately so: one is waiting on a person, the other happens after the
  // outcome. Both are what the row should say it is doing, and neither
  // belongs in the enum the store and the aria2 facade also read.
  if (job.already) return "Already downloaded";
  if (job.torrent?.choosing) return "Waiting to be told which files";
  if (job.torrent?.seeding) return "Seeding";
  // A third: every byte is already here and nothing has said so yet. What
  // is left is to open the files and check them, which after a restart is
  // the whole of what a restored torrent has to do. "Queued" is true about
  // the slot it is waiting for and wrong about everything somebody reads it
  // for, sitting as it does under a bar at one hundred per cent.
  if (hasEveryByte(job)) {
    if (job.state === "queued") return "Waiting to be checked";
    if (job.state === "running") return "Checking";
  }
  if (job.state === "reconnecting") {
    return typeof job.retry_in_secs === "number"
      ? `Reconnecting in ${duration(job.retry_in_secs)}`
      : "Reconnecting";
  }
  const names = {
    completed: "Finished",
    running: "Running",
    queued: "Queued",
    paused: "Paused",
    failed: "Failed",
    cancelled: "Cancelled",
  };
  return names[job.state] ?? job.state;
}

/**
 * Who is on the other end of a torrent, in the two numbers that mean
 * something.
 *
 * Seeders and leechers rather than one peer count: seeders are where the
 * bytes come from and leechers are who else is after them, and a swarm of
 * forty with no seeders in it is a download that is going nowhere -- which
 * a single "40 peers" would have hidden.
 */
function swarmLabel(torrent) {
  const seeders = torrent.seeders ?? 0;
  const leechers = torrent.leechers ?? 0;
  // Nobody at all has two very different causes, and which one it is says
  // whether waiting will help: nobody found, or people found and none of
  // them answering.
  if (!seeders && !leechers) {
    return torrent.known ? `none of ${torrent.known} peers answering yet` : "looking for peers";
  }
  return `${seeders} seeding, ${leechers} leeching`;
}

/**
 * The freshest copy of a job, by id.
 *
 * A card's handlers close over the job as it was when the row was built, so
 * anything that wants the current one -- a file list that arrived after the
 * row did, a limit somebody has since changed -- asks for it by id.
 */
const jobNow = (id) => (latest?.jobs ?? []).find((job) => job.id === id);

/**
 * Whether a download already holds every byte it was after.
 *
 * Worked out from the two numbers the bar is drawn from, rather than read
 * off a word from the engine, because the engine has no word for it:
 * `restore_interrupted` goes by `resume_on_start` and whether it was paused,
 * and never looks at what is on disk, so a torrent that wants for nothing
 * comes back indistinguishable from one that has not started.
 */
const hasEveryByte = (job) =>
  typeof job.total === "number" && job.total > 0 && job.downloaded >= job.total;

/** Whether a download has stopped for good, one way or the other. */
const settled = (job) =>
  job.state === "completed" || job.state === "failed" || job.state === "cancelled";

/**
 * Whether a download still belongs in the list above rather than the one
 * below it.
 *
 * Not the same question as `settled`, which asks whether the download is
 * over. Two states answer the two questions differently.
 *
 * A seeding torrent's download is over -- its outcome is Finished and
 * History is right to hold it -- and it is still giving bytes away, with a
 * speed to show and something to stop. Filed as finished it would sit in a
 * collapsed list as a tick and a size, with no way to stop it and no sign it
 * was doing anything at all.
 *
 * A failed download's transfer is over too, and it is the one row left with
 * something to decide. Dropping it the instant it failed took the answer off
 * the screen along with the question: the card is where the error is printed
 * and where New link lives, and an address that went stale needs both. The
 * reason given for dropping it was that a stopped progress bar looks alive,
 * which the foot already answers -- it says the state word rather than three
 * figures frozen at their last value. What the dropping cost shows up as
 * three separate apologies elsewhere in this app: a "New link…" entry bolted
 * into History's menu because the button could not be reached, a toast fired
 * whether notifications were allowed or not because the panel went empty in
 * silence, and the comment explaining that. All three say the same thing.
 *
 * So it stays, and leaves on its own terms: tried again, cancelled, or
 * dismissed by hand.
 */
const working = (job) =>
  !settled(job) || job.state === "failed" || job.torrent?.seeding === true;

/** How many of the ones that landed are worth repeating outside History. */
const RECENT_DONE = 5;

/** What the list is filtered and ordered by. A view, so the window owns it. */
let listFilter = "";
let listOrder = "recent";
try {
  listOrder = localStorage.getItem("list-order") ?? listOrder;
} catch {
  // Nothing kept, so nothing to restore.
}

/** Changes how the list is ordered, for good. */
function setListOrder(order) {
  listOrder = order;
  $("sort").value = order;
  try {
    localStorage.setItem("list-order", order);
  } catch {
    // It holds until the window closes.
  }
}

/**
 * Failed rows that have been read and waved away.
 *
 * The engine is told, and stops listing them: a failure now stays on the list
 * across a restart, so being waved away has to last as long. This is only the
 * moment in between, so the row leaves on the click rather than on the next
 * snapshot -- which may already be on its way and still have it in.
 *
 * Deliberately not routed through Cancel, which is the nearest button that
 * already exists. Cancel deletes the partial file and records the download
 * as cancelled, which would turn "I have read this" into a different
 * outcome and throw away why it failed.
 */
const dismissed = new Set();

/**
 * The failures that a different address would fix.
 *
 * The same list as `Kind::wants_new_url` in crates/idm-engine/src/failure.rs,
 * and matched on the code rather than on the message for the reason that
 * field exists: the codes are the stable half, so rewording an error
 * sentence cannot quietly remove a button. The two copies are held to each
 * other by tests/e2e/failed-card.mjs, which fails if either side grows a
 * kind the other does not have.
 */
const NEEDS_NEW_LINK = new Set([
  "url.expired",
  "http.not_found",
  "http.forbidden",
  "http.bad_request",
]);

const matchesFilter = (job) => !listFilter || job.filename.toLowerCase().includes(listFilter);

/**
 * The order just asked for, until the engine confirms it.
 *
 * A snapshot already on its way when a row is dropped still carries the old
 * order, and drawing it would send the row back where it came from for half
 * a second.
 */
let pendingOrder = null;

/** Where a download stands in the order they are started in. */
const placeOf = (job) =>
  pendingOrder
    ? (pendingOrder.get(job.id) ?? pendingOrder.size + (job.position ?? 0))
    : (job.position ?? 0);

function ordered(jobs) {
  const list = [...jobs];
  const share = (job) => (job.total > 0 ? job.downloaded / job.total : 0);
  // Ids are handed out in order, so they settle every tie the same way each
  // time. Without that, two rows of equal size would be free to swap places
  // between one snapshot and the next.
  const newest = (a, b) => b.id - a.id;
  if (listOrder === "custom") {
    list.sort((a, b) => placeOf(a) - placeOf(b) || a.id - b.id);
  } else if (listOrder === "name") {
    list.sort((a, b) => a.filename.localeCompare(b.filename) || newest(a, b));
  } else if (listOrder === "size") {
    list.sort((a, b) => (b.total ?? 0) - (a.total ?? 0) || newest(a, b));
  } else if (listOrder === "progress") {
    list.sort((a, b) => share(b) - share(a) || newest(a, b));
  } else {
    list.sort(newest);
  }
  return list;
}

// ------------------------------------------------------- rows that stay put

/**
 * The row on screen for each download, by id.
 *
 * Kept and repainted rather than rebuilt. A snapshot arrives twice a second,
 * and rebuilding the list on each one closed any dropdown that was open in
 * it, dropped the keyboard's place, and left nothing for a row to be dragged
 * or slid by. `shape` is what the row was last built from and `paint` puts
 * the figures that move into it.
 */
const cards = new Map();

/**
 * Everything that decides which controls a row has.
 *
 * Not the figures: those change on every tick and are painted. If something
 * here changes, the row is built again.
 */
function cardShape(job) {
  return JSON.stringify([
    job.state,
    job.filename,
    job.url,
    job.error,
    job.error_kind,
    job.note,
    job.queue,
    job.speed_limit,
    job.already,
    job.torrent?.choosing,
    job.torrent?.seeding,
    job.torrent?.file_count,
    Boolean(job.torrent),
    pane?.id === job.id,
    pickerSignature,
    look.speed,
    Boolean(shellIcons.get(categoryOf(job.filename).extension)),
    job.can_rename,
  ]);
}

/**
 * The rows somebody has ticked, by id, and the last one they ticked.
 *
 * Only ever rows that can be seen. One hidden by a search is let go of: a
 * button that stops a download nobody can see it is about is a trap.
 */
const picked = new Set();
let lastPicked = null;

/** The ids on screen that can be ticked, top to bottom. */
const pickable = () =>
  [...$("jobs").children].map(idOf).filter((id) => jobNow(id) && !jobNow(id).already);

/** Ticks a row or unticks it. With `through`, everything from the last one. */
function pick(id, on, { through = false } = {}) {
  const rows = pickable();
  const [from, to] = [rows.indexOf(lastPicked), rows.indexOf(id)];
  const run = through && from >= 0 && to >= 0 ? rows.slice(Math.min(from, to), Math.max(from, to) + 1) : [id];
  for (const one of run) {
    if (on) picked.add(one);
    else picked.delete(one);
  }
  lastPicked = id;
  renderPicked();
}

function pickNone() {
  picked.clear();
  lastPicked = null;
  renderPicked();
}

/** The downloads that are ticked, in the order they are listed. */
const pickedJobs = () => pickable().filter((id) => picked.has(id)).map(jobNow);

// Not in the moment between the last byte and "Finished": there is nothing left
// to stop, and the engine says no. A torrent checks for minutes, and can be.
const canPause = (job) =>
  ["running", "queued", "reconnecting"].includes(job.state) &&
  (job.state !== "running" || Boolean(job.torrent) || !hasEveryByte(job));
const canResume = (job) => ["paused", "failed"].includes(job.state);

/** Shows what is ticked, on the rows and above them. */
function renderPicked() {
  const jobs = pickedJobs();
  picked.clear();
  for (const job of jobs) picked.add(job.id);

  for (const [id, card] of cards) {
    card.el.classList.toggle("is-picked", picked.has(id));
    if (card.tick) card.tick.checked = picked.has(id);
  }
  // Every box shows while one is ticked, so the next is not a hunt.
  $("jobs").classList.toggle("is-picking", picked.size > 0);
  const bar = $("picked");
  if (bar.hidden !== (picked.size === 0)) {
    // The rows stay where they are while the bar comes and goes above them:
    // the next one to be ticked is already under the mouse.
    const list = $("jobs");
    const was = list.getBoundingClientRect().top;
    bar.hidden = picked.size === 0;
    list.closest("main").scrollBy({ top: list.getBoundingClientRect().top - was, behavior: "instant" });
  }
  if (!jobs.length) return;

  $("picked-count").textContent = `${jobs.length} selected`;
  $("picked-pause").hidden = !jobs.some(canPause);
  $("picked-resume").hidden = !jobs.some(canResume);
  // Not while it is open, or it would close under the pointer.
  const queue = $("picked-queue");
  queue.hidden = queues.length === 0;
  if (document.activeElement !== queue) {
    fillQueueOptions(queue, null);
    const ask = document.createElement("option");
    ask.value = "ask";
    ask.textContent = "Move to queue…";
    ask.hidden = true;
    queue.append(ask);
    queue.value = "ask";
  }
}

/** Stops the ticked downloads for good, after saying what that throws away. */
async function cancelPicked() {
  const jobs = pickedJobs();
  const isOne = (job) => Boolean(job.torrent) || isTorrent(job.url);
  const lost = jobs.filter((job) => !isOne(job)).reduce((sum, job) => sum + job.downloaded, 0);
  const what = jobs.length === 1 ? jobs[0].filename : `these ${jobs.length} downloads`;
  const kept = jobs.some(isOne) ? " What torrents have downloaded stays in its folder." : "";
  const sure = await confirmDialog(
    lost
      ? `Stop ${what} and delete the ${bytes(lost)} downloaded so far?${kept} Pausing keeps it.`
      : `Stop ${what}?${kept}`,
    { confirm: lost ? "Stop and delete" : "Stop" },
  );
  if (!sure) return;
  const ids = jobs.map((job) => job.id);
  try {
    // All at once first. Cancelled one by one, each would make room for the
    // next of them to start and be cancelled in its turn.
    await invoke("pause_these", { ids });
  } catch (error) {
    toast(String(error), true);
  }
  for (const id of ids) {
    // One that finished while the question was up says no. The others were
    // still asked for, and stopping there would leave them merely paused.
    if (jobNow(id)?.state === "completed") continue;
    await invoke("cancel_job", { id }).catch((error) => toast(String(error), true));
  }
  pickNone();
  refresh();
}

/** Puts the ticked downloads before all the others, in the order they are in. */
function pickedToTop() {
  const all = ordered((latest.jobs ?? []).filter((job) => working(job) && !dismissed.has(job.id)));
  const ids = all.map((job) => job.id);
  commitOrder([...ids.filter((id) => picked.has(id)), ...ids.filter((id) => !picked.has(id))]);
}

/** The tile for a row, with the box that ticks it. */
function pickTile(job, card) {
  const wrap = document.createElement("div");
  wrap.className = "job-tile";
  const tick = document.createElement("input");
  tick.type = "checkbox";
  tick.className = "job-pick";
  tick.dataset.key = "pick";
  tick.title = "Select this download. Hold Shift to select up to here.";
  tick.setAttribute("aria-label", `Select ${job.filename}`);
  tick.checked = picked.has(job.id);
  tick.onclick = (event) => pick(job.id, tick.checked, { through: event.shiftKey });
  card.tick = tick;
  wrap.append(fileTile(job.filename), tick);
  return wrap;
}

/** Asks for another name, and has the engine use it from here on. */
async function askForName(job) {
  const name = await askFor("A new name for this file:", {
    value: job.filename,
    confirm: "Rename",
    // The part somebody means to change. The rest says which program opens it.
    upTo: job.filename.lastIndexOf("."),
  });
  if (name && name !== job.filename) await act("rename_job", { id: job.id, filename: name });
}

/** The row for a download, up to date. */
function cardFor(job) {
  let card = cards.get(job.id);
  if (!card) {
    card = { el: document.createElement("div"), shape: null, paint: null, tick: null };
    card.el.className = "job";
    card.el.dataset.id = String(job.id);
    cards.set(job.id, card);
  }
  const shape = cardShape(job);
  // A dropdown in use is left alone until it is let go of. Whatever changed
  // will still have changed on the next tick.
  const busy = document.activeElement?.tagName === "SELECT" && card.el.contains(document.activeElement);
  if (shape !== card.shape && !(busy && card.shape)) {
    // The control being used is replaced by its successor, not lost:
    // pressing Pause turns the button into Resume, and somebody working
    // from the keyboard should still be on it.
    const held = card.el.contains(document.activeElement)
      ? document.activeElement.dataset.key
      : undefined;
    card.tick = null;
    card.paint = fillCard(card.el, job, card);
    card.shape = shape;
    if (held) card.el.querySelector(`[data-key="${held}"]`)?.focus({ preventScroll: true });
  }
  card.paint(job);
  return card.el;
}

/** A small button for the foot of a row. */
function jobButton(key, text, title, onclick) {
  const button = document.createElement("button");
  button.className = "job-act";
  button.dataset.key = key;
  button.textContent = text;
  button.title = title;
  button.onclick = onclick;
  return button;
}

/**
 * The figures for the foot of a row, as they stand.
 *
 * While it runs, the things that are moving. While it does not, the one
 * thing that matters is why -- so the same place carries the state word
 * instead, rather than figures frozen at their last value.
 */
function jobFacts(job) {
  const torrent = job.torrent ?? null;
  const stateWord = (tone) => {
    const state = document.createElement("span");
    state.className = `job-state ${tone}`;
    state.textContent = stateLabel(job);
    return state;
  };
  if (torrent?.seeding) {
    // The mirror image of a running download: bytes out rather than in, and
    // the one figure that decides whether to keep going -- how much has been
    // given back -- said in bytes rather than as a ratio, because a ratio
    // means nothing without the size of the torrent beside it.
    const facts = [
      stateWord("seeding"),
      fact("upload", rate(torrent.upload_bytes_per_sec)),
      fact("check", `${bytes(torrent.uploaded)} given back`),
      fact("link", swarmLabel(torrent)),
    ];
    if (typeof torrent.seed_stops_in_secs === "number") {
      facts.push(fact("clock", `stops in ${duration(torrent.seed_stops_in_secs)}`));
    }
    return facts;
  }
  if (torrent?.choosing) {
    const facts = [stateWord("running")];
    if (typeof torrent.choose_within_secs === "number") {
      facts.push(fact("clock", `${duration(torrent.choose_within_secs)} to answer`));
    }
    return facts;
  }
  // Running in the engine's sense and fetching nothing: checking bytes it
  // already has. "0 B/s" with no time remaining would read as a stall.
  if (job.state !== "running" || hasEveryByte(job)) return [stateWord(job.state)];

  const facts = [fact("speed", rate(job.bytes_per_sec))];
  // The torrent engine's own estimate where there is one. It is smoothed
  // over the swarm; one worked out here from the last half second would
  // jump about with every peer that came or went.
  const left =
    typeof torrent?.eta_secs === "number"
      ? torrent.eta_secs
      : job.total > 0 && job.bytes_per_sec > 0
        ? (job.total - job.downloaded) / job.bytes_per_sec
        : null;
  if (left !== null) facts.push(fact("clock", `${duration(left)} remaining`));
  // A torrent knows who is on the other end; an HTTP download only knows
  // how many sockets it opened. Not the same quantity, so not the same
  // words: "connections" would suggest a setting governs the number, and
  // for a swarm nothing on this side chose it.
  if (torrent) facts.push(fact("link", swarmLabel(torrent)));
  else if (job.connections) facts.push(fact("link", `${job.connections} connection${job.connections === 1 ? "" : "s"}`));
  if (torrent && job.speed_limit > 0) facts.push(fact("speed", `held to ${rate(job.speed_limit)}`));
  return facts;
}

/**
 * Builds the inside of a row, and returns what keeps its figures current.
 *
 * Handlers ask `jobNow` for anything that moves: `job` here is the download
 * as it was when the row was built, which may be some time ago.
 */
function fillCard(card, job, kept) {
  const failed = job.state === "failed";
  const seeding = job.torrent?.seeding === true;
  const choosing = job.torrent?.choosing === true;
  const going = job.state === "running" || job.state === "queued";
  const now = () => jobNow(job.id) ?? job;
  if (job.already) return fillRepeat(card, job);

  const main = document.createElement("div");
  main.className = "job-main";

  const name = document.createElement("div");
  name.className = "job-name";
  name.textContent = job.filename;
  name.title = job.url;

  const title = document.createElement("div");
  title.className = "job-title";
  title.append(name);
  if (job.can_rename) {
    const rename = iconOnlyButton("pencil", "Rename");
    rename.classList.add("job-rename");
    rename.dataset.key = "rename";
    rename.onclick = () => askForName(now());
    title.append(rename);
  }

  const progress = document.createElement("div");
  progress.className = "job-progress";
  const size = document.createElement("span");
  size.className = "job-size";
  const bar = document.createElement("div");
  const filled = document.createElement("span");
  bar.append(filled);
  const pct = document.createElement("span");
  pct.className = "job-pct";
  progress.append(size, bar, pct);

  const foot = document.createElement("div");
  foot.className = "job-foot";
  const facts = document.createElement("span");
  facts.className = "job-facts";
  foot.append(facts);

  // Both the answer to "which queue is this in" and the way to change it.
  // One control rather than a chip plus a menu: the chip would have to be
  // clicked to find out there was a menu at all.
  // Not for one that is only seeding: its download is over, and which queue
  // would have started it is a question about the past.
  if (queues.length > 0 && !seeding) {
    const pick = document.createElement("select");
    pick.className = "job-queue";
    pick.dataset.key = "queue";
    pick.title = "Which queue holds this download";
    fillQueueOptions(pick, job.queue ?? null);
    pick.onchange = () =>
      queueAction("assign_queue", {
        id: job.id,
        queue: pick.value === "" ? null : Number(pick.value),
      });
    foot.append(pick);
  }

  if (!seeding) {
    const pick = limitPicker(
      job,
      "Hold this one download to a speed. The app-wide limit still applies.",
    );
    pick.dataset.key = "limit";
    foot.append(pick);
  }

  const spacer = document.createElement("span");
  spacer.className = "spacer";
  foot.append(spacer);

  // The way back into a dialog that was closed without answering. The
  // engine is still holding the download on the question, and without this
  // the only way back to it would be to let it time out and start again.
  if (choosing) {
    const choose = jobButton("choose", "Choose files", "Say which files to fetch", () =>
      showPicker(now()),
    );
    choose.classList.add("is-wanted");
    foot.append(choose);
  } else if (job.torrent?.file_count) {
    const open = pane?.id === job.id;
    const details = jobButton(
      "details",
      open ? "Hide details" : "Details",
      "The files in this torrent, who it is connected to, and its trackers",
      () => (pane?.id === job.id ? closePane() : openPane(job.id)),
    );
    details.setAttribute("aria-expanded", String(open));
    foot.append(details);
  }

  // Seeding is the one thing in this app that spends the upload, so the way
  // to stop it sits on the row doing the spending as well as in Settings.
  if (seeding) {
    foot.append(
      jobButton(
        "stop-seeding",
        "Stop seeding",
        "Stop giving this torrent's bytes away. The files stay.",
        () => act("stop_seeding", { id: job.id }),
      ),
    );
  }

  // A site asking for a password wants one, not a fresh address. Ahead of
  // New link when that is the reason, and matched on the kind for the same
  // reason New link is matched on it.
  if (failed && job.error_kind === "auth.required") {
    const signIn = jobButton(
      "sign-in",
      "Sign in",
      "Save a password for this site, then try again",
      () => signInFor(now(), { command: "resume_job" }),
    );
    signIn.classList.add("is-wanted");
    foot.append(signIn);
  }

  // For a link that expired while the download sat waiting. The bytes are
  // still good; only the way back to the rest of them is stale, so this
  // changes the address and keeps the file.
  //
  // Offered on anything stopped, because an address can go stale while a
  // download sits paused and nothing about the pause says whether it has.
  // A failure does say: `wants_new_url` in failure.rs picks out the kinds a
  // new address fixes, and gives the reason for picking at all -- offering
  // one on a full disk is an invitation to waste time. A failure with no
  // kind, or one nothing matched, still gets it: not knowing is not the
  // same as knowing it would not help.
  const vague = !job.error_kind || job.error_kind === "unknown.unclassified";
  if (!going && !seeding && (!failed || vague || NEEDS_NEW_LINK.has(job.error_kind))) {
    const refresh = jobButton(
      "new-link",
      "New link",
      "Paste a fresh address and carry on from here",
      () => askForNewLink(now()),
    );
    // On a failure a fresh address is known to fix, this is the answer
    // rather than one of several things worth trying -- so it is the one
    // thing in a row of grey that is not grey. On a paused download it is
    // an offer, and stays grey.
    if (failed && NEEDS_NEW_LINK.has(job.error_kind)) refresh.classList.add("is-wanted");
    foot.append(refresh);
  }

  // How a failed row leaves without anything being claimed about it. Cancel,
  // one icon to the right, deletes the partial file and writes the download
  // down as cancelled; this records only that the failure was read, because
  // nothing happened to the download.
  if (failed) {
    foot.append(dismissButton(job, "Take this off the list. It stays in History, bytes and all."));
  }

  main.append(title, progress, foot);

  if (job.error) {
    const error = document.createElement("div");
    error.className = "job-error";
    error.textContent = job.error;
    main.append(error);
  }

  // Not an error, and styled so it does not read as one: the download is
  // fine. This is where a second address that turned out to serve different
  // bytes gets said out loud, rather than being dropped in silence.
  if (job.note) {
    const note = document.createElement("div");
    note.className = "job-note";
    note.textContent = job.note;
    main.append(note);
  }

  const controls = document.createElement("div");
  controls.className = "job-controls";

  // No pause for a torrent that is only seeding: the download is over, and
  // the engine refuses both Pause and Resume for a finished job -- a button
  // whose only outcome is a refusal is worse than no button.
  if (!seeding && (!going || canPause(job))) {
    // Resume is the right word for a download that stopped half way and the
    // wrong one for a download that broke: there is nothing to resume, and
    // the honest promise is another attempt that may fail the same way.
    // History has called it Try again for as long as it has had a menu.
    const word = going ? "Pause" : failed ? "Try again" : "Resume";
    const toggle = iconButton(going ? "pause" : "play", word);
    toggle.dataset.key = "toggle";
    toggle.onclick = () => act(going ? "pause_job" : "resume_job", { id: job.id });
    controls.append(toggle);
  }

  // Before its metadata arrives as well as after.
  const torrent = Boolean(job.torrent) || isTorrent(job.url);
  const cancel = iconButton("close", "Cancel", { quiet: true });
  cancel.dataset.key = "cancel";
  // It cannot be undone, and the tooltip saying so is invisible until a
  // mouse happens to rest on it -- while clearing history, which deletes no
  // file at all, has always asked first.
  cancel.title = torrent
    ? "Stop this torrent and take it off the list. Its files stay."
    : "Stop and delete what has been downloaded";
  cancel.onclick = async () => {
    // The two are not the same act. An ordinary download's half-written file
    // is scratch and goes; a torrent writes its real files in their real
    // place, and the engine leaves them there.
    const sure = await confirmDialog(
      torrent
        ? `Stop ${job.filename}? What has been downloaded stays in its folder.`
        : `Stop ${job.filename} and delete the ${bytes(now().downloaded)} downloaded so far? Pausing keeps it.`,
      {
        confirm: torrent ? "Stop it" : "Stop and delete",
        rememberKey: torrent ? "skip-cancel-torrent-confirm" : "skip-cancel-download-confirm",
      },
    );
    if (sure) act("cancel_job", { id: job.id });
  };
  controls.append(cancel);

  card.replaceChildren(pickTile(job, kept), main, controls);
  if (pane?.id === job.id) card.append(pane.el);

  let said = "";
  return (job) => {
    // An unknown total means the server never told us; a moving
    // indeterminate bar is honest where a percentage would be invented. But
    // nothing is moving once it has failed or been paused, so nor is the bar.
    const known = typeof job.total === "number" && job.total > 0;
    const fraction = known ? Math.min(job.downloaded / job.total, 1) : 0;
    size.textContent = known
      ? `${bytes(job.downloaded)} / ${bytes(job.total)}`
      : bytes(job.downloaded);
    const still = failed || job.state === "paused" || job.state === "cancelled";
    bar.className = known || still ? "bar" : "bar indeterminate";
    filled.style.width = `${(fraction * 100).toFixed(1)}%`;
    pct.textContent = known ? `${Math.floor(fraction * 100)}%` : "";

    const fresh = jobFacts(job);
    const text = fresh.map((part) => part.textContent).join("|");
    if (text !== said) {
      said = text;
      facts.replaceChildren(...fresh);
    }
  };
}

/** Takes a row off the list at once, and puts it back if the engine objects. */
function dismissButton(job, title) {
  return jobButton("dismiss", "Dismiss", title, () => {
    dismissed.add(job.id);
    renderJobs(latest?.jobs ?? []);
    invoke("dismiss_job", { id: job.id }).catch((error) => {
      dismissed.delete(job.id);
      renderJobs(latest?.jobs ?? []);
      toast(String(error), true);
    });
  });
}

/** What is known about the copy that is already here, in a sentence or two. */
function alreadySaid(have) {
  const day = startOfDay(have.when_ms);
  const today = startOfDay(Date.now());
  const date = new Date(have.when_ms);
  const sameYear = date.getFullYear() === new Date().getFullYear();
  const when =
    day === today
      ? "today"
      : day === startOfDay(today - 1)
        ? "yesterday"
        : `on ${date.toLocaleDateString([], {
            day: "numeric",
            month: "long",
            ...(sameYear ? {} : { year: "numeric" }),
          })}`;
  const folder = have.path.replace(/[\\/][^\\/]*$/, "");
  if (!have.downloaded) return `You already have this file. It was saved in ${folder} ${when}.`;
  return have.there
    ? `You already downloaded this ${when}. It is in ${folder}.`
    : `You already downloaded this ${when}. The file has been moved or deleted since.`;
}

/**
 * A download that is here already, waiting to hear whether it is wanted
 * again.
 *
 * Nothing about it is moving and nothing has been fetched, so there is no
 * bar, no cap and no link to replace: only what is known, and the two
 * answers. Neither is Cancel, which would write down a download that never
 * was.
 */
function fillRepeat(card, job) {
  const main = document.createElement("div");
  main.className = "job-main";

  const name = document.createElement("div");
  name.className = "job-name";
  name.textContent = job.already.path.replace(/^.*[\\/]/, "");
  name.title = job.url;

  const note = document.createElement("div");
  note.className = "job-note";
  note.textContent = alreadySaid(job.already);

  const foot = document.createElement("div");
  foot.className = "job-foot";
  const facts = document.createElement("span");
  facts.className = "job-facts";
  const size = job.total ? ` \u00B7 ${bytes(job.total)}` : "";
  facts.append(fact("check", stateLabel(job) + size));
  const spacer = document.createElement("span");
  spacer.className = "spacer";
  foot.append(facts, spacer);
  if (job.already.there) {
    foot.append(
      jobButton("reveal", "Show in folder", "Open the folder with the copy you have", () =>
        invoke("reveal", { path: job.already.path }).catch((error) => toast(String(error), true)),
      ),
    );
  }
  foot.append(dismissButton(job, "Take this off the list. The copy you have stays."));
  main.append(name, note, foot);

  const controls = document.createElement("div");
  controls.className = "job-controls";
  const again = iconButton("speed", "Download again");
  again.dataset.key = "toggle";
  again.title = "Fetch it again. The copy you have stays.";
  again.onclick = () => act("resume_job", { id: job.id });
  controls.append(again);

  card.replaceChildren(fileTile(job.filename), main, controls);
  return () => {};
}

async function askForNewLink(job) {
  // Not window.prompt: the webview draws that one itself, titled
  // "tauri.localhost says", in the system's light colours -- the app
  // looking for a moment like a web page that got loose.
  const answer = await askFor(`A fresh address for ${job.filename}:`, {
    value: job.url,
    placeholder: "https://…",
    confirm: "Use this address",
    // Offered, not demanded. A link that merely timed out needs no new
    // cookie, but a signed one usually expires together with the
    // cookie that authorised it -- and replacing only the address then
    // earns the same refusal a moment later.
    extra: {
      label: "Fresh cookies, if the old ones expired too",
      placeholder: "name=value; name=value",
    },
  });
  if (answer?.value) {
    await act("refresh_link", { id: job.id, url: answer.value, cookies: answer.extra });
  }
}

/** The caps a download or a queue can be held to, as Settings lists them. */
const LIMIT_STEPS = [
  0, 131072, 524288, 1048576, 2097152, 5242880, 10485760, 26214400, 52428800,
];

/**
 * The listed caps, with one they do not list folded in where it belongs.
 *
 * A cap set from somewhere this list does not offer -- the aria2 interface,
 * or a list this window has since shortened -- is shown rather than rounded
 * to the nearest listed one, which would quietly change it on the next
 * click.
 */
const amountSteps = (current) =>
  LIMIT_STEPS.includes(current) ? LIMIT_STEPS : [...LIMIT_STEPS, current].sort((a, b) => a - b);

/**
 * A cap for one download, nested inside the app-wide one.
 *
 * Per download because the global limit is the wrong tool for the usual
 * reason somebody wants one: a single enormous thing should be made to get
 * out of everything else's way, not the whole app slowed down to make room
 * for it. It can only ever slow this download further -- the engine nests
 * the two limiters, so a per-download cap above the global one buys nothing,
 * and this control cannot be used to escape a limit somebody else set.
 */
function limitPicker(job, title) {
  const pick = document.createElement("select");
  pick.className = "job-queue job-limit";
  pick.title = title;

  const current = job.speed_limit ?? 0;
  for (const step of amountSteps(current)) {
    const option = document.createElement("option");
    option.value = String(step);
    option.textContent = step === 0 ? "No cap" : rate(step);
    pick.append(option);
  }
  pick.value = String(current);
  // `bytesPerSec`, not `bytes_per_sec`: Tauri renames a command's arguments
  // to camelCase, and the snake_case spelling arrives as nothing at all.
  pick.onchange = () => act("set_job_limit", { id: job.id, bytesPerSec: Number(pick.value) });
  return pick;
}

/** One that landed: what it was, how big, and the way back to it. */
function doneRow(job) {
  const row = document.createElement("div");
  row.className = "done-row";

  const tick = icon("check");
  tick.classList.add("tick");

  const name = document.createElement("span");
  name.className = "name";
  name.textContent = job.filename;
  name.title = job.url;

  const meta = document.createElement("span");
  meta.className = "meta";
  meta.textContent = bytes(job.downloaded);

  const check = iconButton("check", "Verify", { quiet: true });
  check.title = "Check it against the hash its source published";
  check.onclick = () => verifyDownload(job);

  const open = iconButton("folder", "Open folder");
  open.onclick = () =>
    invoke("reveal", { path: `${job.output_dir}\\${job.filename}` }).catch((error) =>
      toast(String(error), true),
    );

  row.append(tick, name, meta, check, open);
  row.title = "Drag it into a folder or a chat to copy the file there";
  carries(row, `${job.output_dir}\\${job.filename}`);
  if (job.note) {
    const note = document.createElement("span");
    note.className = "note";
    note.textContent = job.note;
    row.append(note);
  }
  return row;
}

/**
 * The order downloads landed in, as far as this window has seen.
 *
 * The engine lists them in the order they were to be started, which says
 * nothing about which finished last.
 */
const landedAt = new Map();

/** What the finished strip was last built from, and which rows were in it. */
let doneSignature = "";
let doneIds = null;

function renderJobs(jobs) {
  // A row waved away comes back if the same download fails again, and an id
  // the engine has stopped mentioning should not sit in here for the life of
  // the window. Both fall out of one pass: anything in the set that is not
  // failed in this snapshot, or asking whether it is wanted, has no business
  // being in it.
  if (dismissed.size) {
    const failing = new Set(
      jobs.filter((job) => job.state === "failed" || job.already).map((job) => job.id),
    );
    for (const id of dismissed) {
      if (!failing.has(id)) dismissed.delete(id);
    }
  }

  // A cancelled download is a decision somebody made and is done being
  // looked at, so it goes to History where Resume and Remove are. A failed
  // one stays -- see `working` -- until it is tried again or waved away.
  const live = ordered(
    jobs.filter((job) => working(job) && !dismissed.has(job.id)).filter(matchesFilter),
  );

  if (dragging) {
    // The rows are where the drag has put them. Their figures go on moving;
    // which rows there are, and in what order, waits for the drop.
    for (const job of live) if (cards.has(job.id)) cardFor(job);
    return;
  }

  if (pane && !live.some((job) => job.id === pane.id)) closePane({ redraw: false });

  arrange(live.map(cardFor));
  for (const id of cards.keys()) {
    if (!live.some((job) => job.id === id)) cards.delete(id);
  }
  if (picked.size) renderPicked();

  // With nothing running, the panel below already says to drop a file or
  // paste a URL, so saying it again here would be the same sentence twice.
  // A search that found nothing is the one case it cannot explain.
  $("jobs-none").hidden = live.length > 0 || !listFilter;
  $("active-count").textContent = live.length ? `(${live.length})` : "";
  $("jobs").classList.toggle("can-drag", live.length > 1 && !listFilter);

  // Of every download, whatever the search is showing: "all" means all.
  $("pause-all").hidden = !jobs.some((job) => canPause(job));
  $("resume-all").hidden = !jobs.some((job) => job.state === "paused" && !job.already);

  renderLanded(jobs);
}

/**
 * The last few that landed, where you were already looking.
 *
 * History keeps the whole record, so repeating all of it here would make two
 * lists of one thing.
 */
function renderLanded(jobs) {
  const all = jobs.filter((job) => job.state === "completed" && !working(job));
  for (const job of all) if (!landedAt.has(job.id)) landedAt.set(job.id, landedAt.size);
  const recent = all
    .filter(matchesFilter)
    .sort((a, b) => landedAt.get(b.id) - landedAt.get(a.id))
    .slice(0, RECENT_DONE);

  const signature = JSON.stringify(recent.map((job) => [job.id, job.filename, job.downloaded, job.note]));
  if (signature === doneSignature) return;
  doneSignature = signature;

  $("done-wrap").hidden = recent.length === 0;
  $("done-count").textContent = `(${recent.length})`;
  $("done-list").replaceChildren(...recent.map(doneRow));

  // One that has just arrived is lit for a moment, so the eye can follow it
  // from the list it left. Not on the first look, when everything is new.
  if (doneIds && motion()) {
    recent.forEach((job, index) => {
      if (doneIds.has(job.id)) return;
      $("done-list").children[index].animate(
        [{ boxShadow: "inset 0 0 0 99px var(--accent-soft)" }, { boxShadow: "inset 0 0 0 99px transparent" }],
        { duration: 1200, easing: "ease-out" },
      );
    });
  }
  doneIds = new Set(all.map((job) => job.id));
}

// --------------------------------------------------------- moving the rows

/** Whether the list has been drawn once. The first drawing is not an event. */
let listDrawn = false;

/** Puts the rows in this order, moving only what is not already there. */
function arrange(wanted) {
  const box = $("jobs");
  const before = [...box.children];
  if (before.length === wanted.length && before.every((el, at) => el === wanted[at])) return;

  const staying = new Set(wanted);
  const move = () => {
    for (const el of before) if (!staying.has(el)) el.remove();
    wanted.forEach((el, at) => {
      if (box.children[at] !== el) box.insertBefore(el, box.children[at] ?? null);
    });
  };
  if (!motion() || !listDrawn) {
    move();
    listDrawn = true;
    return;
  }

  for (const el of before) if (!staying.has(el)) fadeAway(el);
  glide(before.filter((el) => staying.has(el)), move);
  const known = new Set(before);
  for (const el of wanted) {
    if (known.has(el)) continue;
    el.animate(
      [{ opacity: 0, transform: "translateY(-6px)" }, { opacity: 1, transform: "none" }],
      { duration: 200, easing: "ease-out" },
    );
  }
}

/**
 * Makes a change, and slides each row from where it was to where it is.
 *
 * Measured before and after rather than worked out, so it does not matter
 * what the change was -- and measured wherever a row happens to be, so one
 * that is already sliding carries on from there.
 */
function glide(rows, change) {
  const was = new Map(rows.map((el) => [el, el.getBoundingClientRect().top]));
  change();
  for (const [el, top] of was) {
    const moved = top - el.getBoundingClientRect().top;
    if (!moved) continue;
    el.animate([{ transform: `translateY(${moved}px)` }, { transform: "none" }], {
      duration: 180,
      easing: "ease",
    });
  }
}

/** Leaves a picture of a row fading where it was, while the rest close up. */
function fadeAway(el) {
  const { top, left, width } = el.getBoundingClientRect();
  const ghost = el.cloneNode(true);
  ghost.classList.add("is-leaving");
  ghost.inert = true;
  Object.assign(ghost.style, { top: `${top}px`, left: `${left}px`, width: `${width}px` });
  document.body.append(ghost);
  ghost
    .animate([{ opacity: 1 }, { opacity: 0 }], { duration: 180, easing: "ease-out", fill: "forwards" })
    .finished.finally(() => ghost.remove());
}

// ------------------------------------------------------- dragging the rows

/**
 * Where in a list something dropped at `y` belongs.
 *
 * `middles` are the middles of the other rows, top to bottom, as they stood
 * when the drag began. Never measured during it: they are moving out of the
 * way, and asking a moving row where it is gives an answer that changes
 * because it was asked.
 */
function insertionIndex(middles, y) {
  return middles.filter((middle) => middle < y).length;
}

/** The list with one item taken out and put back at another place. */
function reordered(list, from, to) {
  const next = [...list];
  next.splice(to, 0, ...next.splice(from, 1));
  return next;
}

/** The drag in progress, or null. Set once a press has become one. */
let dragging = null;

/**
 * Tells the engine the order on screen, and shows it straight away.
 *
 * All of it rather than the one that moved: the list may have been sorted by
 * name until now, and what somebody was looking at when they let go is what
 * they meant.
 */
async function commitOrder(ids) {
  const mine = new Map(ids.map((id, at) => [id, at]));
  pendingOrder = mine;
  setListOrder("custom");
  renderJobs(latest.jobs ?? []);
  try {
    await invoke("reorder_jobs", { order: ids });
  } catch (error) {
    toast(String(error), true);
  }
  // Unless another drag has finished in the meantime, whose order it is now.
  if (pendingOrder !== mine) return;
  await refresh();
  if (pendingOrder === mine) pendingOrder = null;
}

const idOf = (el) => Number(el.dataset.id);

// Pointer events rather than the browser's own drag and drop. That one
// belongs to dropping links and files on the window: its handlers take any
// drop anywhere and try to download it, and it draws a ghost of the row
// that cannot be styled. Preventing the default press means it never starts.
$("jobs").addEventListener("pointerdown", (press) => {
  const row = press.target.closest(".job");
  if (press.button !== 0 || !row || !$("jobs").classList.contains("can-drag")) return;
  // Held down, these pick the row out instead of picking it up.
  if (press.ctrlKey || press.shiftKey) return;
  // Things in a row that are for something else, text to be copied included.
  if (press.target.closest("button, select, input, a, .job-error, .job-note, .job-pane")) return;
  press.preventDefault();

  const scroller = $("jobs").closest("main");
  const startScroll = scroller.scrollTop;
  let pointer = press.clientY;
  let frame = 0;

  // How far the row has been carried, counting what scrolled past beneath.
  const carried = () => pointer - press.clientY + (scroller.scrollTop - startScroll);

  const lift = () => {
    const rows = [...$("jobs").children];
    const from = rows.indexOf(row);
    const boxes = rows.map((el) => el.getBoundingClientRect());
    const others = boxes.filter((_, at) => at !== from);
    dragging = {
      rows,
      from,
      to: from,
      middle: boxes[from].top + boxes[from].height / 2,
      middles: others.map((box) => box.top + box.height / 2),
      // What the rest shift by: this row, and the gap that goes with it.
      room: boxes[from].height + (parseFloat(getComputedStyle($("jobs")).rowGap) || 0),
    };
    row.classList.add("is-lifted");
    $("jobs").classList.add("is-sorting");
    $("jobs").classList.toggle("is-still", !motion());
    follow();
  };

  const place = () => {
    const { rows, from, middle, middles, room } = dragging;
    row.style.transform = `translateY(${carried()}px)`;
    dragging.to = insertionIndex(middles, middle + carried());
    let at = 0;
    for (const el of rows) {
      if (el === row) continue;
      // Rows between where it was and where it would go close up behind it
      // and open in front of it. The gap is where it will land.
      const shift = at >= dragging.to && at < from ? room : at < dragging.to && at >= from ? -room : 0;
      el.style.transform = shift ? `translateY(${shift}px)` : "";
      at += 1;
    }
  };

  // Every frame rather than on each movement, so holding the row at the edge
  // of the list goes on scrolling while the hand is still.
  const follow = () => {
    const { top, bottom } = scroller.getBoundingClientRect();
    if (pointer < top + 48) scroller.scrollTop -= 9;
    else if (pointer > bottom - 48) scroller.scrollTop += 9;
    place();
    frame = requestAnimationFrame(follow);
  };

  const onMove = (event) => {
    pointer = event.clientY;
    // A few pixels first, so that a click with an unsteady hand is a click.
    if (!dragging && Math.abs(event.clientY - press.clientY) > 5) lift();
  };
  const stop = (keep) => {
    window.removeEventListener("pointermove", onMove);
    window.removeEventListener("pointerup", onUp);
    window.removeEventListener("pointercancel", onCancel);
    window.removeEventListener("keydown", onKey, true);
    cancelAnimationFrame(frame);
    if (!dragging) return;

    const { rows, from, to } = dragging;
    dragging = null;
    const order = keep && to !== from ? reordered(rows, from, to) : rows;
    const settle = () => {
      $("jobs").classList.remove("is-sorting", "is-still");
      row.classList.remove("is-lifted");
      for (const el of rows) el.style.transform = "";
      for (const el of order) $("jobs").append(el);
    };
    // From wherever each row is being shown now to where it belongs.
    if (motion()) glide(rows, settle);
    else settle();
    if (order === rows) renderJobs(latest.jobs ?? []);
    else commitOrder(order.map(idOf));
  };
  const onUp = () => stop(true);
  const onCancel = () => stop(false);
  const onKey = (event) => {
    if (event.key !== "Escape" || !dragging) return;
    event.preventDefault();
    event.stopPropagation();
    stop(false);
  };

  window.addEventListener("pointermove", onMove);
  window.addEventListener("pointerup", onUp);
  window.addEventListener("pointercancel", onCancel);
  window.addEventListener("keydown", onKey, true);
});

// Ctrl and Shift on a row do what they do on a file in Explorer.
$("jobs").addEventListener("mousedown", (press) => {
  // Which would otherwise select the words between the two rows.
  if (press.shiftKey && !press.target.closest("input, select, .job-error, .job-note")) press.preventDefault();
});
$("jobs").addEventListener("click", (event) => {
  if (!event.ctrlKey && !event.shiftKey) return;
  const row = event.target.closest(".job");
  if (!row || event.target.closest("button, select, input, a, .job-pane")) return;
  const id = idOf(row);
  if (!pickable().includes(id)) return;
  pick(id, event.shiftKey || !picked.has(id), { through: event.shiftKey });
});

document.addEventListener("keydown", (event) => {
  if ($("panel-active").hidden || document.querySelector(".modal-overlay:not([hidden])")) return;
  if (event.key === "Escape" && picked.size && !dragging) pickNone();
  if (event.key.toLowerCase() !== "a" || !event.ctrlKey || event.altKey || event.shiftKey) return;
  // In a field it means the words in the field.
  if (event.target.closest?.('input:not([type="checkbox"]), textarea')) return;
  const rows = pickable();
  if (!rows.length) return;
  event.preventDefault();
  for (const id of rows) picked.add(id);
  renderPicked();
});

const pickedIds = () => pickedJobs().map((job) => job.id);
$("picked-pause").addEventListener("click", () => act("pause_these", { ids: pickedIds() }));
$("picked-resume").addEventListener("click", () => act("resume_these", { ids: pickedIds() }));
$("picked-top").addEventListener("click", pickedToTop);
$("picked-cancel").addEventListener("click", cancelPicked);
$("picked-none").addEventListener("click", pickNone);
$("picked-queue").addEventListener("change", async (event) => {
  const queue = event.target.value === "" ? null : Number(event.target.value);
  event.target.blur();
  try {
    for (const id of pickedIds()) takeQueues(await invoke("assign_queue", { id, queue }));
  } catch (error) {
    toast(String(error), true);
  }
  refresh();
});

// The same thing without a mouse: Alt and an arrow, from anything in the row.
$("jobs").addEventListener("keydown", (event) => {
  const row = event.target.closest(".job");
  const by = event.key === "ArrowUp" ? -1 : event.key === "ArrowDown" ? 1 : 0;
  if (!event.altKey || !by || !row || !$("jobs").classList.contains("can-drag")) return;
  event.preventDefault();
  const rows = [...$("jobs").children];
  const from = rows.indexOf(row);
  const to = from + by;
  if (to < 0 || to >= rows.length) return;
  const held = event.target;
  commitOrder(reordered(rows, from, to).map(idOf));
  // Moving an element in the page takes the keyboard off it.
  held.focus({ preventScroll: true });
  row.scrollIntoView({ block: "nearest" });
});

// ------------------------------------------------- dragging a file out

/** True while a finished file is being carried, and for a moment after. */
let carrying = false;

/**
 * Lets a row be dragged out of the window as the file it stands for.
 *
 * Only the first few pixels happen here. Windows does the carrying, and tells
 * the page nothing until it is over -- not even that the button came up.
 */
function carries(row, path) {
  row.classList.add("can-carry");
  row.addEventListener("pointerdown", (press) => {
    if (press.button !== 0 || press.target.closest("button, input, a, summary, pre")) return;
    const stop = () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", stop);
      window.removeEventListener("pointercancel", stop);
    };
    const onMove = async (event) => {
      if (Math.hypot(event.clientX - press.clientX, event.clientY - press.clientY) < 6) return;
      stop();
      carrying = true;
      try {
        await invoke("drag_out", { path });
      } catch (error) {
        toast(String(error), true);
      }
      // Dropped back on this window, the page hears of it after the answer.
      setTimeout(() => (carrying = false), 300);
    };
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", stop);
    window.addEventListener("pointercancel", stop);
  });
  // The browser's own, which would carry the words in the row.
  row.addEventListener("dragstart", (event) => event.preventDefault());
}

// --------------------------------------------------------- inside a torrent

/**
 * The torrent whose details are open, or null. One at a time.
 *
 * Its figures are asked for only while it is open and in view: a torrent can
 * hold thousands of files, every one with a number that moves.
 */
let pane = null;

const PANE_EVERY = 1000;

function openPane(id) {
  if (pane) closePane({ redraw: false });
  const el = document.createElement("div");
  el.className = "job-pane";
  pane = { id, el, tab: "files", data: null, rows: new Map(), search: "", sending: false, timer: 0 };
  pane.timer = setInterval(() => {
    if (!$("panel-active").hidden && !document.hidden) refreshPane();
  }, PANE_EVERY);
  renderJobs(latest.jobs ?? []);
  drawPane();
  refreshPane();
}

function closePane({ redraw = true } = {}) {
  if (!pane) return;
  clearInterval(pane.timer);
  pane.el.remove();
  pane = null;
  if (redraw) renderJobs(latest.jobs ?? []);
}

async function refreshPane() {
  const asked = pane;
  if (!asked) return;
  try {
    const data = await invoke("torrent_details", { id: asked.id });
    // Closed, or opened on another torrent, while the answer was coming.
    if (pane !== asked) return;
    pane.data = data;
    pane.trouble = "";
  } catch (error) {
    if (pane !== asked) return;
    pane.trouble = String(error);
  }
  drawPane();
}

const PANE_TABS = [
  ["files", "Files"],
  ["peers", "Peers"],
  ["trackers", "Trackers"],
];

/** Draws the pane, keeping whatever is already there and still right. */
function drawPane() {
  const { el, data, tab } = pane;
  if (!el.firstChild) {
    const tabs = document.createElement("div");
    tabs.className = "pane-tabs";
    for (const [key, label] of PANE_TABS) {
      const button = document.createElement("button");
      button.className = "pane-tab";
      button.dataset.tab = key;
      button.textContent = label;
      button.onclick = () => {
        pane.tab = key;
        drawPane();
      };
      tabs.append(button);
    }
    const summary = document.createElement("small");
    summary.className = "pane-summary";
    tabs.append(summary);
    const body = document.createElement("div");
    body.className = "pane-body";
    el.append(tabs, body);
  }
  for (const button of el.querySelectorAll(".pane-tab")) {
    button.setAttribute("aria-pressed", String(button.dataset.tab === tab));
  }

  // The answer to "why is this slow", which is what brings most people here.
  const torrent = jobNow(pane.id)?.torrent;
  const connected = (torrent?.seeders ?? 0) + (torrent?.leechers ?? 0);
  el.querySelector(".pane-summary").textContent =
    `${connected} connected of ${torrent?.known ?? 0} known` +
    (torrent?.connecting ? `, trying ${torrent.connecting} more` : "");

  const body = el.querySelector(".pane-body");
  if (body.dataset.tab !== tab) {
    body.dataset.tab = tab;
    body.replaceChildren();
    pane.rows.clear();
  }
  if (!data) {
    body.replaceChildren(empty(pane.trouble || "Asking the torrent engine…"));
    return;
  }
  if (tab === "files") drawFiles(body, data);
  else if (tab === "peers") drawPeers(body, data);
  else drawTrackers(body, data);
}

/** Kinds of file worth opening before all of it is here. */
const PLAYABLE = new Set(["Video", "Audio"]);

function drawFiles(body, data) {
  const files = data.files.filter((file) => !file.padding);
  if (!pane.rows.size) {
    const list = document.createElement("div");
    list.className = "pane-files";
    for (const file of files) {
      const row = paneFileRow(file, files.length > 1);
      pane.rows.set(file.index, row);
      list.append(row.el);
    }
    // Only once there are enough of them to get lost among.
    if (files.length > 12) {
      const search = document.createElement("input");
      search.type = "search";
      search.className = "pane-search";
      search.placeholder = "Find a file…";
      search.setAttribute("aria-label", "Find a file");
      search.addEventListener("input", () => {
        const wanted = search.value.trim().toLowerCase();
        for (const file of files) {
          pane.rows.get(file.index).el.hidden = !file.path.toLowerCase().includes(wanted);
        }
      });
      body.replaceChildren(search, list);
    } else {
      body.replaceChildren(list);
    }
  }
  for (const file of files) pane.rows.get(file.index)?.paint(file, data);
}

/** One file of a torrent: whether it is wanted, and how much of it is here. */
function paneFileRow(file, choosable) {
  const el = document.createElement("div");
  el.className = "pane-file";

  const label = document.createElement("label");
  const tick = document.createElement("input");
  tick.type = "checkbox";
  // One file is not a choice.
  tick.hidden = !choosable;
  tick.addEventListener("change", () => sendChoice(tick));
  const name = document.createElement("span");
  name.className = "pane-name";
  name.textContent = file.path;
  label.append(tick, name);

  const bar = document.createElement("div");
  bar.className = "bar";
  const filled = document.createElement("span");
  bar.append(filled);
  const size = document.createElement("span");
  size.className = "pane-size";

  const order = document.createElement("button");
  order.className = "job-act";
  order.onclick = () => {
    const stop = order.getAttribute("aria-pressed") === "true";
    paneAct("fetch_in_order", { id: pane.id, file: stop ? null : file.index });
  };
  const play = document.createElement("button");
  play.className = "job-act";
  play.textContent = "Open";
  play.title = "Open what there is of it so far";
  play.onclick = () =>
    // A torrent writes its paths with forward slashes, and Explorer does not
    // read them.
    invoke("open_file", {
      path: `${pane.data.folder}\\${file.path.replaceAll("/", "\\")}`,
    }).catch((error) =>
      toast(String(error), true),
    );

  // A column of its own whether or not it holds anything, so that the sizes
  // stay one above another.
  const acts = document.createElement("span");
  acts.className = "pane-acts";
  acts.append(play, order);
  el.append(label, bar, size, acts);
  const paint = (file, data) => {
    const whole = file.length > 0 && file.downloaded >= file.length;
    const ordered = data.in_order === file.index;
    if (!pane.sending) tick.checked = file.chosen;
    el.classList.toggle("is-left-out", !file.chosen);
    filled.style.width = `${file.length ? Math.min((file.downloaded / file.length) * 100, 100) : 0}%`;
    size.textContent = !data.files_measured
      ? "checking…"
      : whole
        ? bytes(file.length)
        : `${bytes(file.downloaded)} / ${bytes(file.length)}`;
    order.hidden = whole || !file.chosen;
    order.textContent = ordered ? "Any order" : "In order";
    order.title = ordered
      ? "Let the torrent pick the order again, which gets everything sooner"
      : "Fetch this file from the beginning, so it can be opened before it is finished";
    order.setAttribute("aria-pressed", String(ordered));
    play.hidden = !(
      data.folder &&
      file.downloaded > 0 &&
      (whole || ordered) &&
      PLAYABLE.has(categoryOf(file.path).category)
    );
  };
  return { el, tick, index: file.index, paint };
}

/** Sends the boxes as they are now ticked. */
async function sendChoice(changed) {
  const files = [...pane.rows.values()].filter((row) => row.tick.checked).map((row) => row.index);
  if (!files.length) {
    changed.checked = true;
    toast("At least one file has to be fetched. Cancel stops the whole torrent.", true);
    return;
  }
  // Until this is answered the engine's list is the old one, and painting
  // from it would untick the box that has just been ticked.
  const mine = pane;
  mine.sending = true;
  try {
    await invoke("choose_torrent_files", { id: mine.id, files });
  } catch (error) {
    toast(String(error), true);
  }
  mine.sending = false;
  if (pane === mine) refreshPane();
}

async function paneAct(command, args) {
  const mine = pane;
  try {
    const data = await invoke(command, args);
    if (pane !== mine) return;
    pane.data = data;
    drawPane();
  } catch (error) {
    toast(String(error), true);
  }
}

function drawPeers(body, data) {
  if (!data.peers.length) {
    body.replaceChildren(empty("Nobody is connected right now."));
    return;
  }
  const table = document.createElement("table");
  table.className = "pane-peers";
  const line = (kind, cells) => {
    const row = document.createElement("tr");
    for (const text of cells) {
      const cell = document.createElement(kind);
      cell.textContent = text;
      row.append(cell);
    }
    return row;
  };
  const head = document.createElement("thead");
  head.append(line("th", ["Address", "Program", "Over", "Got from it", "Given to it"]));
  const rows = document.createElement("tbody");
  // Biggest suppliers first, as the engine sends them. Past a hundred nobody
  // is reading, and the rest have given next to nothing.
  for (const peer of data.peers.slice(0, 100)) {
    rows.append(
      line("td", [
        // A stranger arriving is worth marking: it is the only sign there is
        // that the port can be reached from outside.
        peer.incoming ? `${peer.address} (came to us)` : peer.address,
        peer.client ?? "\u2014",
        peer.transport ?? "\u2014",
        bytes(peer.fetched),
        bytes(peer.uploaded),
      ]),
    );
  }
  table.append(head, rows);
  body.replaceChildren(table);
}

function drawTrackers(body, data) {
  if (!data.trackers.length) {
    body.replaceChildren(empty("It has no trackers. Peers are found through the DHT and each other."));
    return;
  }
  const list = document.createElement("ul");
  list.className = "pane-trackers";
  for (const tracker of data.trackers) {
    const item = document.createElement("li");
    item.textContent = tracker;
    list.append(item);
  }
  const note = document.createElement("p");
  note.className = "note";
  note.textContent =
    "A torrent's trackers are fixed when it is added. Ones named in Settings are added to public torrents from then on.";
  body.replaceChildren(list, note);
}

/** Says under its switch which lines a download would come over right now. */
async function showLines() {
  let lines;
  try {
    lines = await invoke("internet_lines");
  } catch {
    return;
  }
  const names = lines.names ?? [];
  $("lines-now").textContent = lines.covered
    ? "A VPN is on, and it is never gone round, so only that is used."
    : names.length > 1
      ? `Connected now: ${names.slice(0, -1).join(", ")} and ${names.at(-1)}.`
      : names.length
        ? `Only ${names[0]} is connected now. Connect another and it is used too.`
        : "Nothing is connected now.";
}

function showFolder() {
  const where = downloadDir || "Your Downloads folder (default)";
  $("folder-path").textContent = where;
  $("sidebar-folder-path").textContent = where;
  $("sidebar-folder").title = `${where} — click to change it`;
  $("reset-folder").hidden = !downloadDir;
}

function renderSettings(settings, force = false) {
  // Always, even mid-interaction: this is the value the next save will
  // carry, and a stale one would revert the folder.
  downloadDir = settings?.download_dir ?? downloadDir;
  hiddenBrowsers = settings?.hidden_browsers ?? hiddenBrowsers;
  if (!settings || (!force && document.activeElement?.closest("#panel-settings"))) {
    // Not while the user is in the middle of changing something: a tick
    // landing mid-interaction would reset the control under their cursor.
    return;
  }
  $("integration").checked = settings.browser_integration;
  // Through `offerAmount`, because either of these may hold a number this
  // dropdown does not offer -- typed here, or set from the command line.
  // Assigning `.value` to one of those leaves the control showing nothing
  // at all, which reads as the setting having been lost.
  offerAmount($("min-size"), settings.min_takeover_bytes);
  offerAmount($("speed-limit"), settings.speed_limit_bytes_per_sec ?? 0);
  offerAmount($("data-allowance"), settings.data_allowance_bytes ?? 0);
  offerChoice($("data-allowance-hours"), String(settings.data_allowance_hours ?? 24), (hours) => `${hours} hours`);
  $("data-allowance-hours").disabled = !settings.data_allowance_bytes;
  $("watch-clipboard").checked = settings.watch_clipboard ?? false;
  $("max-concurrent").value = String(settings.max_concurrent_downloads);
  $("torrent-port").value = String(settings.torrent_port ?? 51413);
  $("torrent-forward-port").checked = settings.torrent_forward_port ?? true;
  $("use-every-line").checked = settings.use_every_line ?? false;
  showLines();
  $("torrent-utp").checked = settings.torrent_utp ?? true;
  // One per line, which is how it was typed and how it is read back. The
  // engine stores a list, so the two have to agree about the separator.
  $("torrent-trackers").value = (settings.torrent_trackers ?? []).join("\n");
  $("seed-after").checked = settings.seed_after_download ?? false;
  $("seed-ratio").value = String(settings.seed_ratio_percent ?? 100);
  $("seed-minutes").value = String(settings.seed_minutes ?? 0);
  $("seed-upload-limit").value = String(settings.seed_upload_limit_bytes_per_sec ?? 0);
  showSeedTargets();
  $("sort-into-folders").checked = settings.sort_into_folders ?? true;
  $("wake-for-schedule").checked = settings.wake_for_schedule ?? true;
  $("scan-downloads").checked = settings.scan_downloads ?? true;
  $("extract-zips").checked = settings.extract_zips ?? false;
  $("web-interface").checked = settings.web_interface ?? false;
  $("web-port").value = String(settings.web_port || 8077);
  $("rpc-interface").checked = settings.rpc_interface ?? false;
  $("rpc-port").value = String(settings.rpc_port || 6800);
  showWebInterface();
  showRpcInterface();
  $("hook-program").value = settings.hook_program ?? "";
  // One per line, because each element is one argument and a line is
  // the only separator that cannot appear inside one.
  $("hook-arguments").value = (settings.hook_arguments ?? []).join("\n");
  $("start-with-windows").checked = settings.start_with_windows;
  $("auto-update").checked = settings.auto_update ?? true;
  $("resume-on-start").checked = settings.resume_on_start;
  $("post-action").value = settings.post_action;
  $("countdown").value = String(settings.post_action_countdown_secs);
  $("proxy-mode").value = settings.proxy ?? "system";
  $("video-quality").value = settings.video_quality ?? "best";
  offerChoice($("video-subtitles"), settings.video_subtitles ?? "", (language) => language);
  $("proxy-address").value = settings.proxy_address ?? "";
  showProxyAddress();
  showFolder();
}

/**
 * The seeding targets, only while there is seeding for them to govern.
 *
 * Greyed rather than hidden, so that what switching it on would involve can
 * be read before switching it on.
 */
function showSeedTargets() {
  for (const id of ["seed-ratio", "seed-minutes", "seed-upload-limit"]) {
    $(id).disabled = !$("seed-after").checked;
    $(id).closest(".row").classList.toggle("is-off", $(id).disabled);
  }
}
$("seed-after").addEventListener("change", showSeedTargets);

/**
 * Shows the port and the link only while the interface is switched on.
 *
 * The link is asked for rather than assembled here: it holds the key,
 * which lives in Windows Credential Manager and never reaches this page
 * except as part of the address it is shown in.
 */
async function showWebInterface() {
  const on = $("web-interface").checked;
  $("web-port-row").hidden = !on;
  $("web-address-row").hidden = !on;
  if (!on) {
    webAddress = null;
    return;
  }
  try {
    webAddress = await invoke("web_address");
    const shown = $("web-address-row").querySelector("span");
    const note = shown.querySelector("small");
    shown.firstChild.textContent = webAddress ? `${webAddress.split("?")[0]} ` : "Open this on the other device ";
    note.hidden = false;
  } catch {
    // The engine answered with nothing useful. The checkbox still shows
    // what was asked for; the link simply is not offered.
    webAddress = null;
  }
}

/** The address of the web interface, key and all, or null while it is off. */
let webAddress = null;

// Not in the list that simply saves: the link can only be asked for once
// the engine has the setting, so the save is awaited before the row is
// filled in. Without that the row appears empty the first time it is
// switched on, which looks like the feature not working.
$("web-interface").addEventListener("change", async () => {
  $("web-port-row").hidden = !$("web-interface").checked;
  await saveSettings();
  await showWebInterface();
});

/**
 * The RPC rows, and the secret to paste into a client.
 *
 * Asked for rather than held here for the same reason as the web
 * interface's link: it lives in Credential Manager, and the page only ever
 * sees it because somebody pressed the button that shows it.
 */
async function showRpcInterface() {
  const on = $("rpc-interface").checked;
  $("rpc-port-row").hidden = !on;
  $("rpc-secret-row").hidden = !on;
  if (!on) {
    rpcSecret = null;
    return;
  }
  try {
    rpcSecret = await invoke("rpc_secret");
  } catch {
    // The setting still shows what was asked for; the secret is simply
    // not offered.
    rpcSecret = null;
  }
}

/** The RPC secret, or null while the endpoint is off. */
let rpcSecret = null;

// Saved before the secret is asked for, because the engine only writes one
// once the setting says the endpoint is wanted.
$("rpc-interface").addEventListener("change", async () => {
  $("rpc-port-row").hidden = !$("rpc-interface").checked;
  await saveSettings();
  await showRpcInterface();
});

$("copy-rpc-secret").addEventListener("click", async () => {
  if (!rpcSecret) return;
  try {
    await navigator.clipboard.writeText(rpcSecret);
    toast("Secret copied. Paste it into the client's RPC secret box.");
  } catch {
    toast("Could not copy the secret", true);
  }
});

$("copy-web-address").addEventListener("click", async () => {
  if (!webAddress) return;
  try {
    await navigator.clipboard.writeText(webAddress);
    toast("Link copied. It holds the key, so treat it like a password.");
  } catch {
    toast("Could not copy the link", true);
  }
});

/** The address box is only meaningful for the one choice that uses it. */
function showProxyAddress() {
  // Three modes, three shapes. `manual` and `pac` share the address box
  // because they both need one; what they need is not the same thing, so
  // the label and the note beside it change with the mode rather than
  // leaving somebody to guess which is wanted.
  const mode = $("proxy-mode").value;
  const manual = mode === "manual";
  const script = mode === "pac";
  $("proxy-address-row").hidden = !manual && !script;
  $("proxy-address-label").textContent = script ? "Script address" : "Proxy address";
  $("proxy-address").placeholder = script ? "http://wpad/wpad.dat" : "http://127.0.0.1:3128";
  $("proxy-note").hidden = !manual;
  // Shown for both automatic modes: it explains what is happening, and
  // `auto` has no box of its own to explain itself with.
  $("proxy-script-note").hidden = !script && mode !== "auto";
}


function empty(message) {
  const element = document.createElement("div");
  element.className = "empty";
  element.textContent = message;
  return element;
}

// ---------------------------------------------------------------------------
// Speed graph
// ---------------------------------------------------------------------------

function drawGraph() {
  const canvas = $("graph");
  const ratio = window.devicePixelRatio || 1;
  const width = canvas.clientWidth;
  const height = canvas.clientHeight;
  if (!width) return;

  // Re-sizing the backing store clears it, so only do it when it changed.
  if (canvas.width !== width * ratio || canvas.height !== height * ratio) {
    canvas.width = width * ratio;
    canvas.height = height * ratio;
  }

  const context = canvas.getContext("2d");
  context.setTransform(ratio, 0, 0, ratio, 0, 0);
  context.clearRect(0, 0, width, height);

  // Scale to the window's own peak rather than an absolute ceiling: a 2 MB/s
  // line on a 1 Gb axis is a flat line that tells you nothing.
  const peak = Math.max(...history, 1);
  const step = width / (SAMPLES - 1);
  const y = (value) => height - 2 - (value / peak) * (height - 8);
  // Newest sample at the right edge, so a half-filled window reads as a
  // trace arriving rather than as a graph that stops in the middle.
  const left = width - (history.length - 1) * step;

  const line = new Path2D();
  const fill = new Path2D();
  fill.moveTo(left, height);
  history.forEach((value, index) => {
    const x = left + index * step;
    if (index === 0) line.moveTo(x, y(value));
    else line.lineTo(x, y(value));
    fill.lineTo(x, y(value));
  });
  fill.lineTo(width, height);
  fill.closePath();

  // From the stylesheet, so the line follows the theme and the accent.
  const colour = getComputedStyle(canvas).color;
  const gradient = context.createLinearGradient(0, 0, 0, height);
  gradient.addColorStop(0, `color-mix(in srgb, ${colour} 35%, transparent)`);
  gradient.addColorStop(1, `color-mix(in srgb, ${colour} 0%, transparent)`);
  context.fillStyle = gradient;
  context.fill(fill);

  context.strokeStyle = colour;
  context.lineWidth = 1.5;
  context.lineJoin = "round";
  context.stroke(line);
}

/** Shows the instant speed at the sample nearest the cursor, as in Steam's graph. */
function showGraphTip(event) {
  const canvas = $("graph");
  if (!history.length) return;

  const width = canvas.clientWidth;
  const height = canvas.clientHeight;
  const step = width / (SAMPLES - 1);
  // The same right-aligned mapping drawGraph uses, so the tooltip always
  // lands on the point it looks like it is pointing at.
  const left = width - (history.length - 1) * step;

  const rect = canvas.getBoundingClientRect();
  const mouseX = event.clientX - rect.left;
  const index = Math.max(0, Math.min(history.length - 1, Math.round((mouseX - left) / step)));
  const value = history[index];

  const peak = Math.max(...history, 1);
  const x = left + index * step;
  const y = height - 2 - (value / peak) * (height - 8);

  const tip = $("graph-tip");
  tip.textContent = rate(value);
  tip.style.left = `${canvas.offsetLeft + x}px`;
  tip.style.top = `${canvas.offsetTop + y}px`;
  tip.hidden = false;
}

function hideGraphTip() {
  $("graph-tip").hidden = true;
}

// --------------------------------------------------------- the activity card

// How long the card stays after the last download settles, and how long it
// then takes to go. The wait is there so the speed dropping to zero can be
// read rather than snatched off the screen; the fade matches the 500ms in
// styles.css with a little room, since `hidden` must not land early.
const ACTIVITY_SETTLE = 2500;
const ACTIVITY_FADE = 560;

// The card starts hidden -- see the markup -- because an app opened to
// nothing has no activity to report.
let activityShown = false;
let activitySettle = null;
let activityFade = null;

// Paused, queued and reconnecting all count: those are downloads the user
// means to come back to, and clearing the card out from under them would
// read as having lost them. It is the same set `stat-active` counts.
function anythingDoing(jobs) {
  return jobs.some((job) => !settled(job));
}

function showActivity() {
  clearTimeout(activitySettle);
  clearTimeout(activityFade);
  activitySettle = null;
  activityFade = null;
  if (activityShown) return;
  activityShown = true;

  const card = $("activity");
  card.hidden = false;
  // Reading a layout property forces `hidden` being gone to take effect
  // before the class comes off, so the opacity has somewhere to animate
  // from instead of jumping straight to full.
  void card.offsetWidth;
  card.classList.remove("is-idle");
  // The canvas only just got its width back, and `drawGraph` gives up on a
  // zero-width one.
  drawGraph();
}

function hideActivity() {
  if (!activityShown) return;
  activityShown = false;

  // The next download starts on a clean graph. The line and the peak belong
  // to the run that just ended, and keeping them would make the next one
  // look as though it began halfway through.
  history.length = 0;
  top.speed = 0;
  $("stat-peak").textContent = rate(0);

  const card = $("activity");
  card.classList.add("is-idle");
  // A timer rather than `transitionend`, because `prefers-reduced-motion`
  // takes the transition away and then the event never comes -- leaving an
  // invisible card still holding its space.
  activityFade = setTimeout(() => {
    if (!activityShown) card.hidden = true;
  }, ACTIVITY_FADE);
}

function updateActivity(jobs) {
  if (anythingDoing(jobs)) {
    showActivity();
    return;
  }
  if (activityShown && activitySettle === null) {
    activitySettle = setTimeout(() => {
      activitySettle = null;
      hideActivity();
    }, ACTIVITY_SETTLE);
  }
}

// ------------------------------------------------------------ a new release

// The notice on screen, and what it was last drawn for. The snapshot carries
// the finding on every tick: redrawing it each time would take the button out
// from under the pointer, and bring back a notice that had been closed.
let updateNote = null;
let updateDrawn = null;
// Closed by hand, for one version at one stage: "not now" to a download
// should not also hide that it has arrived.
let updateClosed = null;

function closeUpdate() {
  updateNote?.remove();
  updateNote = null;
  $("notices").hidden = $("notices").childElementCount === 0;
}

/**
 * Shows a notice with its buttons, in place of the one it replaces.
 *
 * Built only when `about` changes, so that a button is not taken out from
 * under the pointer that is on it. `null` for `about` takes it away.
 */
const standing = new Map();
function standingNotice(kind, about, say, actions) {
  const was = standing.get(kind);
  if ((was?.about ?? null) === about) return;
  was?.note.remove();
  standing.delete(kind);
  if (about !== null) {
    const note = document.createElement("div");
    note.className = "notice good";
    const text = document.createElement("p");
    text.append(...say());
    note.append(text);
    for (const [label, look, run] of actions) {
      const button = document.createElement("button");
      button.className = look;
      button.textContent = label;
      button.onclick = async () => {
        button.disabled = true;
        try {
          await run();
        } catch (error) {
          toast(String(error), true);
        }
        button.disabled = false;
      };
      note.append(button);
    }
    standing.set(kind, { about, note });
    $("notices").append(note);
  }
  $("notices").hidden = $("notices").childElementCount === 0;
}

function renderAllowance(allowance) {
  const back = allowance?.renews_in != null ? describeMinutes(allowance.renews_in) : null;
  // `describeMinutes` is written for "in …", and a day reads the same here.
  $("allowance-now").textContent = !allowance
    ? ""
    : back
      ? `${bytes(allowance.used)} used, starts again in ${back}`
      : "nothing used yet";
  standingNotice(
    "allowance",
    allowance?.spent ? `${allowance.limit} ${back}` : null,
    () => {
      const strong = document.createElement("strong");
      strong.textContent = `${bytes(allowance.limit)} downloaded`;
      return [strong, `, which is all you allowed. Downloads go on by themselves in ${back}.`];
    },
    [["Go on without a limit", "ghost", () => saveSettings({ data_allowance_bytes: 0 })]],
  );
}

function renderCopied(url) {
  const forget = async () => {
    await invoke("dismiss_copied");
    renderCopied(null);
  };
  standingNotice(
    "copied",
    url,
    () => {
      const strong = document.createElement("strong");
      strong.textContent = "Download what you copied?";
      const what = document.createElement("span");
      what.className = "notice-url";
      what.textContent = url;
      return [strong, " ", what];
    },
    [
      [
        "Download",
        "primary",
        async () => {
          await invoke("add_download", { url, filename: null });
          await forget();
          refresh();
        },
      ],
      ["Not now", "ghost", forget],
    ],
  );
}

// A new version is fetched by the app itself and put in place with one press.
// That press stays the user's, because it closes the program they are using.
function renderUpdate(found) {
  if (!found) return;
  const about = `${found.version} ${found.stage}`;
  if (updateClosed === about) return;
  const drawn = `${about} ${found.percent ?? ""} ${found.reason ?? ""}`;
  if (updateDrawn === drawn) return;
  updateDrawn = drawn;

  const text = document.createElement("p");
  const strong = document.createElement("strong");
  // textContent throughout: this came off the network, and a version is a
  // string somebody else chose.
  strong.textContent = `DivinePulse ${found.version}`;
  text.append(strong);

  // Only the words change while it comes down, so that "Not now" keeps the
  // focus and the pointer that are on it.
  if (updateNote?.dataset.about === about && found.stage === "downloading") {
    text.append(` is downloading: ${found.percent}%`);
    updateNote.querySelector("p").replaceWith(text);
    return;
  }

  const note = document.createElement("div");
  note.className = "notice good";
  note.dataset.about = about;
  note.append(text);

  const act = document.createElement("button");
  act.className = "primary";
  const doing = (label, run) => {
    act.textContent = label;
    act.onclick = async () => {
      act.disabled = true;
      try {
        await run();
      } catch (error) {
        act.disabled = false;
        toast(String(error), true);
      }
    };
    note.append(act);
  };

  if (found.stage === "ready") {
    text.append(" is ready. The app closes, updates and opens again, and downloads carry on.");
    doing("Update now", () => invoke("install_update"));
  } else if (found.stage === "downloading") {
    text.append(` is downloading: ${found.percent}%`);
  } else if (!found.sha256) {
    // Nothing to check the file against, so the app will not run it. It can
    // still be had the ordinary way, for somebody to look at and run.
    text.append(" has been published.");
    doing("Download it", async () => {
      await invoke("add_download", { url: found.download_url, filename: null, again: true });
      updateClosed = about;
      closeUpdate();
      toast("The installer is downloading. Run it once it finishes.");
      refresh();
    });
  } else {
    text.append(
      found.reason
        ? ` could not be downloaded: ${found.reason}.`
        : " has been published.",
    );
    doing(found.reason ? "Try again" : "Download it", async () => {
      await invoke("fetch_update");
      await refresh();
      // It can fail again before the next tick, which then brings the very
      // snapshot that was last drawn, and would be passed over as no news.
      lastSnapshotText = "";
    });
  }

  const dismiss = document.createElement("button");
  dismiss.className = "ghost";
  dismiss.textContent = "Not now";
  dismiss.onclick = () => {
    updateClosed = about;
    closeUpdate();
  };
  note.append(dismiss);

  updateNote?.remove();
  updateNote = note;
  $("notices").append(note);
  $("notices").hidden = false;
}

$("choose-link-app").onclick = () =>
  invoke("choose_link_app").catch((error) => toast(String(error), true));

$("check-update").onclick = async () => {
  const button = $("check-update");
  const status = $("update-status");
  button.disabled = true;
  status.textContent = "Checking\u2026";
  // Asked for by hand, so a notice closed earlier is wanted again.
  updateClosed = null;
  updateDrawn = null;
  try {
    const version = await invoke("check_for_update");
    status.textContent = version
      ? `Version ${version} is available`
      : `This is the newest version (${$("brand-version").textContent})`;
    refresh();
  } catch (error) {
    status.textContent = String(error);
  } finally {
    button.disabled = false;
  }
};

// The first start of a new version says so once. Otherwise an update that
// worked looks exactly like the app having closed by itself.
function sayIfUpdated(version) {
  const before = localStorage.getItem("lastVersion");
  if (before && before !== version) toast(`DivinePulse is now version ${version}.`);
  localStorage.setItem("lastVersion", version);
}

// ---------------------------------------------------------------------------
// Saying that a download failed
//
// Only inside the window. Windows' own notifications come from `notices.rs`,
// because nothing here runs while the window is hidden.
// ---------------------------------------------------------------------------

// What each job's state was on the previous snapshot, so a transition can be
// told apart from "still finished from before" on every tick -- otherwise a
// download that was already finished when the window opened would fire a
// message for something that happened before anyone was watching.
const lastJobState = new Map();

/**
 * Whether a snapshot has been seen yet.
 *
 * The first one describes whatever was already going when the window opened,
 * including anything the engine picked up from a previous run. None of that
 * is news, so it is recorded without being announced.
 */
let snapshotsSeen = false;

function sayWhatFailed(jobs) {
  const seen = new Set();
  for (const job of jobs) {
    seen.add(job.id);
    const was = lastJobState.get(job.id);
    lastJobState.set(job.id, job.state);
    const fresh = was === undefined;
    if (was === job.state) continue;

    // The row says it too, but the person may be on History or in Settings
    // when it happens and the row would go unseen.
    //
    // A job seen for the first time already failed counts. A link that is
    // refused outright fails well inside the half second between snapshots,
    // so there is no earlier state to have changed from -- and that is
    // exactly the case worth saying something about. Only on the opening
    // snapshot is it held back, where it would be old news.
    if (job.state === "failed" && (!fresh || snapshotsSeen)) {
      toast(`${job.filename} — ${job.error ?? "stopped unexpectedly"}`, true);
    }
  }

  // A job the engine no longer mentions at all should not haunt this map
  // forever.
  for (const id of lastJobState.keys()) {
    if (!seen.has(id)) lastJobState.delete(id);
  }

  snapshotsSeen = true;
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Queues
// ---------------------------------------------------------------------------

// The queues as the engine last reported them. Kept here because three
// separate things draw from it — the picker in the add form, the panel, and
// the select on every job card — and each of those would otherwise ask the
// engine for itself and show a list from a different instant.
let queues = [];

/** Re-reads the queues and redraws everything that shows them. */
async function refreshQueues() {
  try {
    queues = await invoke("queues");
  } catch (error) {
    // Not a toast. The engine runs without its database on purpose, and
    // somebody who never opens this panel should not be told about it.
    queues = [];
  }
  showQueuePicker();
  renderQueues();
  // The job list draws a queue select of its own, and it is built from this
  // list. Without redrawing here, the cards rendered before the queues
  // arrived keep no select at all -- which is every card on screen the first
  // time the window opens.
  refresh();
}

/**
 * What the pickers were last built from, so they are only rebuilt when the
 * thing they show changed.
 *
 * The snapshot arrives twice a second and the running and waiting counts
 * move with it, but none of those numbers appear on an option. Rebuilding a
 * `<select>`'s options closes it if it happens to be open, which on a list
 * that changes twice a second means a dropdown that cannot be used at all.
 */
let pickerSignature = "";

/**
 * Takes the queues the snapshot carried and redraws what shows them.
 *
 * The panel is redrawn whenever anything changed, counts included -- that is
 * what the panel is for. The pickers are left alone unless a name, a limit
 * or an on/off changed, since nothing else reaches an option's label.
 */
function takeQueues(fresh) {
  queues = fresh;

  const signature = JSON.stringify(
    fresh.map((queue) => [queue.id, queue.name, queue.max_concurrent, queue.enabled]),
  );
  if (signature !== pickerSignature) {
    pickerSignature = signature;
    // Every job card carries one of these too, but those are rebuilt with
    // the card, so only the one in the top bar needs saying here.
    showQueuePicker();
  }
  // Unconditionally, like the job list beside it. Skipping this when the
  // queues themselves had not changed left the panel showing whatever it
  // last managed to draw: a queue added while the Add button still held
  // focus was blocked once by the guard below and then never redrawn,
  // because nothing had "changed" by the time focus moved away.
  renderQueues();
}

/** Fills a select with the queues, keeping `chosen` selected if it is still there. */
function fillQueueOptions(select, chosen) {
  select.replaceChildren();
  const none = document.createElement("option");
  none.value = "";
  none.textContent = "No queue";
  select.append(none);
  for (const queue of queues) {
    const option = document.createElement("option");
    option.value = String(queue.id);
    // Said on the option rather than only in the panel, because this is
    // where the choice is actually made.
    option.textContent = queue.enabled
      ? `${queue.name} (${queue.max_concurrent} at once)`
      : `${queue.name} (off)`;
    select.append(option);
  }
  select.value = chosen == null ? "" : String(chosen);
  // A queue that has been removed since: fall back rather than leave the
  // select showing a blank with a value behind it.
  if (select.value !== (chosen == null ? "" : String(chosen))) select.value = "";
}

function showQueuePicker() {
  const wrap = $("queue-pick-wrap");
  const select = $("queue-pick");
  const chosen = select.value;
  wrap.hidden = queues.length === 0;
  fillQueueOptions(select, chosen === "" ? null : Number(chosen));
}

function renderQueues() {
  const list = $("queue-list");
  // Mid-edit, leave it be. This redraws twice a second now, and each card
  // holds a number field: rebuilding one while somebody is typing a new
  // limit into it takes the cursor away mid-digit.
  //
  // A field, not the whole panel. A button keeps focus after it is clicked,
  // so guarding on the panel meant pressing Add queue froze the very list
  // the press had just added to.
  // A select as well as a number field: replacing one closes its popup, so
  // without this an open limit dropdown would shut again twice a second.
  const editing = document.activeElement;
  if (
    (editing?.tagName === "INPUT" || editing?.tagName === "SELECT") &&
    editing.closest("#panel-queues")
  ) {
    return;
  }
  list.replaceChildren();

  if (queues.length === 0) {
    const empty = document.createElement("p");
    empty.className = "queues-empty";
    empty.textContent = "No queues yet. Name one above to start holding downloads back.";
    list.append(empty);
    return;
  }

  for (const queue of queues) {
    const card = document.createElement("div");
    card.className = queue.enabled ? "queue" : "queue is-off";

    const name = document.createElement("div");
    name.className = "queue-title";
    name.textContent = queue.name;

    const counts = document.createElement("div");
    counts.className = "queue-counts";
    // Both numbers always, including the zeroes: "0 waiting" is the answer
    // to "is anything stuck in here", and a field that disappears when it is
    // zero cannot give it.
    counts.textContent = `${queue.running} running · ${queue.waiting} waiting`;

    const atOnce = document.createElement("label");
    atOnce.className = "queue-at-once";
    const atOnceText = document.createElement("span");
    atOnceText.textContent = "at once";
    const atOnceInput = document.createElement("input");
    atOnceInput.type = "number";
    atOnceInput.min = "1";
    atOnceInput.max = "16";
    atOnceInput.step = "1";
    atOnceInput.value = String(queue.max_concurrent);
    atOnceInput.onchange = async () => {
      const wanted = Number(atOnceInput.value);
      if (!Number.isFinite(wanted) || wanted < 1) {
        atOnceInput.value = String(queue.max_concurrent);
        return;
      }
      // Set by name, which is how the engine identifies a queue to change:
      // the same request creates one and changes one.
      await queueAction("set_queue", { name: queue.name, maxConcurrent: wanted });
    };
    atOnce.append(atOnceText, atOnceInput);

    const toggle = document.createElement("button");
    toggle.type = "button";
    toggle.className = "ghost";
    toggle.textContent = queue.enabled ? "Switch off" : "Switch on";
    toggle.title = queue.enabled
      ? "Stop starting anything more from this queue"
      : "Let this queue start downloads again";
    toggle.onclick = () =>
      queueAction("enable_queue", { id: queue.id, enabled: !queue.enabled });

    const remove = document.createElement("button");
    remove.type = "button";
    // Ghost, not the solid red Cancel wears: removing a queue keeps every
    // download in it, so dressing it as destruction would overstate it.
    remove.className = "ghost queue-remove";
    remove.textContent = "Remove";
    remove.title = "Remove the queue. Its downloads are kept.";
    remove.onclick = async () => {
      const sure = await confirmDialog(
        `Remove the queue “${queue.name}”? Its downloads are kept and become ` +
          "unqueued, so anything waiting in it will start.",
        { confirm: "Remove" },
      );
      if (sure) await queueAction("remove_queue", { id: queue.id });
    };

    // Shared by everything the queue runs, not given to each of them: two
    // downloads out of a queue held to 1 MB/s come to 1 MB/s between them.
    const limit = document.createElement("label");
    limit.className = "queue-at-once";
    const limitText = document.createElement("span");
    limitText.textContent = "at most";
    const limitPick = document.createElement("select");
    limitPick.title =
      "Everything this queue runs, together, stays under this. The app-wide limit still applies.";
    const limitNow = queue.speed_limit ?? 0;
    for (const step of amountSteps(limitNow)) {
      const option = document.createElement("option");
      option.value = String(step);
      option.textContent = step === 0 ? "no limit" : rate(step);
      limitPick.append(option);
    }
    limitPick.value = String(limitNow);
    limitPick.onchange = () =>
      queueAction("set_queue_limit", { id: queue.id, bytesPerSec: Number(limitPick.value) });
    limit.append(limitText, limitPick);

    const controls = document.createElement("div");
    controls.className = "queue-controls";
    controls.append(atOnce, limit, toggle, remove);

    card.append(name, counts, controls);
    list.append(card);
  }
}

/** Sends a queue change and takes the fresh list straight from the reply. */
async function queueAction(command, args = {}) {
  try {
    queues = await invoke(command, args);
    showQueuePicker();
    renderQueues();
    // The list of downloads changes too: a queue change can start something.
    refresh();
  } catch (error) {
    toast(String(error), true);
  }
}

$("queue-add").addEventListener("submit", async (event) => {
  event.preventDefault();
  const name = $("queue-name").value.trim();
  if (!name) {
    $("queue-name").focus();
    return;
  }
  await queueAction("set_queue", {
    name,
    maxConcurrent: Math.max(1, Number($("queue-at-once").value) || 1),
  });
  $("queue-name").value = "";
});

$("pause-all").addEventListener("click", () => act("pause_all"));
$("resume-all").addEventListener("click", () => act("resume_all"));

async function act(command, args = {}) {
  try {
    await invoke(command, args);
    refresh();
  } catch (error) {
    toast(String(error), true);
  }
}

async function refresh() {
  try {
    render(await invoke("snapshot"));
  } catch (error) {
    $("engine-text").className = "bad";
    $("engine-text").textContent = "engine unavailable";
    toast(String(error), true);
  }
}

/** The argument box as a list: one line, one argument, blanks dropped. */
function hookArguments(text) {
  return text
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

async function saveSettings(overrides = {}) {
  const settings = {
    download_dir: downloadDir,
    hidden_browsers: hiddenBrowsers,
    browser_integration: $("integration").checked,
    min_takeover_bytes: Number($("min-size").value),
    max_concurrent_downloads: Number($("max-concurrent").value),
    speed_limit_bytes_per_sec: Number($("speed-limit").value),
    torrent_port: Number($("torrent-port").value) || 0,
    torrent_forward_port: $("torrent-forward-port").checked,
    use_every_line: $("use-every-line").checked,
    torrent_utp: $("torrent-utp").checked,
    torrent_trackers: $("torrent-trackers")
      .value.split("\n")
      .map((line) => line.trim())
      .filter(Boolean),
    seed_after_download: $("seed-after").checked,
    seed_ratio_percent: Number($("seed-ratio").value),
    seed_minutes: Number($("seed-minutes").value),
    seed_upload_limit_bytes_per_sec: Number($("seed-upload-limit").value),
    sort_into_folders: $("sort-into-folders").checked,
    wake_for_schedule: $("wake-for-schedule").checked,
    scan_downloads: $("scan-downloads").checked,
    extract_zips: $("extract-zips").checked,
    web_interface: $("web-interface").checked,
    web_port: Number($("web-port").value) || 0,
    rpc_interface: $("rpc-interface").checked,
    rpc_port: Number($("rpc-port").value) || 0,
    hook_program: $("hook-program").value.trim(),
    hook_arguments: hookArguments($("hook-arguments").value),
    start_with_windows: $("start-with-windows").checked,
    auto_update: $("auto-update").checked,
    resume_on_start: $("resume-on-start").checked,
    post_action: $("post-action").value,
    post_action_countdown_secs: Number($("countdown").value),
    video_quality: $("video-quality").value,
    video_subtitles: $("video-subtitles").value,
    data_allowance_bytes: Number($("data-allowance").value),
    data_allowance_hours: Number($("data-allowance-hours").value),
    watch_clipboard: $("watch-clipboard").checked,
    proxy: $("proxy-mode").value,
    proxy_address: $("proxy-address").value.trim(),
    ...overrides,
  };
  try {
    await invoke("save_settings", { settings });
    // Only once the engine has accepted it. A folder it refused must not
    // be shown as the current one.
    downloadDir = settings.download_dir;
    hiddenBrowsers = settings.hidden_browsers;
    showFolder();
    toast("Settings saved");
  } catch (error) {
    toast(String(error), true);
    // Put every control back to what the engine actually holds.
    //
    // This save carried the whole settings object, built from the panel, so
    // one field the engine refuses takes the rest down with it. Leaving the
    // refused value sitting in the control meant the next unrelated change
    // -- a checkbox three groups away -- rebuilt the same bad object and was
    // refused for the same reason, with an error naming a field the person
    // had not touched. Meanwhile every control showed a state the engine had
    // never accepted. Snapping back costs the text they just typed and is
    // worth it: the window should not show settings that are not in force.
    renderSettings(latest?.settings, true);
  }
}

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

/**
 * History is an archive, not a second download queue.
 *
 * It keeps every download for good, including the ones that worked: the
 * reason to look something up months later is almost always a file you did
 * get -- where it went, what its link was, whether to fetch it again. So the
 * rows are built to be read and found, not acted on. A row carries a glyph, a
 * name and one line of context; everything you can do to it is behind an
 * explicit menu, and clicking the row itself only selects it.
 *
 * It had two words for four outcomes before this -- "Finished" and
 * "Incomplete" -- which put a download the user cancelled, one that ran out
 * of disk and one they stopped for lunch under the same label.
 */

/** The four things a download can have turned out to be. */
const OUTCOMES = {
  completed: { label: "Completed", icon: "check" },
  incomplete: { label: "Incomplete", icon: "bang" },
  failed: { label: "Failed", icon: "warn" },
  cancelled: { label: "Cancelled", icon: "hollow" },
};

/**
 * Which of the four a stored row is.
 *
 * Read from the state alone. Cancelling used to be recorded as a failure
 * whose error text happened to read "cancelled", so telling a decision from
 * a fault meant comparing an English word against a field the server also
 * writes to.
 */
function outcomeOf(job) {
  switch (job.state) {
    case "completed":
      return "completed";
    case "failed":
      // Rows written before cancelling had a state of its own: a failure
      // whose whole error text is the word. Reading it here is the one
      // place that comparison is still right, because these rows cannot be
      // reclassified -- nothing knows now what they were then beyond this.
      return job.error === "cancelled" ? "cancelled" : "failed";
    case "cancelled":
      return "cancelled";
    // Paused: stopped without finishing and without anything going wrong.
    default:
      return "incomplete";
  }
}

/** The rows as last fetched. Filtering and searching never refetch. */
let historyRows = [];
/**
 * Why the engine has no history database, when it has none.
 *
 * Carried on every snapshot. Without it the pane says "Nothing has been
 * downloaded yet" over a database full of rows the app merely could not
 * open — which is exactly the lie that hid a version mismatch for a week.
 */
let storeError = null;
let historyOutcome = "all";
let historyQuery = "";
/** The selected row, which is all a click on one does. */
let historySelected = null;
/**
 * What the user has opened or closed by hand.
 *
 * Two sets rather than one, because "not closed" and "opened" are different
 * from the default, and a rebuild has to leave both alone.
 */
const daysClosed = new Set();
const daysOpened = new Set();
const openDetails = new Set();
/** The one open overflow menu, so anything else closes it. */
let openMenu = null;

const DAY = 86_400_000;

function startOfDay(ms) {
  const date = new Date(Number(ms));
  date.setHours(0, 0, 0, 0);
  return date.getTime();
}

/**
 * The heading over a day's downloads.
 *
 * Words where words are what people use. "TODAY" and "YESTERDAY" are how the
 * last two days are referred to, and a date is only worth spelling out once
 * it is far enough away to need spelling out.
 */
function dayHeading(dayMs) {
  const today = startOfDay(Date.now());
  const date = new Date(dayMs);
  const thisYear = date.getFullYear() === new Date().getFullYear();
  const spelled = date
    .toLocaleDateString(
      [],
      thisYear
        ? { day: "numeric", month: "long" }
        : { day: "numeric", month: "long", year: "numeric" },
    )
    .toUpperCase();
  if (dayMs === today) return `TODAY \u00B7 ${spelled}`;
  if (dayMs === startOfDay(today - 1)) return `YESTERDAY \u00B7 ${spelled}`;
  return spelled;
}

/** The time of day. The date is already on the group it sits in. */
function clockOf(ms) {
  if (!ms) return "";
  return new Date(Number(ms)).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

function dayIsOpen(dayMs) {
  if (daysClosed.has(dayMs)) return false;
  if (daysOpened.has(dayMs)) return true;
  // Today and yesterday open, everything older closed. A year of history
  // should not have to be scrolled past to reach this morning.
  return dayMs >= startOfDay(Date.now()) - DAY;
}

/**
 * The one line under the filename.
 *
 * A failed row spends it on the reason rather than on the word "failed",
 * which the glyph has already said. Repeating the status there would use the
 * only line the row has to tell you nothing.
 */
function metaFor(job, outcome) {
  const time = clockOf(job.at_ms);
  if (outcome === "completed") {
    return `Completed \u00B7 ${bytes(job.total ?? job.downloaded)} \u00B7 ${time}`;
  }
  if (outcome === "failed") {
    return `${job.error_summary || job.error || "Failed"} \u00B7 ${time}`;
  }
  const label = outcome === "cancelled" ? "Cancelled" : "Incomplete";
  const size = job.total
    ? `${bytes(job.downloaded)} of ${bytes(job.total)}`
    : `${bytes(job.downloaded)} downloaded`;
  return `${label} \u00B7 ${size} \u00B7 ${time}`;
}

/**
 * An icon with no word beside it.
 *
 * `iconButton` refuses to make one, for good reasons that still hold: a
 * symbol can be read differently by different people and a tooltip is
 * invisible until a mouse sits still on it. A history row carries two of
 * these and the words would crowd out the filename, so the label moves into
 * `aria-label` and a hidden span instead of being dropped. The control is
 * still named -- it is unnamed only to the eye, which has the tooltip.
 */
function iconOnlyButton(iconName, label) {
  const button = document.createElement("button");
  button.type = "button";
  button.className = "icon-only";
  button.append(icon(iconName));
  const said = document.createElement("span");
  said.className = "sr-only";
  said.textContent = label;
  button.append(said);
  button.title = label;
  button.setAttribute("aria-label", label);
  return button;
}

function closeMenu() {
  if (!openMenu) return;
  openMenu.menu.hidden = true;
  openMenu.button.setAttribute("aria-expanded", "false");
  openMenu = null;
}

/**
 * The row's actions, behind one button.
 *
 * Laying them out flat is what made the old rows look like a queue: four
 * controls each, on every row, for things you do to one row a month.
 */
function overflowMenu(items) {
  const wrap = document.createElement("div");
  wrap.className = "hmenu-wrap";

  const button = iconOnlyButton("more", "More actions");
  button.setAttribute("aria-haspopup", "true");
  button.setAttribute("aria-expanded", "false");

  const menu = document.createElement("div");
  menu.className = "hmenu";
  menu.hidden = true;
  menu.setAttribute("role", "menu");

  for (const item of items) {
    if (!item) {
      const line = document.createElement("div");
      line.className = "hmenu-line";
      menu.append(line);
      continue;
    }
    const entry = document.createElement("button");
    entry.type = "button";
    // Not `danger`: that is a filled red button elsewhere in this window,
    // and `button.danger` would win the background off a menu item.
    entry.className = item.danger ? "hmenu-item is-danger" : "hmenu-item";
    entry.setAttribute("role", "menuitem");
    entry.textContent = item.label;
    entry.onclick = () => {
      closeMenu();
      item.run();
    };
    menu.append(entry);
  }

  button.onclick = (event) => {
    // Otherwise the document handler below closes it in the same click, and
    // the row underneath takes the click as a selection.
    event.stopPropagation();
    const wasOpen = !menu.hidden;
    closeMenu();
    if (wasOpen) return;
    menu.hidden = false;
    button.setAttribute("aria-expanded", "true");
    openMenu = { menu, button };
  };
  // A click inside the menu is the menu's, not the row's.
  menu.addEventListener("click", (event) => event.stopPropagation());

  wrap.append(button, menu);
  return wrap;
}

function historyPath(job) {
  return `${job.output_dir}\\${job.filename}`;
}

async function copyLink(url) {
  try {
    await navigator.clipboard.writeText(url);
    toast("Link copied");
  } catch (error) {
    toast(String(error), true);
  }
}

/** Carries on from the bytes already on disk, where there are any. */
async function retryFromHistory(job) {
  try {
    await invoke("resume_from_history", { id: job.id });
    toast("Started \u2014 check the Downloads tab");
    showHistory();
  } catch (error) {
    toast(String(error), true);
  }
}

/**
 * Removes a downloaded file from the disk, having asked first.
 *
 * Only reachable on a download Windows Defender objected to. The engine
 * deliberately leaves such a file alone -- a download manager that silently
 * destroys what it fetched is worse than one that does not scan -- and this
 * is the other half of that decision: the person is told what was found and
 * then gets to decide.
 */
async function deleteDownload(job) {
  const sure = await confirmDialog(
    `Delete ${job.filename}? It is removed from the disk, not sent to the recycle bin.`,
    { confirm: "Delete it" },
  );
  if (!sure) return;
  try {
    await invoke("delete_file", { path: historyPath(job) });
    toast(`Deleted ${job.filename}.`);
  } catch (error) {
    toast(String(error), true);
  }
}

/**
 * Picks it up again from a different address, keeping the bytes it has.
 *
 * The same thing Try again does, with one field more. The engine treats a
 * replacement address exactly as it treats a new download's -- it is no more
 * trustworthy for having been typed in here -- and then carries on from what
 * is already on disk, which it verifies against the journal's block
 * checksums before adding to.
 */
async function relinkFromHistory(job) {
  const url = await askFor(`A fresh address for ${job.filename}:`, {
    value: job.url,
    placeholder: "https://\u2026",
    confirm: "Use this address",
  });
  if (!url || !url.trim()) return;
  try {
    await invoke("resume_from_history", { id: job.id, url: url.trim() });
    toast("Started \u2014 check the Downloads tab");
    showHistory();
  } catch (error) {
    toast(String(error), true);
  }
}

/**
 * Fetches it again from scratch.
 *
 * A finished download has nothing to resume, so this is a new job from the
 * old address rather than a retry of the old one. And it says that another
 * copy is what is wanted, or the engine would ask.
 */
async function downloadAgain(job) {
  try {
    await invoke("add_download", { url: job.url, filename: null, again: true });
    toast("Added \u2014 check the Downloads tab");
  } catch (error) {
    toast(String(error), true);
  }
}

async function removeFromHistory(job) {
  try {
    await invoke("remove_history_row", { id: job.id });
    if (historySelected === job.id) historySelected = null;
    showHistory();
  } catch (error) {
    toast(String(error), true);
  }
}

/** Where an unfinished download is actually managed. */
function showInDownloads(job) {
  const search = $("search");
  search.value = job.filename;
  search.dispatchEvent(new Event("input"));
  selectTab($("tab-active"));
}

/** Everything the error knew, for the one person in a hundred who opens it. */
function technicalDetails(job) {
  const lines = [];
  if (job.error_kind) lines.push(`Kind: ${job.error_kind}`);
  if (job.error) lines.push(`Error: ${job.error}`);
  lines.push(`URL: ${job.url}`);
  lines.push(`Folder: ${job.output_dir}`);
  lines.push(
    job.total
      ? `Progress: ${bytes(job.downloaded)} of ${bytes(job.total)}`
      : `Downloaded: ${bytes(job.downloaded)}`,
  );
  lines.push(`When: ${new Date(Number(job.at_ms)).toLocaleString()}`);
  return lines.join("\n");
}

function historyMenuItems(job, outcome) {
  const path = historyPath(job);
  const shell = (command) => () =>
    invoke(command, { path }).catch((error) => toast(String(error), true));
  const items = [];

  if (outcome === "incomplete") {
    // Still live work. The engine is holding this one and the Downloads tab
    // is already showing it, so a second set of controls here would be two
    // ways to drive one download.
    items.push({ label: "Show in Downloads", run: () => showInDownloads(job) });
  } else if (outcome === "completed") {
    items.push({ label: "Open file", run: shell("open_file") });
  } else {
    // A detection is the one failure Try again cannot help with: the file
    // is already there and downloading it again would find the same thing.
    // What it leaves somebody with is a file they now want gone, so that is
    // what is offered instead.
    if (job.error_kind === "content.infected") {
      items.push({ label: "Delete the file…", danger: true, run: () => deleteDownload(job) });
    } else {
      items.push({
        label: outcome === "failed" ? "Try again" : "Download again",
        run: () => retryFromHistory(job),
      });
    }
    // The reason most big downloads fail is that their address stopped
    // working, and Try again on its own fails the same way for the same
    // reason. These two were put here because a failed download used to be
    // taken off the Downloads list the moment it failed, which left the card
    // that offers them unreachable. It is not taken off any more -- but a
    // failure from a previous run of the app is in History and nowhere else,
    // since the list is rebuilt from unfinished work alone, so this is still
    // the only way to reach one of those.
    if (outcome === "failed") {
      // A site that wants a password needs one, not a fresh address, so
      // this comes first when that is the reason. Matched on the kind
      // rather than on the message, because matching on prose makes the
      // wording load-bearing: rewording it would quietly remove the entry.
      if (job.error_kind === "auth.required") {
        items.push({
          label: "Sign in…",
          run: () => signInFor(job, { command: "resume_from_history" }),
        });
      }
      items.push({ label: "New link…", run: () => relinkFromHistory(job) });
    }
  }

  items.push({ label: "Open folder", run: shell("reveal") });
  items.push({ label: "Copy link", run: () => copyLink(job.url) });

  if (outcome === "completed") {
    items.push({ label: "Check against a hash\u2026", run: () => verifyDownload(job) });
    items.push({ label: "Download again", run: () => downloadAgain(job) });
  }

  if (outcome !== "incomplete") {
    // Removing a paused row would delete a download that can still be
    // resumed, which is not what tidying a list should do.
    items.push(null);
    items.push({
      label: "Remove from history",
      danger: true,
      run: () => removeFromHistory(job),
    });
  }
  return items;
}

function historyRow(job) {
  const outcome = outcomeOf(job);
  const row = document.createElement("div");
  row.className = historySelected === job.id ? "hrow is-selected" : "hrow";

  const status = document.createElement("span");
  status.className = `hstatus ${outcome}`;
  status.append(icon(OUTCOMES[outcome].icon));
  // The glyph is the primary cue, so it carries the word for anyone not
  // reading it by eye.
  const said = document.createElement("span");
  said.className = "sr-only";
  said.textContent = OUTCOMES[outcome].label;
  status.append(said);
  status.title = OUTCOMES[outcome].label;

  const main = document.createElement("div");
  main.className = "hrow-main";

  const name = document.createElement("div");
  name.className = "name";
  name.textContent = job.filename;
  name.title = job.url;

  const meta = document.createElement("div");
  meta.className = "meta";
  meta.textContent = metaFor(job, outcome);
  // The first thing cut short in a narrow window, so the whole line has to
  // stay reachable somewhere.
  meta.title = meta.textContent;

  main.append(name, meta);

  if (job.error) {
    const details = document.createElement("details");
    details.className = "hdetails";
    details.open = openDetails.has(job.id);

    const summary = document.createElement("summary");
    const chev = icon("chevron");
    chev.classList.add("chev");
    const label = document.createElement("span");
    label.textContent = "Technical details";
    summary.append(chev, label);
    details.append(summary);

    const pre = document.createElement("pre");
    pre.textContent = technicalDetails(job);
    details.append(pre);

    // Survives the rebuild that a filter change or a retry causes.
    details.addEventListener("toggle", () => {
      if (details.open) openDetails.add(job.id);
      else openDetails.delete(job.id);
    });
    main.append(details);
  }

  const actions = document.createElement("div");
  actions.className = "hrow-actions";
  const folder = iconOnlyButton("folder", "Open folder");
  folder.onclick = (event) => {
    event.stopPropagation();
    invoke("reveal", { path: historyPath(job) }).catch((error) => toast(String(error), true));
  };
  actions.append(folder, overflowMenu(historyMenuItems(job, outcome)));

  row.append(status, main, actions);
  if (outcome === "completed") carries(row, historyPath(job));
  row.addEventListener("click", (event) => {
    // A click in the details pane is someone reading it, not picking a row.
    if (event.target.closest(".hdetails")) return;
    historySelected = historySelected === job.id ? null : job.id;
    renderHistory();
  });
  return row;
}

function renderHistory() {
  closeMenu();
  const box = $("history");

  // Before the empty message: an unopenable database is not an empty one.
  if (storeError && !historyRows.length) {
    box.replaceChildren(empty(`History is unavailable: ${storeError}`));
    return;
  }

  if (!historyRows.length) {
    box.replaceChildren(empty("Nothing has been downloaded yet."));
    return;
  }

  const shown = historyRows.filter((job) => {
    if (historyOutcome !== "all" && outcomeOf(job) !== historyOutcome) return false;
    if (!historyQuery) return true;
    // The address as well as the name: a file saved under a name the server
    // chose is often remembered by where it came from.
    return (
      job.filename.toLowerCase().includes(historyQuery) ||
      job.url.toLowerCase().includes(historyQuery)
    );
  });

  if (!shown.length) {
    box.replaceChildren(empty("Nothing here matches."));
    return;
  }

  const days = new Map();
  for (const job of shown) {
    const key = startOfDay(job.at_ms);
    if (!days.has(key)) days.set(key, []);
    days.get(key).push(job);
  }

  const groups = [...days.entries()]
    .sort(([a], [b]) => b - a)
    .map(([day, jobs]) => {
      const group = document.createElement("details");
      group.className = "hgroup";
      group.open = dayIsOpen(day);

      const summary = document.createElement("summary");
      const chev = icon("chevron");
      chev.classList.add("chev");
      const heading = document.createElement("span");
      heading.textContent = dayHeading(day);

      // Said only while the rows cannot be seen: a count beside a list you
      // are looking at is a number you can already see.
      const count = document.createElement("span");
      count.className = "hcount";
      count.textContent = `${jobs.length} download${jobs.length === 1 ? "" : "s"}`;
      count.hidden = group.open;

      summary.append(chev, heading, count);
      group.append(summary);

      const rows = document.createElement("div");
      rows.className = "hgroup-rows";
      rows.append(...jobs.map(historyRow));
      group.append(rows);

      // Hiding the count rather than rebuilding: a re-render here would take
      // the focus off the heading the user just pressed.
      group.addEventListener("toggle", () => {
        count.hidden = group.open;
        if (group.open) {
          daysOpened.add(day);
          daysClosed.delete(day);
        } else {
          daysClosed.add(day);
          daysOpened.delete(day);
        }
      });
      return group;
    });

  box.replaceChildren(...groups);
}

async function showHistory() {
  try {
    // The archive is kept for good, so this is a ceiling rather than a page:
    // five hundred rows is more than the window can usefully scroll and the
    // search field is the way past it.
    historyRows = await invoke("history", { limit: 500 });
    renderHistory();
  } catch (error) {
    toast(String(error), true);
  }
}

// ------------------------------------------------------- looking inside

/**
 * Whether an address looks like an archive this can list.
 *
 * On the address alone, because the whole point is deciding before
 * fetching anything -- asking the server what it is would be a request,
 * and one that tells it somebody is interested.
 */
function looksLikeAnArchive(url) {
  try {
    return new URL(url).pathname.toLowerCase().endsWith(".zip");
  } catch {
    return false;
  }
}

/** Whether an address is a web page this could read for links. */
function looksLikeAWebAddress(url) {
  try {
    return ["http:", "https:"].includes(new URL(url).protocol);
  } catch {
    return false;
  }
}

/** Whether an address is a YouTube playlist or channel, and not one video. */
function isOnlyAPlaylist(url) {
  try {
    const { hostname, pathname, searchParams } = new URL(url);
    return (
      /(^|\.)youtube\.com$/.test(hostname) &&
      ((pathname === "/playlist" && searchParams.has("list")) ||
        /^\/(@|channel\/|c\/|user\/)/.test(pathname))
    );
  } catch {
    return false;
  }
}

function showPeekButton() {
  const url = $("url").value.trim();
  $("peek").hidden = !looksLikeAnArchive(url);
  $("grab").hidden = !looksLikeAWebAddress(url);
  $("grab").querySelector("span").textContent = /[?&]list=/.test(url) || isOnlyAPlaylist(url) ? "Get playlist" : "Get links";
}

// ----------------------------------------------------- lists in and out

// Both dialogs are opened by the Rust side, because the page has no file
// access of its own and is not given any: the engine is handed the text of
// a list, never a path to one.

$("import-list").addEventListener("click", async () => {
  const button = $("import-list");
  button.disabled = true;
  try {
    const result = await invoke("import_list", { queue: null });
    // Nothing means the dialog was dismissed, which is not a failure and
    // not worth a message.
    if (!result) return;
    const skipped = result.skipped
      ? `, ${result.skipped} skipped`
      : "";
    toast(`Queued ${result.added} download${result.added === 1 ? "" : "s"}${skipped}`);
    refresh();
  } catch (error) {
    toast(String(error), true);
  } finally {
    button.disabled = false;
  }
});

$("export-list").addEventListener("click", async () => {
  const button = $("export-list");
  button.disabled = true;
  try {
    const items = await invoke("export_list");
    if (items === null) return;
    toast(`Wrote ${items} download${items === 1 ? "" : "s"} to the list`);
  } catch (error) {
    toast(String(error), true);
  } finally {
    button.disabled = false;
  }
});

// ------------------------------------------------------- the link picker

/**
 * The last grab, and which of its links are ticked.
 *
 * Kept outside the render so that changing the filter, or going a level
 * deeper, does not lose what was already ticked.
 */
let grabbed = { links: [], chosen: new Set(), url: "", pages: 0, note: null };

$("grab").addEventListener("click", () => {
  const url = $("url").value.trim();
  if (!url) return;
  grabbed = { links: [], chosen: new Set(), url, pages: 0, note: null };
  runGrab(url, "this_page", $("grab"));
});

$("links-follow").addEventListener("click", async () => {
  const words = grabbed.feed ? $("links-words").value.trim() : "";
  if (await refreshFollows("follow_list", { url: grabbed.url, words })) {
    toast("Following. What is new will be downloaded; what is here now only if you tick it.");
  }
});

$("links-deeper").addEventListener("click", () => {
  // The ticks survive, because the deeper grab is a superset: everything
  // from the first page is found again.
  runGrab(grabbed.url, "and_what_it_links_to", $("links-deeper"));
});

async function runGrab(url, follow, button) {
  const label = button.querySelector("span") ?? button;
  const was = label.textContent;
  label.textContent = follow === "this_page" ? "Reading…" : "Reading the pages…";
  button.disabled = true;

  try {
    const result = await invoke("grab_links", { url, follow });
    grabbed.url = url;
    grabbed.links = result.links ?? [];
    grabbed.pages = result.pages ?? 0;
    grabbed.note = result.note ?? null;
    grabbed.videos = result.videos === true;
    grabbed.feed = result.feed === true;
    // Only the ones still present stay ticked.
    const present = new Set(grabbed.links.map((link) => link.url));
    grabbed.chosen = new Set([...grabbed.chosen].filter((url) => present.has(url)));
    // A deeper grab reads nothing new when the page linked to no pages, and
    // offering it again would just read them again.
    $("links-deeper").hidden = follow !== "this_page" || grabbed.videos || grabbed.feed;
    $("links-follow").hidden = !grabbed.videos && !grabbed.feed;
    $("links-follow").textContent = grabbed.feed ? "Follow this feed" : "Follow for new videos";
    $("links-words-row").hidden = !grabbed.feed;
    $("links-words").value = "";
    openLinks();
  } catch (error) {
    toast(String(error), true);
  } finally {
    label.textContent = was;
    button.disabled = false;
  }
}

/** What a file is likely to be called, going by its address alone. */
function nameIn(url) {
  try {
    const { protocol, pathname, searchParams } = new URL(url);
    return protocol === "magnet:"
      ? (searchParams.get("dn") ?? "")
      : decodeURIComponent(pathname.split("/").pop());
  } catch {
    return "";
  }
}

/** The addresses in a piece of text, each of them once. */
function addressesIn(text) {
  const found = text.split(/\s+/).filter((word) => /^((https?|ftps?|sftp):\/\/.|magnet:\?)/i.test(word));
  return [...new Set(found)];
}

/**
 * Shows the addresses somebody pasted or dropped, when there are several.
 *
 * The address box is one line, and a browser pastes into one by taking the
 * line breaks out: a list of links became one long address that led nowhere.
 * All ticked, since every one of them was chosen by somebody already.
 */
function offerSeveral(text) {
  const urls = addressesIn(text);
  if (urls.length < 2) return false;
  grabbed = {
    links: urls.map((url) => {
      const text = nameIn(url);
      const { category } = categoryOf(text);
      return { url, text, category: category === "other" ? undefined : category };
    }),
    chosen: new Set(urls),
    url: "",
    pages: 0,
    note: null,
    pasted: true,
  };
  for (const id of ["links-deeper", "links-follow", "links-words-row"]) $(id).hidden = true;
  openLinks();
  return true;
}

/** Which kind a link is filed under, for the filter and the row. */
function kindOf(link) {
  return link.category ?? "Other";
}

function openLinks() {
  const kinds = [...new Set(grabbed.links.map(kindOf))].sort();
  const picker = $("links-kind");
  const keep = kinds.includes(picker.value) ? picker.value : "";
  picker.replaceChildren();
  const all = document.createElement("option");
  all.value = "";
  all.textContent = "Everything";
  picker.append(all);
  for (const kind of kinds) {
    const option = document.createElement("option");
    option.value = kind;
    option.textContent = kind;
    picker.append(option);
  }
  picker.value = keep;

  renderLinks();

  const overlay = $("links-modal");
  if (!overlay.hidden) return;

  const close = $("links-close");
  const add = $("links-add");
  const every = $("links-every");

  const finish = () => {
    overlay.hidden = true;
    close.removeEventListener("click", onClose);
    add.removeEventListener("click", onAdd);
    every.removeEventListener("change", onEvery);
    picker.removeEventListener("change", renderLinks);
    overlay.removeEventListener("keydown", onKey);
  };
  const onClose = () => finish();
  const onEvery = () => {
    for (const link of shownLinks()) {
      if (every.checked) grabbed.chosen.add(link.url);
      else grabbed.chosen.delete(link.url);
    }
    renderLinks();
  };
  const onAdd = async () => {
    const urls = [...grabbed.chosen];
    if (urls.length === 0) {
      toast("Nothing is ticked.", true);
      return;
    }
    add.disabled = true;
    try {
      const queue = $("queue-pick").value;
      // A video from a list starts out under its title, and so does what is
      // in a feed. A page's link is named by its address, as ever: its words
      // are "click here".
      const names = new Map(grabbed.links.map((link) => [link.url, link.name ?? null]));
      const queued = await invoke("add_links", {
        urls,
        names: urls.map((url) => names.get(url) ?? null),
        queue: queue === "" ? null : Number(queue),
      });
      finish();
      toast(`Started ${queued} download${queued === 1 ? "" : "s"}.`);
      // The address box held a page, not a download. Leaving it there
      // invites pressing Download on it next.
      $("url").value = "";
      showPeekButton();
    } catch (error) {
      toast(String(error), true);
    } finally {
      add.disabled = false;
    }
  };
  const onKey = (event) => {
    if (event.key === "Escape") onClose();
  };

  close.addEventListener("click", onClose);
  add.addEventListener("click", onAdd);
  every.addEventListener("change", onEvery);
  picker.addEventListener("change", renderLinks);
  overlay.addEventListener("keydown", onKey);
  overlay.hidden = false;
  // What somebody pasted they want, so Enter is enough. A page's links are
  // still to be chosen from.
  (grabbed.pasted ? add : close).focus();
}

/** The links the filter is letting through. */
function shownLinks() {
  const kind = $("links-kind").value;
  return kind === "" ? grabbed.links : grabbed.links.filter((link) => kindOf(link) === kind);
}

function renderLinks() {
  const list = $("links-list");
  list.replaceChildren();
  const shown = shownLinks();

  for (const link of shown) {
    const row = document.createElement("label");
    row.className = "link-row";

    const tick = document.createElement("input");
    tick.type = "checkbox";
    tick.checked = grabbed.chosen.has(link.url);
    tick.addEventListener("change", () => {
      if (tick.checked) grabbed.chosen.add(link.url);
      else grabbed.chosen.delete(link.url);
      updateLinkCount();
    });

    const what = document.createElement("span");
    what.className = "link-what";
    const text = document.createElement("span");
    text.className = "link-text";
    // The address when the link had no words of its own, which is most
    // image sources and plenty of anchors.
    text.textContent = link.text || link.url;
    const url = document.createElement("span");
    url.className = "link-url";
    url.textContent = link.url;
    what.append(text, url);

    const kind = document.createElement("small");
    kind.className = "link-kind";
    kind.textContent = kindOf(link);

    row.append(tick, what, kind);
    list.append(row);
  }

  if (shown.length === 0) {
    list.append(empty("No links of that kind."));
  }

  const pages = grabbed.pages === 1 ? "page" : "pages";
  const thing = grabbed.videos ? "video" : "link";
  const counted = `${grabbed.links.length} ${thing}${grabbed.links.length === 1 ? "" : "s"}`;
  const where = grabbed.pasted
    ? "to download"
    : grabbed.feed
      ? "in this feed"
      : grabbed.videos
        ? "in this list"
        : `on ${grabbed.pages} ${pages}`;
  $("links-message").textContent = grabbed.note
    ? `${counted} ${where} — ${grabbed.note}.`
    : `${counted} ${where}.`;

  // Ticked when everything shown is ticked, and only then.
  $("links-every").checked =
    shown.length > 0 && shown.every((link) => grabbed.chosen.has(link.url));
  updateLinkCount();
}

function updateLinkCount() {
  const count = grabbed.chosen.size;
  $("links-add").textContent =
    count === 0 ? "Download the ticked ones" : `Download ${count}`;
  $("links-every").checked =
    shownLinks().length > 0 && shownLinks().every((link) => grabbed.chosen.has(link.url));
}

$("url").addEventListener("input", showPeekButton);

$("peek").addEventListener("click", async () => {
  const url = $("url").value.trim();
  if (!url) return;

  const button = $("peek");
  const label = button.querySelector("span");
  const was = label.textContent;
  label.textContent = "Looking…";
  button.disabled = true;

  try {
    const inside = await invoke("peek_archive", { url });
    showArchive(url, inside);
  } catch (error) {
    toast(String(error), true);
  } finally {
    label.textContent = was;
    button.disabled = false;
  }
});

function showArchive(url, inside) {
  const list = $("archive-list");
  list.replaceChildren();

  const entries = inside.entries ?? [];
  for (const entry of entries) {
    const row = document.createElement("div");
    row.className = "archive-row";

    const name = document.createElement("span");
    name.className = entry.is_directory ? "archive-name is-folder" : "archive-name";
    name.textContent = entry.name;

    const spacer = document.createElement("span");
    spacer.className = "spacer";

    const size = document.createElement("small");
    // A folder has no size of its own, and showing "0 B" for one reads as
    // an empty file rather than as a folder.
    size.textContent = entry.is_directory ? "" : bytes(entry.uncompressed);

    row.append(name, spacer, size);
    list.append(row);
  }

  if (entries.length === 0) {
    list.append(empty("There is nothing in this archive."));
  }

  const files = entries.filter((entry) => !entry.is_directory).length;
  $("archive-message").textContent = inside.truncated
    ? `The first ${files} files in this archive — there are more — ${bytes(inside.total_uncompressed)} unpacked so far.`
    : `${files} file${files === 1 ? "" : "s"} in this archive, ${bytes(inside.total_uncompressed)} unpacked.`;

  const overlay = $("archive-modal");
  const close = $("archive-close");
  const download = $("archive-download");

  const finish = () => {
    overlay.hidden = true;
    close.removeEventListener("click", onClose);
    download.removeEventListener("click", onDownload);
    overlay.removeEventListener("keydown", onKey);
  };
  const onClose = () => finish();
  const onDownload = () => {
    finish();
    // Straight into the ordinary path, with the address already in the
    // box: having just looked inside, being made to find the button again
    // would be absurd.
    $("add").requestSubmit();
  };
  const onKey = (event) => {
    if (event.key === "Escape") onClose();
  };

  close.addEventListener("click", onClose);
  download.addEventListener("click", onDownload);
  overlay.addEventListener("keydown", onKey);
  overlay.hidden = false;
  close.focus();
  // Named so the dialog says which archive, since the address box behind
  // it is covered.
  void url;
}

// ---------------------------------------------------------------------------
// Which files out of a torrent
// ---------------------------------------------------------------------------

/**
 * Torrents whose picker has already been put up.
 *
 * The snapshot carries `choosing` on every tick, twice a second, and
 * without this the dialog would be rebuilt from scratch under the ticks
 * somebody was in the middle of making. Forgotten once the engine stops
 * asking, so a torrent that comes back to the same question is asked again.
 */
const asked = new Set();

/** The open picker -- whose it is, and how to close it -- or null. */
let picking = null;

/** Everything in a torrent that is somebody's to choose. */
const offerable = (job) => (job.torrent?.files ?? []).filter((file) => !file.padding);

function updatePicker(jobs) {
  const waiting = jobs.filter((job) => job.torrent?.choosing && offerable(job).length > 0);
  for (const id of [...asked]) {
    if (!waiting.some((job) => job.id === id)) asked.delete(id);
  }
  if (picking) {
    // The time ran out, or it was stopped from somewhere else. A question
    // nobody is waiting on would only refuse the answer.
    const still = waiting.find((job) => job.id === picking.id);
    if (still) showTimeLeft(still);
    else picking.close();
  }
  // One at a time. Two of these stacked would mean the second was answered
  // by somebody who believed they were still looking at the first.
  if (picking) return;
  const next = waiting.find((job) => !asked.has(job.id));
  if (next) {
    asked.add(next.id);
    showPicker(next);
  }
}

function showTimeLeft(job) {
  const left = job.torrent?.choose_within_secs;
  $("pick-left").textContent =
    typeof left === "number"
      ? `Nothing is fetched until this is answered. It gives up in ${duration(left)}, and starting the download again asks again.`
      : "Nothing is fetched until this is answered.";
}

/** A torrent's path taken apart: the folder, and the file in it. */
function splitPath(path) {
  const cut = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  return cut < 0 ? ["", path] : [path.slice(0, cut), path.slice(cut + 1)];
}

/**
 * Asks which files of a torrent to fetch, and tells the engine.
 *
 * Starts from what the link suggested, or from everything, which is what the
 * engine did before it learned to ask: somebody who wants the lot is still
 * one button from it.
 */
function showPicker(job) {
  if (picking) picking.close();
  const files = offerable(job);
  const chosen = new Set(files.filter((file) => file.chosen).map((file) => file.index));

  const list = $("pick-list");
  const every = $("pick-every");
  const search = $("pick-search");
  const sort = $("pick-sort");
  const ok = $("pick-ok");
  const cancel = $("pick-cancel");

  // Built once and moved about after that, so that sorting or searching a
  // torrent of thousands does not make thousands of rows again.
  const rows = files.map((file) => {
    const [folder, name] = splitPath(file.path);
    const el = document.createElement("label");
    el.className = "link-row";
    const tick = document.createElement("input");
    tick.type = "checkbox";
    tick.checked = chosen.has(file.index);
    tick.addEventListener("change", () => {
      if (tick.checked) chosen.add(file.index);
      else chosen.delete(file.index);
      paint();
    });
    const what = document.createElement("span");
    what.className = "link-what";
    const text = document.createElement("span");
    text.className = "link-text";
    text.textContent = name;
    what.append(text);
    const size = document.createElement("small");
    size.className = "link-kind";
    size.textContent = bytes(file.length);
    el.append(tick, what, size);
    return { file, folder, name, el, tick };
  });

  // A heading for each folder, which is what tells two files called 01.mkv
  // apart, and a box to take or leave the whole of it.
  const folders = new Map();
  for (const row of rows) {
    if (!folders.has(row.folder)) folders.set(row.folder, { rows: [], open: true });
    folders.get(row.folder).rows.push(row);
  }
  const grouped = folders.size > 1 || !folders.has("");
  for (const [folder, group] of folders) {
    const el = document.createElement("div");
    el.className = "pick-folder";
    const tick = document.createElement("input");
    tick.type = "checkbox";
    tick.setAttribute("aria-label", `Everything in ${folder || "the top folder"}`);
    tick.addEventListener("change", () => setAll(group.rows.filter(shown), tick.checked));
    const toggle = document.createElement("button");
    toggle.type = "button";
    toggle.className = "pick-fold";
    toggle.addEventListener("click", () => {
      group.open = !group.open;
      arrangeRows();
    });
    const count = document.createElement("small");
    count.className = "link-kind";
    el.append(tick, toggle, count);
    Object.assign(group, { el, tick, toggle, count, name: folder || "Top folder" });
    // A long torrent opens as a list of its folders, which is one that can
    // be read.
    group.open = files.length <= 100 || folders.size === 1;
  }

  const shown = (row) => row.file.path.toLowerCase().includes(search.value.trim().toLowerCase());
  const setAll = (some, on) => {
    for (const row of some) {
      row.tick.checked = on;
      if (on) chosen.add(row.file.index);
      else chosen.delete(row.file.index);
    }
    paint();
  };

  const arrangeRows = () => {
    const by = {
      torrent: (a, b) => a.file.index - b.file.index,
      name: (a, b) => a.name.localeCompare(b.name, undefined, { numeric: true }),
      size: (a, b) => b.file.length - a.file.length,
    }[sort.value];
    const out = [];
    for (const group of folders.values()) {
      const seen = group.rows.filter(shown).sort(by);
      if (!seen.length) continue;
      if (grouped) out.push(group.el);
      // A search looks inside folders that are closed: finding something
      // and then hiding it would be no answer.
      const open = !grouped || group.open || search.value.trim() !== "";
      group.toggle.textContent = `${open ? "\u25be" : "\u25b8"} ${group.name}`;
      group.toggle.setAttribute("aria-expanded", String(open));
      if (open) out.push(...seen.map((row) => row.el));
    }
    list.replaceChildren(...(out.length ? out : [empty("No file goes by that name.")]));
    paint();
  };

  /** Ticked, empty, or in between. */
  const paintTick = (tick, some) => {
    const on = some.filter((row) => chosen.has(row.file.index)).length;
    tick.checked = some.length > 0 && on === some.length;
    tick.indeterminate = on > 0 && on < some.length;
  };

  const paint = () => {
    const picked = files.filter((file) => chosen.has(file.index));
    const size = picked.reduce((sum, file) => sum + file.length, 0);
    $("pick-total").textContent = `${picked.length} of ${files.length} — ${bytes(size)}`;
    paintTick(every, rows.filter(shown));
    for (const group of folders.values()) {
      paintTick(group.tick, group.rows.filter(shown));
      const total = group.rows.reduce((sum, row) => sum + row.file.length, 0);
      group.count.textContent = `${group.rows.length} files, ${bytes(total)}`;
    }
    // Nothing ticked is not a choice the engine accepts, so the button that
    // would send it says so by being unavailable rather than by refusing.
    ok.disabled = picked.length === 0;
    ok.textContent =
      picked.length === files.length ? "Fetch all of them" : `Fetch ${picked.length}`;
  };

  $("pick-message").textContent = `${job.filename} holds ${files.length} files.`;
  search.value = "";
  sort.value = "torrent";
  // Not worth the room for a handful.
  search.closest(".links-head").hidden = files.length < 8;
  showTimeLeft(job);
  arrangeRows();

  const overlay = $("pick-modal");
  const before = document.activeElement;
  const listeners = new AbortController();
  const close = () => {
    picking = null;
    listeners.abort();
    overlay.hidden = true;
    document.querySelector(".shell").inert = false;
    before?.focus?.({ preventScroll: true });
  };
  picking = { id: job.id, close };

  const on = (target, event, handler) =>
    target.addEventListener(event, handler, { signal: listeners.signal });
  on(every, "change", () => setAll(rows.filter(shown), every.checked));
  on(search, "input", arrangeRows);
  on(sort, "change", arrangeRows);
  on(ok, "click", () => {
    // Sorted and by the torrent's own index, which is what the engine
    // validates against -- padding keeps its number, so a count of the rows
    // shown here would name different files than the ones ticked.
    const answer = [...chosen].sort((a, b) => a - b);
    close();
    act("choose_torrent_files", { id: job.id, files: answer });
  });
  // Closing answers nothing, deliberately: the engine is holding the
  // download on this question and inventing an answer to tidy the screen up
  // is how somebody ends up with a hundred gigabytes they were about to
  // untick. The card keeps the way back in.
  on(cancel, "click", close);
  on(overlay, "keydown", (event) => {
    if (event.key === "Escape") close();
  });

  // Everything behind it is out of reach while it is up, for the keyboard
  // and a screen reader as much as for the mouse.
  document.querySelector(".shell").inert = true;
  overlay.hidden = false;
  ok.focus();
}

// ------------------------------------------------- amounts nobody listed

/**
 * What each amount dropdown was showing before the change in progress.
 *
 * Needed because choosing "Something else…" is a change the control makes
 * before the question is answered: if the answer never comes, the dropdown
 * has to be put back, and the only thing that knows where back is, is this.
 */
const amountWas = new Map();

/** What to ask, per dropdown, and what the answer tends to look like. */
const AMOUNT_ASKS = {
  "min-size": ["How big must a download be before this app takes it over?", "2M"],
  "speed-limit": ["How fast, at most, across every download at once?", "5M, or off"],
  "data-allowance": ["How much may be downloaded before everything waits?", "3G, or off"],
};

/**
 * Puts a value on a dropdown that does not offer it, and selects it.
 *
 * The label is written in bytes rather than through `rate`, so it does not
 * change its mind when somebody flips the display between MB/s and Mbps --
 * the fixed options beside it are plain text and would not have followed.
 */
function offerAmount(pick, value) {
  const wanted = String(value);
  if (![...pick.options].some((option) => option.value === wanted)) {
    const option = document.createElement("option");
    option.value = wanted;
    option.textContent = pick.id === "speed-limit" ? `${bytes(value)}/s` : bytes(value);
    // Above "Something else…", which stays last: it is the way to add
    // another answer, not one of the answers.
    pick.insertBefore(option, pick.lastElementChild);
  }
  pick.value = wanted;
  amountWas.set(pick.id, wanted);
}

/** The same for a dropdown of plain choices, set from somewhere else. */
function offerChoice(pick, wanted, say) {
  if (![...pick.options].some((option) => option.value === wanted)) {
    const option = document.createElement("option");
    option.value = wanted;
    option.textContent = say(wanted);
    pick.append(option);
  }
  pick.value = wanted;
}

/**
 * Handles a change on one of the amount dropdowns, custom entry included.
 *
 * The fixed lists cover the usual answers and stop there: the speed limit's
 * ends at 50 MB/s, which on a faster connection is a choice between no limit
 * and a severe one. What is typed is read by the engine's own parser rather
 * than by a second one written here, so `5M` means the same thing in this
 * box as it does to `--limit`.
 */
async function customAmount(id) {
  const pick = $(id);
  if (pick.value !== "custom") {
    amountWas.set(id, pick.value);
    saveSettings();
    return;
  }

  const [question, placeholder] = AMOUNT_ASKS[id];
  const typed = await askFor(question, { placeholder, confirm: "Use this" });
  let value = null;
  if (typed !== null) {
    try {
      value = await invoke("parse_amount", { text: typed });
    } catch (error) {
      toast(String(error), true);
    }
  }

  if (value === null) {
    // Cancelled, or not a number. Put it back rather than leaving the
    // control reading "Something else…" over a setting that never changed.
    pick.value = amountWas.get(id) ?? pick.options[0].value;
    return;
  }
  offerAmount(pick, value);
  saveSettings();
}

// --------------------------------------------- the add dialog's extra fields

/**
 * What the Advanced section is holding, in the shape the command takes.
 *
 * Empty means absent, not an empty string: a referer of `""` is a header
 * saying the link came from nowhere, which is not the same as not sending
 * one, and an empty password is refused by servers in a way that reads to
 * somebody as the wrong password.
 */
function advancedFields() {
  const some = (id) => $(id).value.trim() || null;
  return {
    referrer: some("adv-referrer"),
    cookies: some("adv-cookies"),
    username: some("adv-user"),
    // Not trimmed. Leading and trailing spaces are as much a part of a
    // password as any other character, and silently removing them produces
    // a refusal nobody can account for.
    password: $("adv-pass").value || null,
  };
}

/** Seconds from what somebody types for a time, or null if it is not one. */
function secondsFrom(text) {
  const parts = text.trim().split(":");
  if (parts.length > 3 || parts.some((part) => !/^\d{1,5}$/.test(part))) return null;
  return parts.reduce((sum, part) => sum * 60 + Number(part), 0);
}

/**
 * The address with the part of the video it is wanted for, as the engine
 * reads it. The same address when no part was asked for, and an error said to
 * the person when what they asked for is not one.
 */
function withPart(url) {
  const [from, to] = [$("part-from").value.trim(), $("part-to").value.trim()];
  if (!from && !to) return url;
  const start = from ? secondsFrom(from) : 0;
  const end = to ? secondsFrom(to) : null;
  if (start === null || (to && end === null)) {
    throw new Error("Write the times like 1:30, or 1:05:30 with hours.");
  }
  if (end !== null && end <= start) throw new Error("The part has to end after it begins.");
  if (!/^https?:\/\//i.test(url)) throw new Error("Only a video on a web page can be cut.");
  return `${url.replace(/#.*$/, "")}#divinepulse-part=${start}${end === null ? "" : `,${end}`}`;
}

/** Emptied with the address they belonged to, the tick included. */
function clearAdvanced() {
  $("part-from").value = "";
  $("part-to").value = "";
  $("part-wrap").open = false;
  for (const id of ["adv-referrer", "adv-cookies", "adv-user", "adv-pass"]) $(id).value = "";
  $("adv-remember").checked = false;
  $("advanced-wrap").open = false;
}

/**
 * Keeps a login in Windows' Credential Manager, for the whole site.
 *
 * Reported rather than thrown: the download has already started by the time
 * this runs, and failing the add because the vault was unavailable would
 * undo the thing that worked to report the thing that did not.
 */
async function keepLogin(url, advanced) {
  try {
    credentialRows = await invoke("save_credential", {
      scope: { kind: "site", url },
      username: advanced.username,
      password: advanced.password,
    });
    // So Settings is right if it is opened next, rather than right only
    // after the list happens to be read again.
    renderCredentials();
    toast(`Login saved for ${sourceLabel(url)}`);
  } catch (error) {
    toast(`The download started, but the login was not saved: ${error}`, true);
  }
}

// ---------------------------------------------------------------------------
// Wiring
// ---------------------------------------------------------------------------

$("add").addEventListener("submit", async (event) => {
  event.preventDefault();
  const field = $("url");
  // Without the quotes Explorer's "Copy as path" puts round a file's name.
  const url = field.value.trim().replace(/^"(.*)"$/, "$1");
  if (!url) return;
  // A list of videos with no one video in it to download: choosing from it
  // is the only thing the address can mean.
  if (isOnlyAPlaylist(url)) {
    $("grab").click();
    return;
  }
  const box = $("mirrors");
  const mirrors = box.value
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean);
  const advanced = advancedFields();
  try {
    const chosen = $("queue-pick").value;
    const queued = await invoke("add_download", {
      url: withPart(url),
      filename: null,
      mirrors,
      queue: chosen === "" ? null : Number(chosen),
      advanced,
    });
    // Only once the engine has taken the download, and only if asked: a
    // password saved for a site that turned out to refuse it is worse than
    // no password, because the next attempt uses it without asking.
    if ($("adv-remember").checked && advanced.username && advanced.password) {
      await keepLogin(url, advanced);
    }
    clearAdvanced();
    field.value = "";
    // The box is empty now, so the button for what was in it should go
    // with it rather than offering to look inside nothing.
    showPeekButton();
    // Cleared along with the address, since they belonged to it. Left
    // behind, they would silently attach to whatever was typed next.
    box.value = "";
    $("mirrors-wrap").open = false;
    // Said only when one address stood for several, since otherwise the
    // download appearing in the list below says it already.
    if (queued > 1) toast(`Queued ${queued} downloads`);
    refresh();
  } catch (error) {
    toast(String(error?.message ?? error), true);
  }
});

const tabs = [...document.querySelectorAll(".nav-item")];

function selectTab(tab, giveFocus = false) {
  for (const other of tabs) {
    const active = other === tab;
    other.classList.toggle("is-active", active);
    // The state a screen reader announces, not only the one shown in paint.
    other.setAttribute("aria-selected", String(active));
  }
  for (const name of ["active", "queues", "schedule", "history", "settings"]) {
    $(`panel-${name}`).hidden = name !== tab.dataset.tab;
  }
  if (tab.dataset.tab === "history") showHistory();
  // The counts move as downloads start and finish, so they are read when the
  // panel is opened rather than left at whatever they were last time.
  if (tab.dataset.tab === "queues") refreshQueues();
  // Read when the panel is opened rather than on the snapshot: rules change
  // rarely, and what is in force only changes on a boundary.
  if (tab.dataset.tab === "schedule") refreshSchedule();
  // A browser may have been installed or paired since this was last looked
  // at, and ffmpeg may have arrived on the PATH from somewhere else.
  if (tab.dataset.tab === "settings") {
    refreshBrowsers();
    refreshSidecars();
    refreshFollows();
    refreshCredentials();
  }
  if (giveFocus) tab.focus();
}

for (const tab of tabs) {
  tab.addEventListener("click", () => selectTab(tab));
  // Left/Right move the selection too, as the standard tab widget does —
  // Tab alone would still work, but an arrow key is the shortcut people who
  // use tabs every day already reach for.
  tab.addEventListener("keydown", (event) => {
    const index = tabs.indexOf(tab);
    // Up/Down now the list runs down the side; Left/Right still work, since
    // someone used to them should not have to find that out.
    const next = ["ArrowDown", "ArrowRight"].includes(event.key);
    const back = ["ArrowUp", "ArrowLeft"].includes(event.key);
    if (next) selectTab(tabs[(index + 1) % tabs.length], true);
    else if (back) selectTab(tabs[(index - 1 + tabs.length) % tabs.length], true);
  });
}

// --------------------------------------------------------------- the list

$("search").addEventListener("input", (event) => {
  listFilter = event.target.value.trim().toLowerCase();
  renderJobs(latest.jobs ?? []);
});

$("sort").value = listOrder;
$("sort").addEventListener("change", (event) => {
  setListOrder(event.target.value);
  renderJobs(latest.jobs ?? []);
});

// Pasting is the whole reason the field is there, and reaching for the
// keyboard to do it is a step this can simply take.
$("paste").addEventListener("click", async () => {
  try {
    const text = (await navigator.clipboard.readText()).trim();
    if (!text) return toast("Nothing on the clipboard", true);
    if (offerSeveral(text)) return;
    $("url").value = text;
    $("url").focus();
    showPeekButton();
  } catch (error) {
    toast(String(error), true);
  }
});

$("url").addEventListener("paste", (event) => {
  if (offerSeveral(event.clipboardData?.getData("text") ?? "")) event.preventDefault();
});

$("sidebar-folder").addEventListener("click", () => {
  selectTab($("tab-settings"));
  $("choose-folder").focus();
});

// Whether an address is a torrent, which changes a couple of words in the
// list. Deliberately a rough test: the engine makes the real decision, and
// the worst a wrong guess does here is label a row "connections" instead of
// "peers".
function isTorrent(url) {
  if (!url) return false;
  const address = url.trim();
  if (/^magnet:/i.test(address)) return true;
  return /\.torrent$/i.test(address.split(/[?#]/)[0]);
}

// ---------------------------------------------------------- dropped files

// A .torrent or a shortcut dropped on the window, rather than its address
// typed in. Only the window as a whole has to accept it; the dashed panel
// says where, but anywhere is as good.
const dropzone = $("dropzone");

for (const name of ["dragenter", "dragover"]) {
  window.addEventListener(name, (event) => {
    event.preventDefault();
    // One of its own files, on the way out. It has that one.
    if (carrying) {
      event.dataTransfer.dropEffect = "none";
      return;
    }
    dropzone.classList.add("is-over");
  });
}

for (const name of ["dragleave", "drop"]) {
  window.addEventListener(name, (event) => {
    event.preventDefault();
    if (name === "dragleave" && event.relatedTarget) return;
    dropzone.classList.remove("is-over");
  });
}

// Kept in step with `MAX_DROPPED_BYTES` in opened.rs. Checked here as well so
// that a dropped disc image is refused on the spot, rather than being read
// into memory and carried across the IPC boundary only to be turned away.
const MAX_DROPPED_BYTES = 10 * 1024 * 1024;

// A dropped file arrives as bytes and nothing else -- the webview will not say
// where it came from -- so the app writes it out and hands back a path, which
// is the same thing a double-clicked `.torrent` gives us.
async function startDroppedFiles(files) {
  for (const file of files) {
    try {
      if (file.size > MAX_DROPPED_BYTES) {
        throw new Error("that is too big to be a torrent");
      }
      const bytes = new Uint8Array(await file.arrayBuffer());
      const path = await invoke("stage_dropped_file", {
        name: file.name,
        bytes: Array.from(bytes),
      });
      await invoke("add_download", { url: path, filename: null });
    } catch (error) {
      // textContent all the way down: a file name is chosen by whoever made
      // the file.
      toast(`${file.name} could not be started: ${error}`, true);
    }
  }
  refresh();
}

window.addEventListener("drop", async (event) => {
  if (carrying) return;
  const files = [...(event.dataTransfer?.files ?? [])];
  if (files.length) {
    await startDroppedFiles(files);
    return;
  }
  const text = event.dataTransfer?.getData("text")?.trim();
  if (!text || offerSeveral(text)) return;
  try {
    await invoke("add_download", { url: text, filename: null });
    refresh();
  } catch (error) {
    toast(String(error), true);
  }
});

// Not in this list: #min-size and #speed-limit, which take a typed answer
// as well as a listed one and so have a listener of their own below.
for (const id of [
  "integration",
  "max-concurrent",
  "torrent-port",
  "torrent-forward-port",
  "use-every-line",
  "torrent-utp",
  "torrent-trackers",
  "seed-after",
  "seed-ratio",
  "seed-minutes",
  "seed-upload-limit",
  "sort-into-folders",
  "wake-for-schedule",
  "scan-downloads",
  "extract-zips",
  "web-port",
  "rpc-port",
  "hook-program",
  "hook-arguments",
  "start-with-windows",
  "auto-update",
  "resume-on-start",
  "post-action",
  "countdown",
  "video-quality",
  "video-subtitles",
  "data-allowance-hours",
  "watch-clipboard",
]) {
  // A fresh call, not the listener itself: addEventListener would pass the
  // Event as `overrides`, whose properties would then be spread into the
  // settings.
  $(id).addEventListener("change", () => saveSettings());
}

// Written out, one line each, rather than folded into the loop above: these
// two go through `customAmount`, and `tests/e2e/settings-wiring.mjs` reads
// this file as text to prove every control saves -- a registration it cannot
// see is a control it reports as never saving.
$("min-size").addEventListener("change", () => customAmount("min-size"));
$("speed-limit").addEventListener("change", () => customAmount("speed-limit"));
$("data-allowance").addEventListener("change", () => customAmount("data-allowance"));

// Not in the list above: choosing a mode that needs an address reveals a box
// that is still empty, and the engine rightly refuses an empty one. Saving on
// the spot would answer a half-finished action with an error, so the save
// waits until there is something to save. Both "manual" and "pac" are in that
// position -- one wants a proxy, the other a script, and neither has it yet.
const NEEDS_ADDRESS = ["manual", "pac"];

$("proxy-mode").addEventListener("change", () => {
  showProxyAddress();
  if (NEEDS_ADDRESS.includes($("proxy-mode").value) && !$("proxy-address").value.trim()) {
    $("proxy-address").focus();
    return;
  }
  saveSettings();
});

$("proxy-address").addEventListener("change", () => {
  if (!NEEDS_ADDRESS.includes($("proxy-mode").value) || !$("proxy-address").value.trim()) return;
  saveSettings();
});

$("choose-folder").addEventListener("click", async () => {
  const picked = await invoke("choose_folder", { start: downloadDir || null }).catch(() => null);
  // Cancelling is not an error, and changes nothing.
  if (picked) await saveSettings({ download_dir: picked });
});

$("reset-folder").addEventListener("click", () => saveSettings({ download_dir: "" }));

// ---------------------------------------------------------------------------
// Appearance
// ---------------------------------------------------------------------------

// Each control and the part of `look` it sets. These are this window's own
// and never reach the engine, so they are not in `saveSettings`: see look.js.
const LOOKS = {
  "look-theme": "theme",
  "look-accent": "accent",
  "look-density": "density",
  "look-speed": "speed",
  "look-sweep": "sweep",
};

function changeLook(change) {
  look = { ...look, ...change };
  window.appearance.save(look);
  lookChanged();
}

/** Redraws what the stylesheet cannot reach by itself. */
function lookChanged() {
  invoke("set_window_theme", { theme: look.theme }).catch(() => {
    // The title bar keeps the colour it had. The window is otherwise right.
  });
  showSpeed(speedAimed, { jump: true });
  drawGraph();
  renderJobs(latest.jobs ?? []);
}

for (const [id, part] of Object.entries(LOOKS)) {
  $(id).value = look[part];
  $(id).addEventListener("change", () => changeLook({ [part]: $(id).value }));
}
$("look-motion").checked = look.motion;
$("look-motion").addEventListener("change", () => changeLook({ motion: $("look-motion").checked }));
window.addEventListener("look", lookChanged);

// Mica is part of how the window itself is made, so it is the app that
// remembers it, and what is showing now is what it was when this one opened.
(async () => {
  const mica = await invoke("window_mica").catch(() => false);
  $("look-mica").checked = Boolean(mica);
  document.documentElement.dataset.mica = mica ? "on" : "off";
})();
$("look-mica").addEventListener("change", async () => {
  try {
    await invoke("set_window_mica", { on: $("look-mica").checked });
    toast("That takes effect the next time DivinePulse is started.");
  } catch (error) {
    toast(String(error), true);
  }
});

// ------------------------------------------------------------ the big number

/** The speed on screen, and the one it is on its way to. */
let speedShown = 0;
let speedAimed = 0;
let speedFrame = 0;

/**
 * Moves the headline speed to a new figure.
 *
 * Over most of the half second until the next one, so it runs rather than
 * jumps. What it ends on is always what the engine measured.
 */
function showSpeed(speed, { jump = false } = {}) {
  const from = speedShown;
  speedAimed = speed;
  cancelAnimationFrame(speedFrame);
  const write = (value) => {
    speedShown = value;
    $("speed-now").textContent = rate(value);
  };
  if (jump || !motion() || document.hidden || from === speed) return write(speed);

  const began = performance.now();
  const step = (time) => {
    const done = Math.min((time - began) / 400, 1);
    write(done === 1 ? speed : from + (speed - from) * (1 - (1 - done) ** 3));
    if (done < 1) speedFrame = requestAnimationFrame(step);
  };
  speedFrame = requestAnimationFrame(step);
}

// ------------------------------------------------------------- the help text

// One bubble for every setting's explanation, in place of the browser's own
// tooltip: that one is a single slow grey line however long the text, and it
// never appears at all for somebody using the keyboard.
const help = $("help");
let helpTimer = 0;
let helpFor = null;

function showHelp(row) {
  clearTimeout(helpTimer);
  helpFor = row;
  help.textContent = row.dataset.help;
  help.hidden = false;

  // Under the row, or above it where there is no room, and never off the
  // side of the window.
  const at = row.getBoundingClientRect();
  const { offsetWidth: width, offsetHeight: height } = help;
  const above = at.bottom + height + 14 > window.innerHeight && at.top > height + 14;
  help.classList.toggle("is-above", above);
  help.style.top = `${above ? at.top - height - 8 : at.bottom + 8}px`;
  help.style.left = `${Math.max(12, Math.min(at.left + 14, window.innerWidth - width - 12))}px`;
  row.querySelector("input, select, textarea, button")?.setAttribute("aria-describedby", "help");
}

function hideHelp() {
  clearTimeout(helpTimer);
  if (!helpFor) return;
  helpFor.querySelector('[aria-describedby="help"]')?.removeAttribute("aria-describedby");
  helpFor = null;
  help.hidden = true;
}

document.addEventListener("pointerover", (event) => {
  const row = event.target.closest?.("[data-help]");
  if (row === helpFor) return;
  hideHelp();
  // A moment first, so that crossing the panel does not set off every row.
  if (row) helpTimer = setTimeout(() => showHelp(row), 250);
});
document.addEventListener("focusin", (event) => {
  const row = event.target.closest?.("[data-help]");
  // Only from the keyboard: a click already has a mouse resting on the row.
  if (row && event.target.matches(":focus-visible")) showHelp(row);
  else hideHelp();
});
document.addEventListener("focusout", hideHelp);
document.addEventListener("pointerdown", hideHelp);
document.addEventListener("scroll", hideHelp, true);
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape") hideHelp();
});

// ---------------------------------------------------------------------------
// Confirmation
// ---------------------------------------------------------------------------

/**
 * Shows the shared confirmation modal; resolves to whether the person
 * confirmed. Skipped entirely once they have ticked "Remember my choice"
 * for this `rememberKey`, kept in localStorage since it is a preference
 * about this window, not a setting the engine needs to know.
 *
 * `confirm` names the action on the button that performs it. Someone who
 * reads nothing but the button they are about to press should still know
 * what it does, which a dialog with one fixed word on it cannot tell them.
 */
function confirmDialog(message, { confirm = "Confirm", rememberKey } = {}) {
  try {
    if (rememberKey && localStorage.getItem(rememberKey) === "1") return Promise.resolve(true);
  } catch {
    // A locked-down profile can refuse storage; falling through just means
    // asking every time instead of skipping a destructive action unseen.
  }

  return new Promise((resolve) => {
    const overlay = $("confirm-modal");
    const remember = $("confirm-remember");
    const cancelBtn = $("confirm-cancel");
    const okBtn = $("confirm-ok");

    $("confirm-message").textContent = message;
    okBtn.textContent = confirm;
    remember.checked = false;
    // Only when there is somewhere to keep the answer. The box was shown
    // either way, so ticking it on a one-off question silently did nothing.
    $("confirm-remember-row").hidden = !rememberKey;
    overlay.hidden = false;
    // Off whatever was pressed to get here, which Enter would press again,
    // and onto the answer that changes nothing.
    cancelBtn.focus();

    const finish = (confirmed) => {
      overlay.hidden = true;
      cancelBtn.removeEventListener("click", onCancel);
      okBtn.removeEventListener("click", onOk);
      document.removeEventListener("keydown", onKey, true);
      if (confirmed && rememberKey && remember.checked) {
        try {
          localStorage.setItem(rememberKey, "1");
        } catch {
          // Nothing to do about it; it only means asking again next time.
        }
      }
      resolve(confirmed);
    };
    const onCancel = () => finish(false);
    const onOk = () => finish(true);
    const onKey = (event) => {
      if (event.key !== "Escape") return;
      // This, and not what is behind it as well.
      event.stopPropagation();
      onCancel();
    };
    document.addEventListener("keydown", onKey, true);
    cancelBtn.addEventListener("click", onCancel);
    okBtn.addEventListener("click", onOk);
  });
}

/**
 * Asks for a value and resolves to it, or to null if it was not given.
 *
 * The window's own dialog rather than the browser's prompt box, which
 * cannot be styled, cannot say what shape the answer should take, and is
 * a poor place to paste sixty-four characters into.
 */
function askFor(message, { placeholder = "", value = "", confirm = "OK", extra = null, upTo = 0 } = {}) {
  return new Promise((resolve) => {
    const overlay = $("ask-modal");
    const field = $("ask-input");
    const okBtn = $("ask-ok");
    const cancelBtn = $("ask-cancel");
    const extraRow = $("ask-extra-row");
    const extraField = $("ask-extra");

    $("ask-message").textContent = message;
    field.placeholder = placeholder;
    field.value = value;
    okBtn.textContent = confirm;

    // A second field only when one was asked for, and always emptied:
    // this dialog is reused, and a cookie left over from the last time
    // would be sent with the next address without anybody typing it.
    extraRow.hidden = !extra;
    extraField.value = "";
    if (extra) {
      $("ask-extra-label").textContent = extra.label;
      extraField.placeholder = extra.placeholder ?? "";
    }

    overlay.hidden = false;
    field.focus();
    field.select();
    if (upTo > 0) field.setSelectionRange(0, upTo);

    const finish = (answer) => {
      overlay.hidden = true;
      okBtn.removeEventListener("click", onOk);
      cancelBtn.removeEventListener("click", onCancel);
      field.removeEventListener("keydown", onKey);
      resolve(answer);
    };
    // With a second field the answer is a pair, so a caller that asked for
    // one cannot mistake it for the plain string the others get.
    const onOk = () => {
      const main = field.value.trim();
      if (!main) return finish(null);
      finish(extra ? { value: main, extra: extraField.value.trim() || null } : main);
    };
    const onCancel = () => finish(null);
    // Enter and Escape, because a dialog with one field is a dialog
    // nobody should have to reach for the mouse to finish.
    const onKey = (event) => {
      if (event.key === "Enter") onOk();
      else if (event.key === "Escape") onCancel();
    };

    okBtn.addEventListener("click", onOk);
    cancelBtn.addEventListener("click", onCancel);
    field.addEventListener("keydown", onKey);
  });
}

/** Just the host of an address, which is the part worth reading aloud. */
function sourceLabel(url) {
  try {
    return new URL(url).hostname;
  } catch {
    return url;
  }
}

/**
 * Checks a finished file against a hash published where the link was.
 *
 * Worth saying plainly either way: a match is the only evidence there is
 * that the bytes are the publisher's and not a mirror's older build, and
 * a mismatch is worth more than a red toast -- so it reports what the
 * file actually hashes to.
 *
 * The hash is looked for before it is asked for. Being made to go and find
 * the figure by hand is the whole reason this check normally goes unused,
 * and it is usually published a few metres from the link. Where it was found
 * is always said, because a hash is worth exactly what its source is worth
 * and a figure compared against silently could have come from anywhere.
 */
async function verifyDownload(job) {
  const path = `${job.output_dir}\\${job.filename}`;

  toast("Looking for a published hash…");
  let found = null;
  try {
    found = await invoke("published_hash", {
      url: job.url,
      filename: job.filename,
      referrer: job.referrer ?? null,
    });
  } catch {
    // A lookup that fell over is not a reason to refuse the check; the
    // paste path below does not need it.
  }

  const expected =
    found?.hash ??
    (await askFor(`Paste the hash published for ${job.filename}:`, {
      placeholder: "SHA-256, SHA-512, SHA-1 or MD5",
      confirm: "Check it",
    }));
  if (!expected) return;

  const where = found ? sourceLabel(found.source) : null;
  toast(where ? `Found one at ${where}. Checking…` : "Checking…");
  try {
    const verdict = await invoke("verify_file", { path, expected });
    const algorithm = verdict.algorithm.toUpperCase();
    if (verdict.matched) {
      toast(where ? `Matches the ${algorithm} published at ${where}.` : `Matches the published ${algorithm}.`);
    } else {
      toast(`Does not match. This file is ${verdict.actual}`, true);
    }
  } catch (error) {
    toast(String(error), true);
  }
}

/**
 * The banner for a post-download action counting down.
 *
 * The engine has always armed these and always counted them down; what it
 * had no way of saying was *that it was doing so*. The countdown went to
 * the process's stderr, which for a windowed app is nowhere, and
 * `cancel_post_action` sat registered and unreachable. So a person who
 * ticked "shut down when downloads finish" got a silent countdown to their
 * machine turning off and nothing to press.
 *
 * Re-rendered from each snapshot rather than counted down in here: the
 * engine owns the clock, and a timer of our own would drift against it and
 * show a number that disagrees with what actually happens.
 */
/**
 * Says which port torrents are listening on, and whether that is known to
 * work.
 *
 * Two answers, kept apart. The first is a fact about this PC: the port that
 * was opened, which is not always the one asked for. The second depends on
 * the router, which nothing here can ask, so it is only ever said once a
 * peer from outside has actually dialled in. Its absence is not bad news --
 * a quiet torrent gives nobody a reason to call.
 *
 * Nothing listening is only worth colouring once there is a torrent, because
 * the engine deliberately does not start until the first one.
 */
function renderListening(snapshot) {
  const where = $("torrent-listening");
  const port = snapshot.torrent_port ?? null;
  if (port) {
    const asked = snapshot.settings?.torrent_port;
    const said = [`port ${port}`];
    if (asked && asked !== port) said.push(`${asked} was already in use`);
    if (snapshot.torrent_reached) said.push("peers are getting through");
    where.textContent = said.join(" \u2014 ");
    where.classList.remove("is-bad");
    return;
  }

  const torrenting = (snapshot.jobs ?? []).some(
    (job) => job.state === "running" && job.torrent?.file_count,
  );
  where.textContent = torrenting ? "nothing is listening" : "not started yet";
  where.classList.toggle("is-bad", torrenting);
}

function renderArmed(armed) {
  const banner = $("armed");
  if (!armed) {
    banner.hidden = true;
    return;
  }

  const left = Number(armed.seconds_left ?? 0);
  const when = left === 1 ? "1 second" : `${left} seconds`;
  // `action` arrives as a verb phrase -- "shut this computer down", "close
  // DivinePulse" -- so it reads as the predicate and must not be given a
  // subject of its own. Same wording the engine already used on stderr,
  // which is where this message used to go and die.
  $("armed-text").textContent = `All downloads have finished. Will ${armed.action} in ${when}.`;
  banner.hidden = false;
}

$("armed-cancel").addEventListener("click", async () => {
  try {
    await invoke("cancel_post_action");
    $("armed").hidden = true;
    toast("Left alone. Nothing will happen when downloads finish this time.");
  } catch (error) {
    // Most likely the countdown ran out while the button was being
    // pressed, in which case saying so is better than a banner that
    // quietly stays put.
    toast(String(error), true);
  }
});

for (const chip of document.querySelectorAll(".filter-chip")) {
  chip.addEventListener("click", () => {
    historyOutcome = chip.dataset.outcome;
    for (const other of document.querySelectorAll(".filter-chip")) {
      other.setAttribute("aria-pressed", String(other === chip));
    }
    renderHistory();
  });
}

$("history-search").addEventListener("input", (event) => {
  historyQuery = event.target.value.trim().toLowerCase();
  renderHistory();
});

// One menu open at a time, and anything else closes it.
document.addEventListener("click", closeMenu);
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape") closeMenu();
});

$("clear-history").addEventListener("click", async () => {
  const sure = await confirmDialog(
    "Clear the whole history? Finished downloads will no longer show in this list — the files on disk are untouched.",
    { confirm: "Clear all", rememberKey: "skip-clear-all-history-confirm" },
  );
  if (!sure) return;
  await act("clear_history");
  showHistory();
});

$("clear-incomplete").addEventListener("click", async () => {
  const sure = await confirmDialog(
    "Clear incomplete downloads from history? The files on disk are untouched.",
    { confirm: "Clear incomplete", rememberKey: "skip-clear-incomplete-history-confirm" },
  );
  if (!sure) return;
  await act("clear_incomplete_history");
  showHistory();
});

// The engine pushes; the window does not poll. A pull loop would keep the
// renderer busy with nothing to do and put the update rate in the hands of a
// JavaScript timer rather than the side that knows when something changed.
// The other side already skips unchanged snapshots; this guard catches the
// ones it sends anyway (its heartbeat), so stillness never costs a rebuild.
let lastSnapshotText = "";
listen("snapshot", (event) => {
  const text = JSON.stringify(event.payload);
  if (text === lastSnapshotText) return;
  lastSnapshotText = text;
  render(event.payload);
});
window.addEventListener("resize", drawGraph);
$("graph").addEventListener("mousemove", showGraphTip);
$("graph").addEventListener("mouseleave", hideGraphTip);

// The graph is a timeline, so it advances on the clock rather than on
// snapshots -- which stop arriving while nothing changes. Pushing a sample
// is a few array writes; the repaint stops once the line has gone flat, so
// an idle window pays nothing for the canvas either.
let graphWasFlat = false;
setInterval(() => {
  const total = (latest.jobs ?? [])
    .filter((job) => job.state === "running")
    .reduce((sum, job) => sum + (job.bytes_per_sec ?? 0), 0);
  history.push(total);
  while (history.length > SAMPLES) history.shift();
  const flat = history.every((sample) => sample === 0);
  if (flat && graphWasFlat) return;
  graphWasFlat = flat;
  drawGraph();
}, 500);

// ---------------------------------------------------------------------------
// Browser integration
// ---------------------------------------------------------------------------

// Where the bundled extension lives, or null when it cannot be found. Resolved
// by the app from where it is running, never a fixed path.
let extensionSetup = null;
let browserRows = [];
// Rows whose Manage panel is open, by key, so a rebuild does not close them.
const openPanels = new Set();

async function refreshBrowsers() {
  try {
    browserRows = await invoke("browsers");
  } catch (error) {
    browserRows = [];
    toast(String(error), true);
  }
  renderBrowsers();
}

/**
 * Saves a password for a stopped download's site, then starts it again.
 *
 * The site is filled in from the job, because the person is looking at the
 * download rather than at a list of sites and should not have to copy an
 * address between the two. The resume is part of the same action for the
 * same reason: having just supplied what was missing, being left with a
 * still-failed download and a second button to find would be absurd.
 *
 * Which command starts it depends on where it was pressed. A card and a
 * History row are both called `job` here and both have an `id`, but one is
 * the engine's number for a live download and the other is a row in the
 * database: given the wrong one, the engine starts some other download.
 */
async function signInFor(job, { command }) {
  // The site, not the address. One password covers the whole site, which is
  // what the engine stores and what the list will show, so naming the exact
  // URL here would promise something narrower than what is saved.
  let site = job.url;
  try {
    site = new URL(job.url).origin;
  } catch {
    // An address this cannot parse is one the engine will refuse anyway,
    // and showing it whole is better than showing nothing.
  }
  const answer = await askForCredential({
    scope: { kind: "site", url: job.url },
    username: "",
    label: site,
    // Nothing is being replaced: this is the first password for this site,
    // reached from a download that has just been refused one.
    replacing: false,
  });
  if (!answer) return;
  try {
    credentialRows = await invoke("save_credential", answer);
  } catch (error) {
    toast(String(error), true);
    return;
  }
  renderCredentials();
  // The bytes and the journal are still on disk, so this carries on rather
  // than starting over.
  try {
    await invoke(command, { id: job.id });
    toast(`Signed in and picked ${job.filename} up again`);
  } catch (error) {
    // The password was still saved, which is worth saying: the next
    // attempt will use it even though this one could not start.
    toast(`Password saved, but it could not be started again: ${error}`, true);
  }
  await refresh();
  if (command === "resume_from_history") await showHistory();
}

// --------------------------------------------------------------- schedule

// Monday first, matching the bitmask the engine uses: bit 0 is Monday,
// because a rule somebody writes is nearly always about a working week.
const DAY_NAMES = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

let scheduleRules = [];
let scheduleNow = null;

async function refreshSchedule() {
  try {
    const reply = await invoke("bandwidth_rules");
    scheduleRules = reply.rules ?? [];
    scheduleNow = reply.now ?? null;
  } catch (error) {
    scheduleRules = [];
    scheduleNow = null;
    toast(String(error), true);
  }
  renderSchedule();
}

/** Minutes past midnight as somebody would read them back. */
function timeOfDay(minute) {
  return `${String(Math.floor(minute / 60)).padStart(2, "0")}:${String(minute % 60).padStart(2, "0")}`;
}

/** The days a mask names, shortened where they run together. */
function daysOf(mask) {
  const on = DAY_NAMES.filter((_, index) => mask & (1 << index));
  if (on.length === 7) return "Every day";
  if (mask === 0b0001_1111) return "Weekdays";
  if (mask === 0b0110_0000) return "Weekends";
  return on.join(", ");
}

function renderSchedule() {
  const now = $("schedule-now");
  now.classList.toggle("is-stopped", Boolean(scheduleNow?.stopped));
  now.replaceChildren();

  if (scheduleNow) {
    const headline = document.createElement("div");
    headline.textContent = scheduleNow.stopped
      ? "Downloads are being held back right now."
      : scheduleNow.bytes_per_sec
        ? `Downloads are limited to ${bytes(scheduleNow.bytes_per_sec)}/s right now.`
        : "Downloads are running at full speed right now.";

    const why = document.createElement("small");
    const parts = [
      scheduleNow.from_a_rule ? "Decided by a rule below." : "No rule applies, so Settings decides.",
    ];
    // Only when something is actually scheduled: with no rules at all this
    // would be a promise that nothing is going to happen.
    if (scheduleNow.changes_in != null) {
      parts.push(`Changes in ${describeMinutes(scheduleNow.changes_in)}.`);
    }
    why.textContent = parts.join(" ");

    now.append(headline, why);
  }

  // Windows has the last word on this, so where it says no, so does this. It
  // also leaves the screen off when a timer does the waking, which looks just
  // like a PC that never woke.
  const [plugged, battery] = scheduleNow?.wake_allowed ?? [true, true];
  $("wake-note").textContent = !plugged && !battery
    ? "Windows is set not to allow this. Turn on “Allow wake timers” in its power options."
    : !battery
      ? "Only while it is plugged in, and only from sleep: Windows does not allow it on battery. The screen stays dark."
      : !plugged
        ? "Windows is set to allow this only on battery. “Allow wake timers” is in its power options."
        : "Only from sleep. The screen stays dark, and a PC that is shut down stays off.";

  const list = $("schedule-list");
  list.replaceChildren(
    ...(scheduleRules.length
      ? scheduleRules.map(ruleRow)
      : [empty("Nothing scheduled. Downloads use the speed limit in Settings.")]),
  );
}

/** A gap in minutes, said the way a person would say it. */
function describeMinutes(minutes) {
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return minutes % 60 ? `${hours} h ${minutes % 60} min` : `${hours} h`;
  const days = Math.floor(hours / 24);
  return days === 1 ? "a day" : `${days} days`;
}

function ruleRow(rule) {
  const wrap = document.createElement("div");
  wrap.className = "browser";

  const line = document.createElement("div");
  line.className = "browser-row";

  const dot = document.createElement("span");
  dot.className = rule.stop ? "dot" : "dot good";
  dot.setAttribute("aria-hidden", "true");

  const when = document.createElement("span");
  when.className = "browser-name";
  // An end before a start runs past midnight, which the engine reads the
  // same way; saying so here saves somebody wondering if it is a typo.
  const overnight = rule.end_minute < rule.start_minute ? " (overnight)" : "";
  when.textContent = `${daysOf(rule.days)}  ${timeOfDay(rule.start_minute)}–${timeOfDay(rule.end_minute)}${overnight}`;

  const what = document.createElement("span");
  what.className = "browser-status";
  what.textContent = rule.stop
    ? "do not download"
    : rule.bytes_per_sec
      ? `${bytes(rule.bytes_per_sec)}/s`
      : "full speed";

  const spacer = document.createElement("span");
  spacer.className = "spacer";
  line.append(dot, when, what, spacer);

  const edit = document.createElement("button");
  edit.className = "ghost";
  edit.textContent = "Edit";
  edit.onclick = () => editRule(rule);
  line.append(edit);

  const remove = document.createElement("button");
  remove.className = "ghost";
  remove.textContent = "Remove";
  remove.onclick = () => removeRule(rule);
  line.append(remove);

  wrap.append(line);
  return wrap;
}

/** The editor. Resolves to null when cancelled. */
function askForRule(existing) {
  return new Promise((resolve) => {
    const overlay = $("rule-modal");
    const start = $("rule-start");
    const end = $("rule-end");
    const action = $("rule-action");
    const speed = $("rule-speed");
    const okBtn = $("rule-ok");
    const cancelBtn = $("rule-cancel");

    // Rebuilt each time rather than wired once, so the ticked days are
    // whatever this rule has rather than whatever the last one left.
    const days = $("rule-days");
    days.replaceChildren();
    const boxes = DAY_NAMES.map((name, index) => {
      const label = document.createElement("label");
      const box = document.createElement("input");
      box.type = "checkbox";
      box.checked = Boolean((existing?.days ?? 0b0001_1111) & (1 << index));
      label.classList.toggle("is-on", box.checked);
      box.addEventListener("change", () => label.classList.toggle("is-on", box.checked));
      label.append(box, document.createTextNode(name));
      days.append(label);
      return box;
    });

    start.value = timeOfDay(existing?.start_minute ?? 9 * 60);
    end.value = timeOfDay(Math.min(existing?.end_minute ?? 17 * 60, 23 * 60 + 59));
    action.value = existing ? (existing.stop ? "stop" : existing.bytes_per_sec ? "limit" : "open") : "limit";
    if (existing?.bytes_per_sec) speed.value = String(existing.bytes_per_sec);
    $("rule-message").textContent = existing ? "Edit this rule" : "Add a rule";

    const showAction = () => {
      $("rule-speed-row").hidden = action.value !== "limit";
      const from = minutesOf(start.value);
      const to = minutesOf(end.value);
      $("rule-overnight").hidden = !(from != null && to != null && to < from);
    };
    showAction();
    action.addEventListener("change", showAction);
    start.addEventListener("change", showAction);
    end.addEventListener("change", showAction);

    overlay.hidden = false;

    const finish = (answer) => {
      overlay.hidden = true;
      action.removeEventListener("change", showAction);
      start.removeEventListener("change", showAction);
      end.removeEventListener("change", showAction);
      okBtn.removeEventListener("click", onOk);
      cancelBtn.removeEventListener("click", onCancel);
      overlay.removeEventListener("keydown", onKey);
      resolve(answer);
    };
    const onOk = () => {
      const mask = boxes.reduce((into, box, index) => into | (box.checked << index), 0);
      // Camel case, because that is what Tauri expects a command's
      // arguments to be called however they are spelled in Rust. The rules
      // coming back the other way are plain serde and stay snake case,
      // which is why only this one direction is converted.
      finish({
        id: existing?.id ?? null,
        days: mask,
        startMinute: minutesOf(start.value) ?? 0,
        endMinute: minutesOf(end.value) ?? 0,
        bytesPerSec: action.value === "limit" ? Number(speed.value) : 0,
        stop: action.value === "stop",
      });
    };
    const onCancel = () => finish(null);
    const onKey = (event) => {
      if (event.key === "Enter") onOk();
      else if (event.key === "Escape") onCancel();
    };

    okBtn.addEventListener("click", onOk);
    cancelBtn.addEventListener("click", onCancel);
    overlay.addEventListener("keydown", onKey);
  });
}

/** "09:30" as minutes past midnight, or null when it is not a time. */
function minutesOf(value) {
  const match = /^(\d{1,2}):(\d{2})$/.exec(value ?? "");
  if (!match) return null;
  return Number(match[1]) * 60 + Number(match[2]);
}

async function editRule(existing) {
  const answer = await askForRule(existing);
  if (!answer) return;
  try {
    const reply = await invoke("set_bandwidth_rule", answer);
    scheduleRules = reply.rules ?? [];
    scheduleNow = reply.now ?? null;
  } catch (error) {
    toast(String(error), true);
  }
  renderSchedule();
}

async function removeRule(rule) {
  const sure = await confirmDialog(
    `Remove the rule for ${daysOf(rule.days)}, ${timeOfDay(rule.start_minute)}–${timeOfDay(rule.end_minute)}?`,
    { confirm: "Remove it" },
  );
  if (!sure) return;
  try {
    const reply = await invoke("forget_bandwidth_rule", { id: rule.id });
    scheduleRules = reply.rules ?? [];
    scheduleNow = reply.now ?? null;
  } catch (error) {
    toast(String(error), true);
  }
  renderSchedule();
}

$("add-rule").addEventListener("click", () => editRule(null));

// -------------------------------------------------------- saved passwords

// What the engine says is saved. Never contains a password: the reply type
// has no field for one.
let credentialRows = [];

async function refreshCredentials() {
  try {
    credentialRows = await invoke("credentials");
  } catch (error) {
    credentialRows = [];
    toast(String(error), true);
  }
  renderCredentials();
}

function renderCredentials() {
  const list = $("password-list");
  list.replaceChildren(
    ...(credentialRows.length
      ? credentialRows.map(credentialRow)
      : [empty("No passwords saved. Sites and proxies that ask for one can be added here.")]),
  );
}

function credentialRow(entry) {
  const wrap = document.createElement("div");
  wrap.className = "browser";

  const line = document.createElement("div");
  line.className = "browser-row";

  const dot = document.createElement("span");
  dot.className = "dot good";
  dot.setAttribute("aria-hidden", "true");

  const name = document.createElement("span");
  name.className = "browser-name";
  name.textContent = entry.username;

  const where = document.createElement("span");
  where.className = "browser-status";
  where.textContent = entry.label;

  const spacer = document.createElement("span");
  spacer.className = "spacer";
  line.append(dot, name, where, spacer);

  const replace = document.createElement("button");
  replace.className = "ghost";
  replace.textContent = "Replace";
  replace.title = `Save a different password for ${entry.label}`;
  // Pre-filled with where and who, but never with the password: this window
  // has never been told it and asking the engine for it would be the one
  // thing this whole design is arranged to avoid.
  replace.onclick = () => addCredential(entry);
  line.append(replace);

  const forget = document.createElement("button");
  forget.className = "ghost";
  forget.textContent = "Forget";
  forget.onclick = () => forgetCredential(entry);
  line.append(forget);

  wrap.append(line);
  return wrap;
}

async function forgetCredential(entry) {
  const sure = await confirmDialog(
    `Forget the password for ${entry.label}? It is removed from Windows' Credential Manager.`,
    { confirm: "Forget it" },
  );
  if (!sure) return;
  try {
    // The reply is the fresh list, for the same reason the sidecar fetch
    // works that way: one line of it changed and nothing else did.
    credentialRows = await invoke("forget_credential", { scope: entry.scope });
    toast(`Forgot the password for ${entry.label}`);
  } catch (error) {
    toast(String(error), true);
  }
  renderCredentials();
}

/** The three-field dialog. Resolves to null when cancelled. */
function askForCredential(existing) {
  return new Promise((resolve) => {
    const overlay = $("credential-modal");
    const kind = $("credential-kind");
    const where = $("credential-where");
    const user = $("credential-user");
    const secret = $("credential-secret");
    const okBtn = $("credential-ok");
    const cancelBtn = $("credential-cancel");

    const scope = existing?.scope;
    kind.value = scope?.kind === "proxy" ? "proxy" : "site";
    where.value = scope ? (scope.url ?? scope.address ?? "") : "";
    user.value = existing?.username ?? "";
    // Always empty, on a replace as much as on a new one. There is nothing
    // to prefill it with, and a dialog that looked prefilled would be
    // claiming to show a password it does not have.
    secret.value = "";
    $("credential-message").textContent =
      existing?.replacing === false
        ? `Sign in to ${existing.label}`
        : existing
          ? `Replace the password for ${existing.label}`
          : "Save a password";

    const placeholder = () =>
      (where.placeholder =
        kind.value === "proxy" ? "http://127.0.0.1:3128" : "https://example.com");
    placeholder();
    kind.addEventListener("change", placeholder);

    overlay.hidden = false;
    (existing ? secret : where).focus();

    const finish = (answer) => {
      overlay.hidden = true;
      // Cleared on the way out, not left sitting in a detached input where
      // a later `hidden = false` would show it again.
      secret.value = "";
      kind.removeEventListener("change", placeholder);
      okBtn.removeEventListener("click", onOk);
      cancelBtn.removeEventListener("click", onCancel);
      overlay.removeEventListener("keydown", onKey);
      resolve(answer);
    };
    const onOk = () =>
      finish({
        scope:
          kind.value === "proxy"
            ? { kind: "proxy", address: where.value.trim() }
            : { kind: "site", url: where.value.trim() },
        username: user.value.trim(),
        password: secret.value,
      });
    const onCancel = () => finish(null);
    const onKey = (event) => {
      if (event.key === "Enter") onOk();
      else if (event.key === "Escape") onCancel();
    };

    okBtn.addEventListener("click", onOk);
    cancelBtn.addEventListener("click", onCancel);
    overlay.addEventListener("keydown", onKey);
  });
}

async function addCredential(existing) {
  const answer = await askForCredential(existing);
  if (!answer) return;
  try {
    credentialRows = await invoke("save_credential", answer);
    toast("Saved in Windows' Credential Manager");
  } catch (error) {
    toast(String(error), true);
  }
  renderCredentials();
}

$("add-password").addEventListener("click", () => addCredential(null));

// ------------------------------------------------------------ video tools

// The external programs the engine can run, as it last described them.
let sidecarRows = [];
// Names currently being fetched, so the button stays busy and a second
// click cannot start the same hundred-megabyte download twice.
const fetching = new Set();

// ---------------------------------------------------------- followed lists

let lookAgain;

async function refreshFollows(command = "follows", args = {}) {
  try {
    const follows = await invoke(command, args);
    renderFollows(follows);
    // Nothing announces the end of a look. A feed takes a moment, a long
    // channel most of a minute, and it said "now" until Settings was opened
    // again.
    clearTimeout(lookAgain);
    if (follows.some((follow) => follow.looked == null) && !$("follows-list").closest("[hidden]")) {
      lookAgain = setTimeout(refreshFollows, 2000);
    }
    return true;
  } catch (error) {
    toast(String(error), true);
    return false;
  }
}

function renderFollows(follows) {
  $("follows-check").hidden = follows.length === 0;
  $("follows-list").replaceChildren(
    ...(follows.length
      ? follows.map(followRow)
      : [empty("None yet. Paste a playlist, a channel or an RSS feed, press the button beside it, then Follow.")]),
  );
}

function followRow(follow) {
  const wrap = document.createElement("div");
  wrap.className = "browser";
  const line = document.createElement("div");
  line.className = "browser-row";

  const dot = document.createElement("span");
  dot.className = follow.looked != null && !follow.error ? "dot good" : "dot";
  dot.setAttribute("aria-hidden", "true");
  const name = document.createElement("span");
  name.className = "browser-name";
  name.textContent = follow.title;
  name.title = follow.url;
  const spacer = document.createElement("span");
  spacer.className = "spacer";
  const stop = document.createElement("button");
  stop.className = "ghost";
  stop.textContent = "Stop following";
  stop.setAttribute("aria-label", `Stop following ${follow.title}`);
  stop.onclick = () => refreshFollows("unfollow_list", { id: follow.id });
  line.append(dot, name, spacer, stop);

  const how = document.createElement("div");
  how.className = "browser-note";
  const looked =
    follow.looked == null
      ? "Being looked at now"
      : follow.looked < 60
        ? "Looked at just now"
        : `Looked at ${describeMinutes(Math.floor(follow.looked / 60))} ago`;
  const started = `${follow.started} new ${follow.feed ? "download" : "video"}${follow.started === 1 ? "" : "s"} so far`;
  const only = follow.words ? ` Only with: ${follow.words}.` : "";
  how.textContent = (follow.error ? `${looked}: ${follow.error}` : `${looked}, ${started}.`) + only;
  wrap.append(line, how);
  return wrap;
}

$("follows-check").addEventListener("click", async () => {
  if (await refreshFollows("check_follows")) {
    toast("Looking. What is new starts by itself.");
  }
});

async function refreshSidecars() {
  // Said before the round trip, not after. Answering this means asking
  // each tool what version it is, which is a process spawn apiece -- and
  // while that was in flight the card rendered as a heading with nothing
  // under it, which reads as a broken panel rather than a busy one.
  if (sidecarRows.length === 0) {
    $("tools-list").replaceChildren(empty("Checking what is installed…"));
  }
  try {
    sidecarRows = await invoke("sidecars");
  } catch (error) {
    sidecarRows = [];
    toast(String(error), true);
  }
  renderSidecars();
}

function renderSidecars() {
  const list = $("tools-list");
  list.replaceChildren(
    ...(sidecarRows.length
      ? sidecarRows.map(sidecarRow)
      : [empty("The engine did not say which tools it can use.")]),
  );
}

function sidecarRow(tool) {
  const wrap = document.createElement("div");
  wrap.className = "browser";

  const line = document.createElement("div");
  line.className = "browser-row";

  const dot = document.createElement("span");
  dot.className = tool.present && !tool.outdated ? "dot good" : "dot";
  dot.setAttribute("aria-hidden", "true");

  const name = document.createElement("span");
  name.className = "browser-name";
  name.textContent = tool.name;

  const status = document.createElement("span");
  status.className = `browser-status ${tool.present && !tool.outdated ? "connected" : "not_connected"}`;
  // What it is, not a yes or no: a present copy may be the user's own build
  // at a different version, and that is worth seeing rather than hiding
  // behind a tick.
  status.textContent = tool.present ? (tool.detail ?? "Installed") : "Not installed";

  const spacer = document.createElement("span");
  spacer.className = "spacer";
  line.append(dot, name, status, spacer);

  const busy = fetching.has(tool.name);
  // The one that goes out of date by itself, as sites change under it.
  const isYtDlp = tool.name === "yt-dlp";
  const button = document.createElement("button");
  // An outdated copy is not used at all, so replacing it is the thing to do
  // and not an afterthought.
  button.className = tool.present && !tool.outdated ? "ghost" : "";
  button.disabled = busy;
  button.textContent = busy
    ? "Fetching…"
    : tool.outdated
      ? `Update (${bytes(tool.bytes)})`
      : tool.present
        ? isYtDlp
          ? "Check for a newer one"
          : "Fetch again"
        : `Get it (${bytes(tool.bytes)})`;
  // The size is in the label rather than a tooltip, because it is the whole
  // of what somebody is agreeing to and a tooltip is not an agreement.
  button.title = isYtDlp
    ? "Get the newest yt-dlp from its publisher, checked against the publisher's signature"
    : tool.present
    ? `Download ${tool.name} ${tool.version} again and replace what is here`
    : `Download ${bytes(tool.bytes)} from the publisher, checked against the build DivinePulse pins`;
  button.onclick = () => getSidecar(tool);
  line.append(button);

  wrap.append(line);

  const why = document.createElement("div");
  why.className = "browser-note";
  // Both halves: what it is for, and where the copy in use came from. An
  // absent tool's `detail` is the refusal, which is the useful line there.
  why.textContent = tool.present && tool.path ? `For ${tool.why}. ${tool.path}` : `For ${tool.why}.`;
  wrap.append(why);

  return wrap;
}

async function getSidecar(tool) {
  if (fetching.has(tool.name)) return;

  const newest = tool.name === "yt-dlp";
  const sure = await confirmDialog(
    newest
      ? `Get the newest yt-dlp, about ${bytes(tool.bytes)}, for DivinePulse to use? ` +
          "It is fetched from its publisher and refused unless it carries the publisher's signature."
      : `Download ${tool.name} ${tool.version} — ${bytes(tool.bytes)} — and install it for DivinePulse to use? ` +
          "It is fetched from its publisher and refused unless it matches the build this app pins.",
    { confirm: "Download it" },
  );
  if (!sure) return;

  fetching.add(tool.name);
  renderSidecars();
  try {
    // The reply is the fresh list: a fetch changes exactly one line of it,
    // and asking again separately would show a list from another instant.
    sidecarRows = await invoke("fetch_sidecar", { name: tool.name });
    const now = sidecarRows.find((row) => row.name === tool.name);
    toast(
      newest && tool.present && now?.detail === tool.detail
        ? "You already have the newest yt-dlp"
        : `${tool.name} is installed`,
    );
  } catch (error) {
    toast(String(error), true);
  } finally {
    fetching.delete(tool.name);
    renderSidecars();
  }
}

const STATUS = {
  connected: "Connected",
  off: "Off",
  not_connected: "Not connected",
};

/** An On/Off switch. The word is part of the control, not a separate label. */
function toggleSwitch(checked, label, onChange) {
  const wrap = document.createElement("label");
  wrap.className = "toggle";
  wrap.title = label;

  const input = document.createElement("input");
  input.type = "checkbox";
  input.setAttribute("role", "switch");
  input.setAttribute("aria-label", label);
  input.checked = checked;

  const track = document.createElement("span");
  track.className = "track";
  const state = document.createElement("span");
  state.className = "state";
  state.textContent = checked ? "On" : "Off";

  input.addEventListener("change", () => {
    // The word follows the switch at once; the engine's answer arrives with
    // the next snapshot and corrects it if the change was refused.
    state.textContent = input.checked ? "On" : "Off";
    onChange(input.checked);
  });

  wrap.append(input, track, state);
  return wrap;
}

function folderFor(row) {
  if (!extensionSetup) return null;
  return row.family === "gecko" ? extensionSetup.firefoxManifest : extensionSetup.chromiumDir;
}

function browserRow(row) {
  const wrap = document.createElement("div");
  wrap.className = "browser";

  const line = document.createElement("div");
  line.className = "browser-row";

  const dot = document.createElement("span");
  dot.className = row.state === "connected" ? "dot good" : "dot";
  dot.setAttribute("aria-hidden", "true");

  const name = document.createElement("span");
  name.className = "browser-name";
  name.textContent = row.name;

  const status = document.createElement("span");
  status.className = `browser-status ${row.state}`;
  status.textContent = STATUS[row.state] ?? row.state;

  const spacer = document.createElement("span");
  spacer.className = "spacer";

  line.append(dot, name, status, spacer);

  const paired = row.client_ids.length > 0;
  if (paired) {
    line.append(
      toggleSwitch(row.state === "connected", `Take over downloads from ${row.name}`, (enabled) =>
        act("set_browser_enabled", { clientIds: row.client_ids, enabled }),
      ),
    );

    const manage = document.createElement("button");
    manage.className = "ghost";
    manage.textContent = "Manage";
    manage.setAttribute("aria-expanded", String(openPanels.has(row.key)));
    manage.onclick = () => {
      if (openPanels.has(row.key)) openPanels.delete(row.key);
      else openPanels.add(row.key);
      renderBrowsers();
    };
    line.append(manage);
  } else {
    const install = document.createElement("button");
    install.textContent = "Install";
    install.onclick = () => showInstructions(true);
    line.append(install);
  }

  // Taking it off the list. Always there, because a browser the user never
  // means to connect is exactly the one with nothing else on its row to click.
  const hide = document.createElement("button");
  hide.className = "icon quiet";
  hide.append("\u2715", document.createElement("span"));
  hide.lastChild.textContent = "Hide";
  hide.title = `Hide ${row.name} from this list`;
  hide.onclick = () => {
    saveSettings({ hidden_browsers: [...hiddenBrowsers, row.name] });
  };
  line.append(hide);

  wrap.append(line);

  if (paired && openPanels.has(row.key)) {
    const panel = document.createElement("div");
    panel.className = "browser-panel";

    const note = document.createElement("p");
    note.className = "note";
    note.textContent =
      row.state === "off"
        ? `${row.name} is paired but switched off, so its downloads stay with the browser. Switch it on above and it carries on without being approved again.`
        : `${row.name} is paired. Switch it off above and its downloads stay with the browser; it stays paired, so switching it back on needs no approval.`;
    panel.append(note);

    const folder = folderFor(row);
    if (folder) {
      const where = document.createElement("div");
      where.className = "row";
      const path = document.createElement("code");
      path.className = "path";
      path.textContent = folder;
      const open = document.createElement("button");
      open.className = "ghost";
      open.textContent = "Open folder";
      open.onclick = () => invoke("reveal", { path: folder }).catch((e) => toast(String(e), true));
      where.append(path, open);
      panel.append(where);
    }
    wrap.append(panel);
  }
  return wrap;
}

function renderBrowsers() {
  const list = $("browser-list");
  const visible = browserRows.filter((row) => !row.hidden);
  list.replaceChildren(
    ...(visible.length
      ? visible.map(browserRow)
      : [empty("No browsers to show. Use the instructions below to add one.")]),
  );

  // Hidden ones, each one click from coming back.
  const hidden = browserRows.filter((row) => row.hidden);
  const box = $("browser-hidden");
  box.hidden = hidden.length === 0;
  box.replaceChildren();
  if (hidden.length) {
    const label = document.createElement("span");
    label.className = "browser-hidden-label";
    label.textContent = "Hidden:";
    box.append(label);
    for (const row of hidden) {
      const chip = document.createElement("button");
      chip.className = "chip";
      chip.textContent = `${row.name} \u21BA`;
      chip.title = `Show ${row.name} in the list again`;
      chip.onclick = () => {
        saveSettings({
          hidden_browsers: hiddenBrowsers.filter(
            (name) => name.trim().toLowerCase() !== row.name.trim().toLowerCase(),
          ),
        });
      };
      box.append(chip);
    }
  }
}

function showInstructions(show) {
  const panel = $("instructions");
  const button = $("toggle-instructions");
  panel.hidden = !show;
  button.setAttribute("aria-expanded", String(show));
  button.textContent = show ? "Hide Installation Instructions" : "Show Installation Instructions";
  if (show) panel.scrollIntoView({ block: "nearest", behavior: "smooth" });
}

function renderInstructionPaths() {
  const box = $("instruction-paths");
  box.replaceChildren();
  if (!extensionSetup) {
    box.append(
      empty("The extension files were not found next to the app, so there is no folder to show."),
    );
    return;
  }
  const entries = [
    ["Chrome, Edge, Brave and other Chromium browsers", extensionSetup.chromiumDir],
    ["Firefox", extensionSetup.firefoxManifest],
  ];
  for (const [label, path] of entries) {
    if (!path) continue;
    const caption = document.createElement("div");
    caption.className = "path-caption";
    caption.textContent = label;
    const row = document.createElement("div");
    row.className = "row";
    const code = document.createElement("code");
    code.className = "path";
    code.textContent = path;
    const copy = document.createElement("button");
    copy.className = "ghost";
    copy.textContent = "Copy";
    // A browser's "Load unpacked" dialog opens to a folder picker, not a
    // file explorer the path can be pasted into from Explorer -- so the
    // path itself, ready to paste there, is more useful than opening it.
    copy.onclick = async () => {
      try {
        await navigator.clipboard.writeText(path);
        toast("Path copied");
      } catch (error) {
        toast(String(error), true);
      }
    };
    row.append(code, copy);
    box.append(caption, row);
  }
}

$("toggle-instructions").addEventListener("click", () =>
  showInstructions($("instructions").hidden),
);

// Files the shell opened with this app -- a double-clicked .torrent.
//
// Collected rather than just announced: a double-click can start the app from
// cold, so the file is known before there is a window to tell. The window asks
// when it loads, and again whenever the app says there are more.
async function collectOpenedFiles() {
  let files = [];
  try {
    files = await invoke("opened_files");
  } catch {
    return;
  }
  if (!files.length) return;

  // Started, not announced. This used to raise a notice saying BitTorrent
  // was not supported; now the only reason a double-clicked `.torrent` does
  // not simply begin is that something went wrong, and that is what the
  // notice is for.
  const box = $("notices");
  for (const path of files) {
    // A magnet link calls itself what it likes, or nothing at all.
    const name = /^magnet:/i.test(path)
      ? new URLSearchParams(path.slice(path.indexOf("?"))).get("dn") || "That magnet link"
      : path.split(/[\\/]/).pop();
    try {
      await invoke("add_download", { url: path, filename: null });
      continue;
    } catch (error) {
      const note = document.createElement("div");
      note.className = "notice";

      const text = document.createElement("p");
      const strong = document.createElement("strong");
      // textContent: a file name is chosen by whoever made the file.
      strong.textContent = name;
      text.append(strong, ` could not be started: ${error}`);

      const dismiss = document.createElement("button");
      dismiss.className = "ghost";
      dismiss.textContent = "Dismiss";
      dismiss.onclick = () => {
        note.remove();
        box.hidden = box.childElementCount === 0;
      };

      note.append(text, dismiss);
      box.append(note);
      box.hidden = false;
    }
  }
  refresh();
}

listen("opened-file", () => collectOpenedFiles());
collectOpenedFiles();

// Asked once: the folder is part of the installation and cannot move while the
// app is running.
(async () => {
  extensionSetup = await invoke("browser_setup").catch(() => null);
  renderInstructionPaths();
  // The rows offer an Open folder button only once this is known.
  renderBrowsers();
})();

// Asked once, like the browser-setup paths above: the version cannot change
// while this copy of the app is running. Left blank if the ask fails, which
// is better than a number that might be the wrong one.
(async () => {
  const version = await invoke("app_version").catch(() => null);
  if (version) {
    $("brand-version").textContent = version;
    $("update-status").textContent = `This is version ${version}`;
    sayIfUpdated(version);
  }
})();

// -------------------------------------------------- not a page in a browser

/** Whether somebody could be typing here, and so could want to paste. */
function isTypedIn(target) {
  const field = target.closest?.("input, textarea");
  return Boolean(field) && !["checkbox", "radio", "range", "button"].includes(field.type);
}

// The window is drawn by a browser, which offers its own menu on a right
// click: Back, Refresh, Save as, Print. None of them means anything here, and
// Refresh throws away whatever is half typed. A field keeps its menu, which
// is a different one: Cut, Copy and Paste.
document.addEventListener("contextmenu", (event) => {
  if (!isTypedIn(event.target)) event.preventDefault();
});

// The same things by their keys, which work whether or not there is a menu.
document.addEventListener("keydown", (event) => {
  const key = event.key.toLowerCase();
  const command = event.ctrlKey && !event.altKey && ["r", "s", "p"].includes(key);
  const back = event.altKey && !event.ctrlKey && ["arrowleft", "arrowright"].includes(key);
  if (key === "f5" || command || back) event.preventDefault();
});

refresh();
// Read at startup, not only when the panel is opened: the picker in the add
// form and the select on every job card both need the list before anybody
// visits the Queues tab.
refreshQueues();
