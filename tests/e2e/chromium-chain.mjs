// Drives the Chromium side of the chain in a real browser: loads the
// extension, pairs it, and watches a download get taken over.
//
// firefox-chain's counterpart. The other guards speak to the host the way a
// browser would, which proves everything except that a browser does: whether
// this one finds the host, under the registry key it really reads, and lets
// this extension talk to it. "It works in Chrome" says nothing about Brave.
//
//   node chromium-chain.mjs                  # the first of the three it finds
//   node chromium-chain.mjs brave            # or edge, or chrome
//   node chromium-chain.mjs brave --as-installed
//
// `--as-installed` leaves the registry alone and uses the host and extension
// of the copy installed on this machine, which answers a different question:
// not "does the code work" but "would it work here".
//
// The browser runs without a window, on a throwaway profile. Nobody's own
// profile is opened.

import { spawn, spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import {
  chromiumExtensionId,
  restore,
  restoreManifests,
  snapshot,
  snapshotManifests,
} from "./host-registration.mjs";

const REPO = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");
const IDM = join(REPO, "target", "release", "idm.exe");
const MOCK = join(REPO, "tests", "mock-server", "server.mjs");
const AS_INSTALLED = process.argv.includes("--as-installed");
const EXTENSION = AS_INSTALLED
  ? join(process.env.LOCALAPPDATA ?? "", "DivinePulse", "extension", "chromium")
  : join(REPO, "extension", "dist", "chromium");

const folders = [process.env.PROGRAMFILES, process.env["PROGRAMFILES(X86)"], process.env.LOCALAPPDATA];
const BROWSERS = {
  brave: ["Brave", "BraveSoftware/Brave-Browser/Application/brave.exe"],
  edge: ["Edge", "Microsoft/Edge/Application/msedge.exe"],
  chrome: ["Chrome", "Google/Chrome/Application/chrome.exe"],
};

function find(name) {
  const [label, path] = BROWSERS[name];
  const exe = folders.filter(Boolean).map((root) => join(root, path)).find((at) => existsSync(at));
  return exe ? { label, exe } : null;
}

const asked = process.argv.slice(2).find((word) => word in BROWSERS);
const browser = asked ? find(asked) : Object.keys(BROWSERS).map(find).find(Boolean);

const PORT = 8126;
const SIZE = 6 * 1024 * 1024;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let failures = 0;

function check(label, ok, detail = "") {
  console.log(`  ${ok ? "PASS" : "FAIL"}  ${label}${detail ? "  — " + detail : ""}`);
  if (!ok) failures += 1;
  return ok;
}

async function until(answer, seconds = 20) {
  for (let i = 0; i < seconds * 4; i += 1) {
    const found = await answer();
    if (found) return found;
    await sleep(250);
  }
  return null;
}

/**
 * The browser's own debugging protocol, over a pair of pipes.
 *
 * Pipes rather than a port because loading an extension is refused over a
 * port, which any other program on the machine could connect to.
 */
class Devtools {
  constructor(child) {
    this.out = child.stdio[3];
    this.nextId = 1;
    this.waiting = new Map();
    let held = Buffer.alloc(0);
    child.stdio[4].on("data", (chunk) => {
      held = Buffer.concat([held, chunk]);
      for (let end = held.indexOf(0); end >= 0; end = held.indexOf(0)) {
        const message = JSON.parse(held.subarray(0, end).toString("utf8"));
        held = held.subarray(end + 1);
        const pending = this.waiting.get(message.id);
        if (!pending) continue;
        this.waiting.delete(message.id);
        if (message.error) pending.reject(new Error(message.error.message));
        else pending.resolve(message.result);
      }
    });
  }

  send(method, params = {}, sessionId = undefined) {
    const id = this.nextId++;
    this.out.write(JSON.stringify({ id, method, params, sessionId }) + "\0");
    return new Promise((resolve_, reject) => {
      this.waiting.set(id, { resolve: resolve_, reject });
      setTimeout(() => {
        if (this.waiting.delete(id)) reject(new Error(`${method} timed out`));
      }, 30_000);
    });
  }

  /** Opens an address in a tab of its own, and returns how to run code in it. */
  async open(url) {
    const { targetId } = await this.send("Target.createTarget", { url });
    const { sessionId } = await this.send("Target.attachToTarget", { targetId, flatten: true });
    return async (expression) => {
      const { result, exceptionDetails } = await this.send(
        "Runtime.evaluate",
        { expression, awaitPromise: true, returnByValue: true, userGesture: true },
        sessionId,
      );
      if (exceptionDetails) throw new Error(exceptionDetails.text);
      return result.value;
    };
  }
}

const filesIn = (dir) =>
  readdirSync(dir, { recursive: true })
    .map((name) => join(dir, String(name)))
    .filter((path) => statSync(path).isFile());

async function main() {
  if (!browser) {
    console.error(`${asked ?? "No Chromium browser"} not found; skipping.`);
    process.exit(0);
  }
  for (const path of [IDM, join(EXTENSION, "manifest.json")]) {
    if (!existsSync(path)) {
      console.error(`missing ${path}`);
      process.exit(1);
    }
  }
  console.log(`DivinePulse — ${browser.label} chain${AS_INSTALLED ? ", as installed" : ""}\n`);

  const temporary = (name) => mkdtempSync(join(tmpdir(), name));
  const downloads = temporary("idm-crdl-");
  const browserDownloads = temporary("idm-crbrowser-");
  const profile = temporary("idm-cr-");
  // Said in the profile, as a person's own choice of folder is. Setting it
  // through the debugger puts the debugger in charge of downloads.
  mkdirSync(join(profile, "Default"));
  writeFileSync(
    join(profile, "Default", "Preferences"),
    JSON.stringify({
      download: { default_directory: browserDownloads, prompt_for_download: false },
    }),
  );
  // Inherited by the browser, and by the host it launches, which is what
  // brings the two of them to this engine rather than to a real one.
  process.env.IDM_STATE_DIR = temporary("idm-state-");

  const before = AS_INSTALLED ? null : { keys: snapshot(), manifests: snapshotManifests() };
  if (before) {
    const installed = spawnSync(
      IDM,
      ["--install-host", "--extension-id", chromiumExtensionId()],
      { encoding: "utf8" },
    );
    check("the native messaging host registers", installed.status === 0, installed.stderr?.trim());
  }

  const mock = spawn("node", [MOCK, "--port", String(PORT)], { stdio: "ignore" });
  const said = [];
  const engine = spawn(IDM, ["--serve", "-o", downloads], { stdio: ["ignore", "pipe", "pipe"] });
  engine.stderr.on("data", (chunk) => said.push(chunk.toString()));
  engine.stdout.on("data", (chunk) => said.push(chunk.toString()));
  await sleep(1500);

  const child = spawn(
    browser.exe,
    [
      `--user-data-dir=${profile}`,
      "--headless=new",
      "--remote-debugging-pipe",
      "--enable-unsafe-extension-debugging",
      "--no-first-run",
      "--no-default-browser-check",
      "about:blank",
    ],
    { stdio: ["ignore", "ignore", "ignore", "pipe", "pipe"] },
  );

  try {
    const devtools = new Devtools(child);
    const { product } = await devtools.send("Browser.getVersion");

    const { id } = await devtools.send("Extensions.loadUnpacked", { path: EXTENSION });
    check("the extension loads", id === chromiumExtensionId(), `${id} in ${product}`);

    const request = await until(() => said.join("").match(/idm --approve ([0-9a-f]+)/)?.[1]);
    check(`${browser.label} finds the app and asks to be paired`, Boolean(request));
    const label = said.join("").match(/Pairing requested by "([^"]+)"/)?.[1] ?? "";
    check("under its own name", label.startsWith(browser.label), label);

    const popup = `chrome-extension://${id}/popup.html`;
    const status = async () => {
      const run = await devtools.open(popup);
      await sleep(1000);
      return run("document.getElementById('status').textContent");
    };
    if (!request) check("the popup says why", false, await status());

    spawnSync(IDM, ["--approve", request ?? ""], { encoding: "utf8" });
    const paired = await status();
    check("once approved, the popup says so", /connected and paired/i.test(paired), paired);

    // From a tab of its own each time: a page that starts a second download
    // without being asked gets that one held back by the browser.
    const click = async (path) => {
      const run = await devtools.open(`http://127.0.0.1:${PORT}/web-page`);
      await sleep(500);
      await run(`{ const a = document.createElement("a"); a.href = "${path}";
                   document.body.append(a); a.click(); }`);
    };

    // What the browser thinks happened, since nothing else will say.
    const explain = async () => {
      const ask = await devtools.open(popup);
      await sleep(1000);
      console.log(await ask(`(async () => JSON.stringify([await chrome.downloads.search({}),
        await chrome.storage.session.get()], null, 1))()`));
      console.log(said.join(""), filesIn(downloads), filesIn(browserDownloads));
    };

    // Pausing is what has to be done when it is too late to be first. By then
    // the browser is already asking where to save the file, in a box that
    // stays up beside the download DivinePulse has taken. No window here to
    // see that box in, so this looks for the pause.
    const watch = await devtools.open(popup);
    await sleep(500);
    await watch(`{ window.pauses = 0; chrome.downloads.onChanged.addListener((change) => {
                     if (change.paused?.current) window.pauses += 1; }); }`);

    await click(`/honest?size=${SIZE}`);
    const taken = await until(() =>
      filesIn(downloads).find((path) => !/\.idm/.test(path) && statSync(path).size === SIZE),
    );
    check("a download is handed over and finishes", Boolean(taken), taken ?? "nothing arrived");
    if (!taken) await explain();
    await sleep(1000);
    const kept = filesIn(browserDownloads);
    check("and the browser does not keep a second copy", kept.length === 0, kept.join(", "));

    check("it is decided before the browser asks where to save it", (await watch("pauses")) === 0);

    // Under the size the popup is set to: the browser keeps it, and it must
    // not be left paused by having been considered.
    await click("/honest?size=300000");
    const small = await until(() =>
      // Under its own name: it is all there as a .tmp while the browser is
      // still waiting to be told where it goes.
      filesIn(browserDownloads).find((path) => !/\.(tmp|crdownload)$/.test(path) && statSync(path).size === 300000),
    );
    check("a small one is left to the browser, which finishes it", Boolean(small));
    if (!small) await explain();
    if (taken) check("the file is not empty", readFileSync(taken).some((byte) => byte !== 0));
  } finally {
    child.kill();
    engine.kill();
    mock.kill();
    if (before) {
      restore(before.keys);
      restoreManifests(before.manifests);
    }
    await sleep(1500);
    for (const dir of [profile, downloads, browserDownloads, process.env.IDM_STATE_DIR]) {
      try {
        rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 });
      } catch {
        // A browser can hold its profile a moment longer than this waits.
      }
    }
  }

  console.log(failures ? `\n${failures} check(s) failed` : "\nall checks passed");
  process.exit(failures ? 1 : 0);
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
