// Runs the window's own script over a download in every state, and fails if
// drawing any of them throws.
//
// This exists because a variable was tidied away from `fillCard` while a line
// further down still read it. A name that is not there is not a syntax error,
// so window-script.mjs was content; the guards that lift single functions out
// of app.js did not lift that one; and the window showed "engine unavailable"
// and an empty list whatever was downloading.
//
// So this loads the real file, against a page that says yes to everything. It
// proves nothing about how a row looks -- only that there is one.
//
//   node window-rows.mjs

import { copyFileSync, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const REPO = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");

let failures = 0;
function check(label, ok, detail = "") {
  console.log(`${ok ? "  ok  " : "  FAIL"}  ${label}${detail ? ` — ${detail}` : ""}`);
  if (!ok) failures += 1;
}

/** An element that has whatever it is asked for. */
function element(tag = "div") {
  const own = {
    tagName: tag.toUpperCase(),
    children: [],
    dataset: {},
    listeners: {},
    value: "",
    textContent: "",
    className: "",
    hidden: false,
    checked: false,
    disabled: false,
    isConnected: true,
    style: { setProperty() {}, removeProperty() {} },
    classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
    parentElement: null,
    append(...nodes) {
      own.children.push(...nodes);
    },
    replaceChildren(...nodes) {
      own.children = nodes;
    },
    insertBefore(node) {
      own.children.push(node);
    },
    addEventListener(kind, listener) {
      own.listeners[kind] = listener;
    },
    querySelector: () => element(),
    querySelectorAll: () => [],
    closest: () => element(),
    contains: () => false,
    getAttribute: () => null,
    getBoundingClientRect: () => ({ top: 0, left: 0, width: 0, height: 0, bottom: 0, right: 0 }),
    getContext: () => element("context"),
    cloneNode: () => element(tag),
    animate: () => ({ finished: Promise.resolve(), cancel() {}, addEventListener() {} }),
  };
  return new Proxy(own, {
    get(target, key) {
      if (key in target || typeof key === "symbol") return target[key];
      if (["childNodes", "options", "rows", "files"].includes(key)) return target.children;
      if (key === "firstChild" || key === "firstElementChild") return target.children[0] ?? null;
      if (key === "lastChild" || key === "lastElementChild") return target.children.at(-1) ?? null;
      if (/Sibling$/.test(key)) return null;
      if (/^(on|aria)/.test(key)) return null;
      if (/(Width|Height|Top|Left|Index|Start|End)$|^(width|height)$/.test(key)) return 0;
      return () => element();
    },
  });
}

/** Everything the window has made, whether or not it is still there. */
const made = [];
const byId = new Map();
const find = (id) => {
  if (!byId.has(id)) byId.set(id, element());
  return byId.get(id);
};

const job = (id, state, more = {}) => ({
  id,
  state,
  url: `https://example.invalid/${id}.bin`,
  filename: `${id}.bin`,
  output_dir: "C:\\Downloads",
  downloaded: 500,
  total: 1000,
  bytes_per_sec: 10,
  connections: 4,
  position: id,
  speed_limit: 0,
  ...more,
});
const torrent = (more = {}) => ({
  uploaded: 1,
  upload_bytes_per_sec: 1,
  seeders: 3,
  leechers: 2,
  seeding: false,
  choosing: false,
  known: 9,
  connecting: 1,
  file_count: 2,
  ...more,
});
const jobs = [
  job(1, "running"),
  job(2, "running", { total: undefined }),
  job(3, "queued"),
  job(4, "paused", { total: undefined, note: "Something to say." }),
  job(5, "failed", { error: "It went away.", error_kind: "link.expired" }),
  job(6, "failed", { error: "Who are you?", error_kind: "auth.required" }),
  job(7, "reconnecting", { error: "No answer." }),
  job(8, "running", { torrent: torrent({ eta_secs: 60 }) }),
  job(9, "running", { torrent: torrent({ choosing: true, choose_within_secs: 60 }) }),
  job(10, "completed", { torrent: torrent({ seeding: true, seed_stops_in_secs: 60 }) }),
  job(11, "paused", { torrent: torrent(), speed_limit: 1 << 20, queue: 1 }),
  job(12, "queued", { url: "magnet:?xt=urn:btih:0" }),
  job(14, "paused", { already: { when_ms: 1, path: "C:\\Downloads\\14.bin", there: true, downloaded: true } }),
  job(15, "paused", { already: { when_ms: 1, path: "C:\\Old\\15.bin", there: false, downloaded: true } }),
];
const landed = job(13, "completed", { note: "Unpacked, except for 1 of 3." });

const SNAPSHOT = {
  armed: null,
  jobs: [...jobs, job(13, "running")],
  paired: [],
  pending: [],
  queues: [{ id: 1, name: "overnight", max_concurrent: 1, enabled: true, speed_limit: 0 }],
  settings: { download_dir: "C:\\Downloads", hidden_browsers: [], hook_arguments: [], torrent_trackers: [] },
  store_error: null,
  torrent_port: 51413,
  torrent_reached: true,
  update_available: null,
};

const heard = {};
const store = new Map();
const pageListens = {};
const globals = {
  document: Object.assign(element("document"), {
    addEventListener: (kind, listener) => (pageListens[kind] ??= []).push(listener),
    getElementById: find,
    createElement: (tag) => {
      const el = element(tag);
      made.push(el);
      return el;
    },
    createElementNS: (_, tag) => element(tag),
    createTextNode: (text) => ({ textContent: text }),
    createDocumentFragment: () => element("fragment"),
    documentElement: element("html"),
    body: element("body"),
    activeElement: null,
    // The parts of the window that draw themselves over time have no window
    // here to draw in.
    hidden: true,
  }),
  localStorage: {
    getItem: (key) => store.get(key) ?? null,
    setItem: (key, value) => store.set(key, String(value)),
    removeItem: (key) => store.delete(key),
  },
  matchMedia: () => ({ matches: true, addEventListener() {} }),
  addEventListener() {},
  getComputedStyle: () => ({ getPropertyValue: () => "" }),
  requestAnimationFrame: () => 0,
  cancelAnimationFrame() {},
  // One look at the clock is enough, and an interval would keep this running.
  setInterval: () => 0,
  innerWidth: 1200,
  innerHeight: 800,
  __TAURI__: {
    core: { invoke: async (command) => (command === "snapshot" ? SNAPSHOT : []) },
    event: {
      listen: async (name, listener) => {
        heard[name] = listener;
        return () => {};
      },
    },
  },
};
for (const [name, value] of Object.entries(globals)) {
  Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
}
for (const name of ["ResizeObserver", "IntersectionObserver", "MutationObserver"]) {
  globalThis[name] = class {
    observe() {}
    disconnect() {}
    unobserve() {}
  };
}
globalThis.window = globalThis;

console.log("window-rows");

// Anything a part of the page this does not imitate rejects with is not what
// is being looked at; what the list says of itself is.
process.on("unhandledRejection", () => {});

const scratch = mkdtempSync(join(tmpdir(), "idm-window-rows-"));
// The one the page loads before it, which leaves `window.appearance` behind.
copyFileSync(join(REPO, "app", "ui", "look.js"), join(scratch, "look.mjs"));
await import(pathToFileURL(join(scratch, "look.mjs")).href);

const copy = join(scratch, "app.mjs");
copyFileSync(join(REPO, "app", "ui", "app.js"), copy);
try {
  await import(pathToFileURL(copy).href);
} catch (error) {
  check("the script runs", false, error.stack.split("\n").slice(0, 2).join(" "));
}

const show = heard.snapshot;
check("the window listens for the list", typeof show === "function");

/** What every id in the page holds, joined up. */
const words = (node, seen = new Set()) => {
  if (!node || seen.has(node)) return "";
  seen.add(node);
  return [node.textContent, ...(node.children ?? []).map((child) => words(child, seen))].join(" ");
};
const drawn = () => [...byId.values()].map((node) => words(node)).join(" ");

// What the browser underneath would do with a right click or a shortcut of
// its own, unless the window says not to.
const stopped = (kind, event) => {
  let prevented = false;
  for (const listener of pageListens[kind] ?? []) {
    listener({ preventDefault: () => (prevented = true), key: "", target: element(), ...event });
  }
  return prevented;
};
const over = (field) => ({ target: { closest: () => field } });
check("a right click brings up no browser menu", stopped("contextmenu", over(null)));
check("nor on a tick box", stopped("contextmenu", over({ type: "checkbox" })));
check("but a field keeps Cut, Copy and Paste", !stopped("contextmenu", over({ type: "text" })));
check("Ctrl+R does not reload the window", stopped("keydown", { key: "r", ctrlKey: true }));
check("nor does F5", stopped("keydown", { key: "F5" }));
check("and Ctrl+V still pastes", !stopped("keydown", { key: "v", ctrlKey: true }));

if (typeof show === "function") {
  for (const one of jobs) {
    const what = `${one.state}${one.torrent ? " torrent" : ""} (${one.filename})`;
    try {
      show({ payload: { ...SNAPSHOT, jobs: [one] } });
      check(`draws ${what}`, drawn().includes(one.filename));
    } catch (error) {
      check(`draws ${what}`, false, error.stack.split("\n").slice(0, 2).join(" "));
    }
  }
  try {
    show({ payload: SNAPSHOT });
    show({ payload: { ...SNAPSHOT, jobs: [landed] } });
    check("draws one that has just finished, with its note", drawn().includes(landed.note));
  } catch (error) {
    check("draws one that has just finished, with its note", false, String(error));
  }
}

if (typeof show === "function") {
  const offered = (...listed) => {
    show({ payload: { ...SNAPSHOT, jobs: listed } });
    return ["pause-all", "resume-all"].filter((id) => !find(id).hidden).join(" ");
  };
  check("Pause all is there while something is going", offered(job(1, "running")) === "pause-all");
  check("or waiting its turn", offered(job(1, "queued")) === "pause-all");
  check("Resume all is there while something is paused", offered(job(1, "paused")) === "resume-all");
  check("both, with some of each", offered(job(1, "running"), job(2, "paused")) === "pause-all resume-all");
  check("neither for what has failed or finished", offered(job(1, "failed"), landed) === "");
  check("nor for one asking whether it is wanted", offered(jobs.at(-1)) === "");
}

if (typeof show === "function") {
  const top = (run, best, ...now) => {
    const going = now.map((speed, at) => job(at + 1, "running", { bytes_per_sec: speed }));
    show({ payload: { ...SNAPSHOT, jobs: going, top_speed: { run, bytes_per_sec: best } } });
    return find("stat-peak").textContent;
  };
  const MB = 1 << 20;
  const fast = top(1, 50 * MB, 3 * MB);
  check("the top speed is the engine's, however slow it is now", /^50\b/.test(fast), fast);
  check("and is never below what is shown beside it", /^60\b/.test(top(1, 50 * MB, 40 * MB, 20 * MB)));
  check("nor does it come down again", /^60\b/.test(top(1, 50 * MB, MB)));
  check("until something new is begun", /^2\b/.test(top(2, 2 * MB, MB)));

  const pencils = (can_rename) => {
    show({ payload: { ...SNAPSHOT, jobs: [job(can_rename ? 21 : 22, "running", { can_rename })] } });
    return made.filter((el) => el.title === "Rename").length;
  };
  const had = pencils(false);
  check("a download that can be renamed has a pencil", pencils(true) === had + 1);
  check("and one that cannot has none", pencils(false) === had + 1);
}

// The address box is one line, and pasting a list into it used to leave one
// long address with every link in it run together.
const paste = (text) => {
  let kept = false;
  find("links-modal").hidden = true;
  find("url").listeners.paste?.({
    clipboardData: { getData: () => text },
    preventDefault: () => (kept = true),
  });
  return kept && !find("links-modal").hidden;
};
check(
  "several links pasted at once are listed, all of them ticked",
  paste("Here:\r\nhttps://a.invalid/1.zip\r\nmagnet:?xt=urn:btih:0\nhttps://a.invalid/1.zip") &&
    find("links-add").textContent === "Download 2" &&
    find("links-message").textContent === "2 links to download.",
  `${find("links-add").textContent}; ${find("links-message").textContent}`,
);
check("one link is pasted as ever", !paste("https://a.invalid/1.zip\n"));
check("and so are plain words", !paste("two words"));

console.log(failures ? `\n${failures} failed` : "\nall good");
process.exit(failures ? 1 : 0);
