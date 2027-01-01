// The `idm` command by itself: signing in, and what is there already.
//
// Both went wrong without a word anywhere else. The name and password were
// given to the part that asks about a file and not to the part that fetches
// it, so every site with a login refused every piece. And a second download
// of the same name replaced the first.
//
//   node command-line.mjs [path to idm.exe]

import { spawn, spawnSync } from "node:child_process";
import { mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const REPO = resolve(HERE, "..", "..");
const IDM = process.argv[2] ?? join(REPO, "target", "release", "idm.exe");
const SERVER = join(REPO, "tests", "mock-server", "server.mjs");
// The name and password the server's own pages expect.
const USER = "mufasa";
const PASSWORD = "circle-of-life";
const SIZE = 9_000_000;

let failures = 0;
function check(label, ok, detail = "") {
  console.log(`  ${ok ? "PASS" : "FAIL"}  ${label}${detail && !ok ? "  — " + detail : ""}`);
  if (!ok) failures += 1;
}

const home = mkdtempSync(join(tmpdir(), "idm-command-"));
const out = join(home, "out");
const server = spawn(process.execPath, [SERVER, "--port", "0"], {
  stdio: ["ignore", "pipe", "ignore"],
});

function idm(...args) {
  const ran = spawnSync(IDM, [...args, "-o", out, "--json"], {
    encoding: "utf8",
    timeout: 60_000,
    env: { ...process.env, IDM_STATE_DIR: join(home, "state") },
  });
  try {
    return JSON.parse(ran.stdout.trim().split("\n").pop());
  } catch {
    return { ok: false, error: `${ran.stdout}${ran.stderr}` };
  }
}

try {
  const base = await new Promise((done, failed) => {
    setTimeout(() => failed(new Error("the server never said where it is")), 10_000).unref();
    server.stdout.on("data", (text) => {
      const found = /http:\/\/[^\s]+/.exec(String(text));
      if (found) done(found[0].replace(/\/$/, ""));
    });
  });

  console.log("signing in");
  for (const way of ["auth-basic", "auth-digest", "auth-digest-no-qop", "auth-stale"]) {
    const got = idm(`${base}/${way}?size=${SIZE}`, "--user", USER, "--password", PASSWORD, "--name", way);
    const size = got.ok ? statSync(join(out, way)).size : 0;
    check(way, got.ok && size === SIZE, got.error ?? `${size} bytes`);
  }
  const wrong = idm(`${base}/auth-basic?size=${SIZE}`, "--user", USER, "--password", "no", "--name", "wrong");
  check("a wrong password is refused", wrong.ok === false && wrong.kind === "server", JSON.stringify(wrong));

  console.log("what is there already");
  writeFileSync(join(out, "honest"), "mine");
  const beside = idm(`${base}/honest?size=100000`);
  check("a file of the same name is kept", readFileSync(join(out, "honest"), "utf8") === "mine");
  check(
    "and the new one is beside it, where it says",
    beside.ok && beside.path.endsWith("honest (1)") && statSync(beside.path).size === 100_000,
    JSON.stringify(beside),
  );
  const over = idm(`${base}/honest?size=100000`, "--name", "honest");
  check("a name that was asked for is used", over.ok && statSync(join(out, "honest")).size === 100_000);
  const left = readdirSync(out).filter((name) => /idm(part|jrn)$/.test(name) && !name.startsWith("wrong"));
  check("nothing is left half done", left.length === 0, left.join(", "));
} finally {
  server.kill();
  rmSync(home, { recursive: true, force: true });
}

console.log(failures ? `\n${failures} failed` : "\nall good");
process.exit(failures ? 1 : 0);
