// Drives the two video features in a real browser, on a page made like
// YouTube's: a player whose video has no address, fed by requests that say
// nothing about what they are.
//
// Both features used to look at such a page and offer nothing, which is to
// say they did nothing on the one site everybody tries first. What can be sent
// is the page, for yt-dlp to read, so that is what this watches arrive.
//
//   node video-chain.mjs            # the first of the three it finds
//   node video-chain.mjs brave      # or edge, or chrome
//
// yt-dlp is the stand-in the engine's own tests use, put where a person's own
// copy would be, on PATH. The extension is a copy whose manifest already holds
// the access it would ask for: a browser without a window has nobody to ask.

import { spawn, spawnSync } from "node:child_process";
import {
  copyFileSync,
  cpSync,
  existsSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { delimiter, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { Devtools } from "./devtools.mjs";
import {
  chromiumExtensionId,
  restore,
  restoreManifests,
  snapshot,
  snapshotManifests,
} from "./host-registration.mjs";

const REPO = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");
const IDM = join(REPO, "target", "release", "idm.exe");
const STUB = join(REPO, "target", "release", "stub-ytdlp.exe");
const BUILT = join(REPO, "extension", "dist", "chromium");
const PORT = 8129;
const SITE = `http://127.0.0.1:${PORT}`;

const folders = [process.env.PROGRAMFILES, process.env["PROGRAMFILES(X86)"], process.env.LOCALAPPDATA];
const BROWSERS = {
  brave: "BraveSoftware/Brave-Browser/Application/brave.exe",
  edge: "Microsoft/Edge/Application/msedge.exe",
  chrome: "Google/Chrome/Application/chrome.exe",
};
const asked = process.argv.slice(2).find((word) => word in BROWSERS);
const browser = (asked ? [asked] : Object.keys(BROWSERS))
  .flatMap((name) => folders.filter(Boolean).map((root) => join(root, BROWSERS[name])))
  .find((path) => existsSync(path));

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let failures = 0;

function check(label, ok, detail = "") {
  console.log(`  ${ok ? "PASS" : "FAIL"}  ${label}${detail ? "  — " + detail : ""}`);
  if (!ok) failures += 1;
  return ok;
}

async function until(answer, seconds = 15) {
  for (let i = 0; i < seconds * 4; i += 1) {
    const found = await answer();
    if (found) return found;
    await sleep(250);
  }
  return null;
}

// As YouTube's waits to be played: empty, and one full height above the player
// it belongs to. A button placed on the video itself is up there with it. After
// `play` it is where it should be, with something in it.
const PLAYER = `<title>A talk about buttons</title>
  <div id="player" style="position:relative;width:640px;height:360px;margin-top:80px;overflow:hidden">
    <div><video id="v" style="position:absolute;width:640px;height:360px;top:-360px"></video></div>
  </div>
  <script>function play() {
    v.style.top = "0px";
    v.src = URL.createObjectURL(new MediaSource());
  }</script>`;
// As YouTube's lists are: one player for every preview, put over the card the
// mouse is on and put away when the mouse leaves it. The player is taller than
// the card, which cuts off both ends of it, and what it is a preview of is
// where the link around it goes. The first card is left for the second, so
// that the button has to follow the player and not only find it.
const LIST = `<title>Many talks</title><style>
    .card, #preview { position: absolute; top: 200px; width: 200px; height: 300px }
    .card { background: #888 }
    #preview { overflow: hidden; display: none }
  </style>
  <div class="card" data-v="one" style="left:100px"></div>
  <div class="card" data-v="two" style="left:400px"></div>
  <div id="preview"><a id="link"><video id="v" style="position:absolute;width:200px;height:400px;top:-50px"></video></a></div>
  <script>
    window.putAway = 0;
    v.src = URL.createObjectURL(new MediaSource());
    for (const card of document.querySelectorAll(".card")) card.addEventListener("mouseenter", () => {
      preview.style.left = card.style.left;
      preview.style.display = "block";
      link.href = "/watch?v=" + card.dataset.v;
      // What a player that is playing says, over and over.
      clearInterval(window.playing);
      window.playing = setInterval(() => v.dispatchEvent(new Event("timeupdate")), 250);
    });
    preview.addEventListener("mouseleave", () => { putAway += 1; preview.style.display = "none" });
  </script>`;
const FILE = `<title>A plain file</title><video src="/v.mp4" width="640" height="360"></video>`;

function serve() {
  const server = http.createServer((request, response) => {
    if (request.url === "/v.mp4") {
      response.writeHead(200, { "content-type": "video/mp4", "content-length": 5_000_000 });
      response.end(Buffer.alloc(request.method === "HEAD" ? 0 : 5_000_000));
      return;
    }
    response.writeHead(200, { "content-type": "text/html" });
    const page = { "/plain": FILE, "/list": LIST }[request.url] ?? PLAYER;
    response.end(page);
  });
  return new Promise((ready) => server.listen(PORT, "127.0.0.1", () => ready(server)));
}

async function main() {
  if (!browser) {
    console.error(`${asked ?? "No Chromium browser"} not found; skipping.`);
    process.exit(0);
  }
  for (const path of [IDM, STUB, join(BUILT, "manifest.json")]) {
    if (!existsSync(path)) {
      console.error(`missing ${path}`);
      process.exit(1);
    }
  }
  console.log(`DivinePulse — video chain, ${asked ?? "first browser found"}\n`);

  const temporary = (name) => mkdtempSync(join(tmpdir(), name));
  const downloads = temporary("idm-viddl-");
  const profile = temporary("idm-vid-");
  const tools = temporary("idm-vidtools-");
  const extension = temporary("idm-vidext-");
  process.env.IDM_STATE_DIR = temporary("idm-state-");

  copyFileSync(STUB, join(tools, "yt-dlp.exe"));
  const pathKey = Object.keys(process.env).find((key) => key.toUpperCase() === "PATH") ?? "PATH";
  process.env[pathKey] = tools + delimiter + process.env[pathKey];

  cpSync(BUILT, extension, { recursive: true });
  const manifestPath = join(extension, "manifest.json");
  const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  manifest.host_permissions = ["<all_urls>"];
  writeFileSync(manifestPath, JSON.stringify(manifest));

  const keys = snapshot();
  const manifests = snapshotManifests();
  spawnSync(IDM, ["--install-host", "--extension-id", chromiumExtensionId()]);

  const server = await serve();
  const said = [];
  const engine = spawn(IDM, ["--serve", "-o", downloads], { stdio: ["ignore", "pipe", "pipe"] });
  engine.stderr.on("data", (chunk) => said.push(chunk.toString()));
  engine.stdout.on("data", (chunk) => said.push(chunk.toString()));
  await sleep(1500);

  const child = spawn(
    browser,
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
    const { id } = await devtools.send("Extensions.loadUnpacked", { path: extension });
    const request = await until(() => said.join("").match(/idm --approve ([0-9a-f]+)/)?.[1]);
    spawnSync(IDM, ["--approve", request ?? ""], { encoding: "utf8" });
    check("the browser is paired", Boolean(request));

    const popup = await devtools.open(`chrome-extension://${id}/popup.html`);
    await sleep(800);
    const tell = (message) =>
      popup(`new Promise((r) => chrome.runtime.sendMessage(${JSON.stringify(message)}, r))`);
    const front = async (path) => {
      const { targetId } = await devtools.send("Target.createTarget", { url: SITE + path });
      const { sessionId } = await devtools.send("Target.attachToTarget", { targetId, flatten: true });
      await devtools.send("Target.activateTarget", { targetId });
      await sleep(1500);
      return { targetId, sessionId };
    };
    const arrived = () => readdirSync(downloads, { recursive: true }).filter((name) => /\.mp4$/.test(name));

    // -- The popup ---------------------------------------------------------
    await front("/watch?v=1");
    const offered = await tell({ type: "getStreams" });
    check(
      "the popup is told the page has a video",
      offered.page?.title === "A talk about buttons",
      JSON.stringify(offered.page),
    );

    await front("/plain");
    const plain = await tell({ type: "getStreams" });
    check("a video that has an address is not offered as a page", !plain.page);

    // -- The button on the page --------------------------------------------
    // The switch itself, with a page in front of it. Sending the message it
    // used to send would have passed while the switch did nothing.
    await popup(`ask({ type: "overlayState" }).then(renderOverlay)`);
    await popup(`document.getElementById("overlayHere").click()`);
    const on = await until(async () => (await tell({ type: "overlayState" }))?.on, 5);
    check("the switch for a button on videos comes on", Boolean(on));
    const { sessionId } = await front("/watch?v=2");
    // In a closed shadow root, so it is found the way a person finds it: by
    // where it is, ten pixels in from the corner of the video.
    const look = async (first = "") => {
      const { result } = await devtools.send(
        "Runtime.evaluate",
        {
          expression: `(async () => { ${first}; await new Promise((r) => setTimeout(r, 700));
            const b = player.getBoundingClientRect();
            const on = document.elementFromPoint(b.left + 40, b.top + 22);
            return { x: b.left + 40, y: b.top + 22, there: on?.parentElement === document.body
              && on !== player, what: on?.outerHTML.slice(0, 60) }; })()`,
          returnByValue: true,
          awaitPromise: true,
        },
        sessionId,
      );
      return result.value;
    };
    const waiting = await look();
    check("a button is on a player that has not been started", waiting.there, waiting.what);
    const spot = await look("play()");
    check("and still on it once it plays", spot.there, spot.what);
    for (const type of ["mousePressed", "mouseReleased"]) {
      await devtools.send(
        "Input.dispatchMouseEvent",
        { type, x: spot.x, y: spot.y, button: "left", clickCount: 1 },
        sessionId,
      );
    }
    const file = await until(() => arrived()[0]);
    check("pressing it brings the video, under its own name", /(^|[\\/])a video\.mp4$/.test(file ?? ""), file ?? said.join("").slice(-600));

    // -- The button on a preview in a list ---------------------------------
    const list = (await front("/list")).sessionId;
    const inList = async (expression) => {
      const wanted = { expression, returnByValue: true };
      return (await devtools.send("Runtime.evaluate", wanted, list)).result.value;
    };
    const mouse = async (x, y, type = "mouseMoved", more = {}) => {
      await devtools.send("Input.dispatchMouseEvent", { type, x, y, ...more }, list);
      await sleep(60);
    };
    await mouse(200, 400);
    await sleep(700);
    await mouse(350, 400);
    await mouse(500, 400);
    await sleep(700);
    await inList("putAway = 0");
    // Just inside the top corner of the second card, where there is a button
    // only if the cut-off part of the player was not counted.
    const corner = [430, 222];
    const button = `document.elementFromPoint(${corner}).shadowRoot === null
      && !document.elementFromPoint(${corner}).closest(".card, #preview")`;
    check("a preview's button is inside its card, whichever card that is", await inList(button));
    await mouse(460, 300);
    await mouse(...corner);
    await sleep(700);
    check(
      "reaching for it does not put the preview away",
      (await inList("putAway")) === 0 && (await inList(button)),
    );
    const press = { button: "left", clickCount: 1 };
    await mouse(...corner, "mousePressed", press);
    await mouse(...corner, "mouseReleased", press);
    const listed = () => spawnSync(IDM, ["--jobs"], { encoding: "utf8" }).stdout;
    const sent = await until(() => listed().match(/\/(watch\?v=(one|two)|list)"/)?.[1]);
    check("pressing it sends that video, and not the list it was in", sent === "watch?v=two", sent ?? listed());
    check("without opening it", (await inList("location.pathname")) === "/list");
    await mouse(500, 700);
    await sleep(200);
    check("and leaving the button for the page puts the preview away", (await inList("putAway")) === 1);

    // -- What must not be sent ---------------------------------------------
    for (const url of ["https://www.youtube.com/", "https://www.youtube.com/@somebody/videos"]) {
      const reply = await tell({ type: "grabPage", url });
      check(`a list of videos is not taken for one: ${url}`, reply.ok === false, reply.reason);
    }
  } finally {
    child.kill();
    engine.kill();
    server.close();
    restore(keys);
    restoreManifests(manifests);
    await sleep(1500);
    for (const dir of [profile, downloads, tools, extension, process.env.IDM_STATE_DIR]) {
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
