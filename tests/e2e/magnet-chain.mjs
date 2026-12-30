// Clicks a magnet link in every browser on this PC and sees whether it reaches
// DivinePulse, whole.
//
// A browser does not open a magnet link itself. It asks Windows which program
// they belong to, so what is being tested is the installer: this compiles its
// own steps (`installer-hooks.nsh`) into a small installer, with a stand-in for
// the app that writes down what it was started with.
//
//   node magnet-chain.mjs                 # every browser it finds
//   node magnet-chain.mjs brave firefox
//
// Each browser gets a throwaway profile. The Chromium ones have the question
// "Open DivinePulse?" answered already, and in Firefox this presses the button.
// A person is asked too, and can say not to ask again for that site.
// Whatever was registered for magnet links before is put back afterwards.
//
// Firefox opens other programs by way of Explorer. Run this from inside a
// packaged app, whose registry nobody else can see, and only Firefox fails.

import { spawn, spawnSync } from "node:child_process";
import { createServer } from "node:http";
import { connect } from "node:net";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");
const HOOKS = join(REPO, "app", "src-tauri", "installer-hooks.nsh");
const MAKENSIS =
  process.env.MAKENSIS ?? join(process.env.LOCALAPPDATA ?? "", "tauri", "NSIS", "makensis.exe");
const CSC = "C:/Windows/Microsoft.NET/Framework64/v4.0.30319/csc.exe";
const PORT = 8127;
const MARIONETTE_PORT = 2830;

// Everything a real one has that could be mangled on the way: spaces, percent
// signs, ampersands, and more length than a file name may have.
const LINK =
  "magnet:?xt=urn:btih:c9e15763f722f23e98a29decdfae341b98d53056&dn=A+name%20with%20%26%20in+it" +
  "&tr=udp%3A%2F%2Ftracker.invalid%3A6969%2Fannounce".repeat(30);

const roots = [process.env.PROGRAMFILES, process.env["PROGRAMFILES(X86)"], process.env.LOCALAPPDATA];
const BROWSERS = {
  chrome: "Google/Chrome/Application/chrome.exe",
  edge: "Microsoft/Edge/Application/msedge.exe",
  brave: "BraveSoftware/Brave-Browser/Application/brave.exe",
  firefox: "Mozilla Firefox/firefox.exe",
};
const find = (name) =>
  roots.filter(Boolean).map((root) => join(root, BROWSERS[name])).find((path) => existsSync(path));

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let failures = 0;
function check(label, ok, detail = "") {
  console.log(`  ${ok ? "PASS" : "FAIL"}  ${label}${detail ? "  — " + detail : ""}`);
  if (!ok) failures += 1;
}

const reg = (...args) => spawnSync("reg", args, { encoding: "utf8" });
const CLASSES = "HKCU\\Software\\Classes\\";
const KEYS = [
  CLASSES + "magnet",
  CLASSES + "DivinePulse.Magnet",
  "HKCU\\Software\\Divine\\DivinePulse\\Capabilities",
];
const APPS = "HKCU\\Software\\RegisteredApplications";
const has = (key) => reg("query", key).status === 0;
const command = (name) =>
  reg("query", `${CLASSES}${name}\\shell\\open\\command`, "/ve").stdout?.match(/REG_SZ\s+(.*)/)?.[1]?.trim();

const work = mkdtempSync(join(tmpdir(), "idm-magnet-"));
const app = join(work, "app dir"); // with a space, as a user's own folder may have
const heard = join(app, "heard.txt");
mkdirSync(app);

/** The app's stand-in, and an installer made of nothing but the real steps. */
function build() {
  writeFileSync(
    join(work, "app.cs"),
    `class A { static void Main(string[] a) { System.IO.File.AppendAllText(
       System.IO.Path.Combine(System.AppDomain.CurrentDomain.BaseDirectory, "heard.txt"),
       string.Join("|", a) + "\\n"); } }`,
  );
  const compiled = spawnSync(
    CSC,
    ["/nologo", "/target:winexe", `/out:${join(app, "divinepulse.exe")}`, join(work, "app.cs")],
    { encoding: "utf8" },
  );
  if (compiled.status !== 0) throw new Error(compiled.stdout);

  for (const [name, hook] of [["install", "POSTINSTALL"], ["uninstall", "PREUNINSTALL"]]) {
    writeFileSync(
      join(work, `${name}.nsi`),
      `Unicode true\nRequestExecutionLevel user\nSilentInstall silent\n!include LogicLib.nsh\n` +
        `OutFile "${join(work, name)}.exe"\n!include "${HOOKS}"\nSection\n` +
        `StrCpy $INSTDIR "${app}"\n!insertmacro NSIS_HOOK_${hook}\nSectionEnd\n`,
    );
    const made = spawnSync(MAKENSIS, ["/V2", join(work, `${name}.nsi`)], { encoding: "utf8" });
    if (made.status !== 0) throw new Error(made.stdout + made.stderr);
  }
}

function profileFor(name) {
  const dir = join(work, name);
  mkdirSync(join(dir, "Default"), { recursive: true });
  if (name === "firefox") {
    writeFileSync(
      join(dir, "user.js"),
      [
        'user_pref("browser.shell.checkDefaultBrowser", false);',
        'user_pref("browser.aboutwelcome.enabled", false);',
        'user_pref("datareporting.policy.dataSubmissionEnabled", false);',
        `user_pref("marionette.port", ${MARIONETTE_PORT});`,
      ].join("\n"),
    );
  } else {
    const asked = { [`http://127.0.0.1:${PORT}`]: { magnet: true } };
    writeFileSync(
      join(dir, "Default", "Preferences"),
      JSON.stringify({ protocol_handler: { allowed_origin_protocol_pairs: asked } }),
    );
  }
  return dir;
}

/**
 * Clicks the link in Firefox with its mouse, through its automation server.
 * Firefox will not leave for another program on a click that a page made up.
 */
async function clickInFirefox() {
  let socket;
  for (let i = 0; i < 60 && !socket; i += 1) {
    socket = await new Promise((done) => {
      const one = connect(MARIONETTE_PORT, "127.0.0.1", () => done(one));
      one.once("error", () => done(null));
    });
    if (!socket) await sleep(250);
  }
  if (!socket) throw new Error("Firefox did not start its automation server");
  let held = Buffer.alloc(0);
  const waiting = [];
  const arrived = [];
  socket.on("data", (chunk) => {
    held = Buffer.concat([held, chunk]);
    for (let colon = held.indexOf(58); colon > 0; colon = held.indexOf(58)) {
      const end = colon + 1 + Number(held.subarray(0, colon));
      if (held.length < end) return;
      const message = JSON.parse(held.subarray(colon + 1, end));
      held = held.subarray(end);
      if (waiting.length) waiting.shift()(message);
      else arrived.push(message);
    }
  });
  const next = () => (arrived.length ? arrived.shift() : new Promise((done) => waiting.push(done)));
  await next(); // it introduces itself
  let id = 0;
  const send = async (method, params = {}) => {
    const text = JSON.stringify([0, ++id, method, params]);
    socket.write(`${Buffer.byteLength(text)}:${text}`);
    const [, , error, result] = await next();
    if (error) throw new Error(`${method}: ${error.message}`);
    return result;
  };
  await send("WebDriver:NewSession");
  await send("WebDriver:Navigate", { url: `http://127.0.0.1:${PORT}/?still` });
  const { value } = await send("WebDriver:FindElement", { using: "css selector", value: "#m" });
  await send("WebDriver:ElementClick", { id: Object.values(value)[0] });

  // Two questions the first time: may this site do that, and with which
  // program, where the one Windows named is already picked. They are windows of
  // the browser's own, and a button does nothing for its first moment, so that
  // nobody presses it by accident.
  await send("Marionette:SetContext", { value: "chrome" });
  const answer = `
    const asking = [...document.querySelectorAll("browser")].map((one) => one.contentDocument)
      .filter((one) => one?.location.href.startsWith("chrome://mozapps/content/handling/"));
    for (const one of asking) {
      const yes = one.querySelector("dialog")?.getButton("accept");
      if (yes && !yes.disabled) yes.click();
    }
    return asking.map((one) => one.location.href.split("/").pop() + ": " +
      [...one.querySelectorAll("richlistitem")].map((item) => item.getAttribute("name")).join());`;
  for (let i = 0; i < 40 && !existsSync(heard); i += 1) {
    const { value } = await send("WebDriver:ExecuteScript", { script: answer, args: [] });
    if (process.env.VERBOSE) console.log("       ", value.join(" | "));
    await sleep(250);
  }
  return () => send("Marionette:Quit", { flags: ["eForceQuit"] }).catch(() => {});
}

async function click(name, exe) {
  rmSync(heard, { force: true });
  const profile = profileFor(name);
  const address = `http://127.0.0.1:${PORT}/`;
  const args =
    name === "firefox"
      ? ["-marionette", "-no-remote", "-profile", profile]
      : [
          `--user-data-dir=${profile}`,
          "--no-first-run",
          "--no-default-browser-check",
          "--window-size=600,400",
          address,
        ];
  const child = spawn(exe, args, {
    stdio: "ignore",
    // Lets the automation reach the browser's own question, not only the page.
    env: { ...process.env, MOZ_REMOTE_ALLOW_SYSTEM_ACCESS: "1" },
  });
  const quit = name === "firefox" ? await clickInFirefox() : null;
  let got = "";
  for (let i = 0; i < 60 && !got; i += 1) {
    await sleep(250);
    if (existsSync(heard)) got = readFileSync(heard, "utf8").trim().split("\n")[0];
  }
  // Firefox is asked, because the process this started has handed over to
  // another and gone. The rest go by family: a browser is several.
  await quit?.();
  spawnSync("taskkill", ["/PID", String(child.pid), "/T", "/F"]);
  check(`${name}: a clicked magnet link opens DivinePulse, whole`, got === LINK, got === LINK ? "" : `got ${got.slice(0, 90) || "nothing"}`);
}

async function main() {
  if (!existsSync(MAKENSIS) || !existsSync(CSC)) {
    console.error("needs the installer compiler and .NET Framework; skipping.");
    process.exit(0);
  }
  console.log("DivinePulse — magnet links\n");
  build();

  const kept = KEYS.map((key, n) => [key, join(work, `kept-${n}.reg`)]).filter(
    ([key, file]) => reg("export", key, file, "/y").status === 0,
  );
  const app0 = reg("query", APPS, "/v", "DivinePulse").stdout?.match(/REG_SZ\s+(.*)/)?.[1]?.trim();
  const forget = () => {
    for (const key of KEYS) reg("delete", key, "/f");
    reg("delete", APPS, "/v", "DivinePulse", "/f");
  };

  const page = createServer((req, res) => {
    res.writeHead(200, { "Content-Type": "text/html" });
    res.end(`<a id="m" href="${LINK.replaceAll("&", "&amp;")}">magnet</a>
      ${req.url === "/" ? '<script>setTimeout(() => m.click(), 1500)</script>' : ""}`);
  });

  try {
    await new Promise((r) => page.listen(PORT, "127.0.0.1", r));
    const ours = `"${join(app, "divinepulse.exe")}" "%1"`;

    // Somebody else's first, because that is the promise that would hurt.
    forget();
    reg("add", `${CLASSES}magnet\\shell\\open\\command`, "/ve", "/d", "other.exe %1", "/f");
    spawnSync(join(work, "install.exe"));
    check("another program's magnet links stay its own", command("magnet") === "other.exe %1", command("magnet"));
    check("while DivinePulse can be chosen instead", command("DivinePulse.Magnet") === ours);
    spawnSync(join(work, "uninstall.exe"));
    check("and stay so when DivinePulse is removed", command("magnet") === "other.exe %1", command("magnet"));

    forget();
    spawnSync(join(work, "install.exe"));
    check("with nobody else, they are DivinePulse's", command("magnet") === ours, command("magnet"));

    const wanted = process.argv.slice(2).filter((word) => word in BROWSERS);
    for (const name of wanted.length ? wanted : Object.keys(BROWSERS)) {
      const exe = find(name);
      if (exe) await click(name, exe);
      else console.log(`  ----  ${name} is not on this PC`);
    }

    spawnSync(join(work, "uninstall.exe"));
    check("removing DivinePulse leaves nothing behind", !KEYS.some(has));
  } finally {
    page.close();
    forget();
    for (const [, file] of kept) reg("import", file);
    if (app0) reg("add", APPS, "/v", "DivinePulse", "/d", app0, "/f");
    await sleep(1000);
    try {
      rmSync(work, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 });
    } catch {
      // A browser can hold its profile a moment longer than this waits.
    }
  }
  console.log(failures ? `\n${failures} check(s) failed` : "\nall checks passed");
  process.exit(failures ? 1 : 0);
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
