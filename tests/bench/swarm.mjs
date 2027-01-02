// Races torrent engines through the same pretend swarm.
//
//   node swarm.mjs --work <folder> --racers name=fetch.exe,...[,qbt=qbittorrent.exe]
//                  [--scenes a,b] [--rounds 3] [--limit 120] [--json out.json]
//
// A racer is the `fetch` example of idm-torrent, built from whichever version
// is being asked about; the one called `qbt` is qBittorrent, run with a profile
// of its own and otherwise as it comes. The clock runs from the torrent being
// handed over to the last verified byte, and every file is compared byte for
// byte afterwards. Scenes run side by side, each with a swarm of its own, and
// racers take turns within one: what the peers send is far below what this
// machine can do, so they are not in each other's way. `far` runs by itself.
//
//   node swarm.mjs --work <folder> --racers ... --real <file.torrent> --limit 60
//
// The same with strangers: how much of a real torrent each has after so many
// seconds from an empty folder. One at a time, turn about.

import { spawn } from "node:child_process";
import { pbkdf2Sync, randomBytes } from "node:crypto";
import * as fs from "node:fs";
import { join } from "node:path";
import { createServer } from "node:net";
import { SCENES, swarm } from "./swarm-server.mjs";

const arg = (name, fallback) => {
  const at = process.argv.indexOf(`--${name}`);
  return at === -1 ? fallback : process.argv[at + 1];
};
const WORK = arg("work");
const ROUNDS = Number(arg("rounds", 3));
const LIMIT = Number(arg("limit", 120));
const racers = arg("racers").split(",").map((r) => r.split("="));
const scenes = arg("scenes", Object.keys(SCENES).join(",")).split(",");
const wait = (ms) => new Promise((done) => setTimeout(done, ms));
const median = (all) => {
  const sorted = [...all].sort((a, b) => a - b), half = all.length >> 1;
  return all.length % 2 ? sorted[half] : (sorted[half - 1] + sorted[half]) / 2;
};
const freePort = () => new Promise((done) => {
  const s = createServer().listen(0, "127.0.0.1", () => { const { port } = s.address(); s.close(() => done(port)); });
});

async function ours(exe, torrent, folder, up = 0) {
  const child = spawn(exe, [torrent, folder, String(LIMIT), String(up)], { stdio: ["ignore", "pipe", "pipe"] });
  let last = {}, text = "", wrong = "";
  child.stdout.on("data", (d) => {
    text += d;
    const lines = text.split("\n");
    text = lines.pop();
    for (const line of lines) if (line.trim()) last = JSON.parse(line);
  });
  child.stderr.on("data", (d) => { wrong += d; });
  const code = await new Promise((done) => child.once("close", done));
  return { t: last.t, have: last.have, part: last.part ?? 0, note: { peers: last.peers, known: last.known, fetched: last.fetched, web: last.web, up: last.up }, done: last.have === last.total, wrong: code ? wrong : undefined };
}

async function qbt(exe, torrent, folder, hash, up = 0) {
  const port = await freePort();
  const profile = join(folder, "profile");
  const config = join(profile, "qBittorrent", "config");
  fs.mkdirSync(config, { recursive: true });
  // It will not open its web interface without a password, though nobody on
  // this machine is asked for it. A new one each time, known to nobody.
  const salt = randomBytes(16);
  const key = pbkdf2Sync(randomBytes(16), salt, 100000, 64, "sha512");
  fs.writeFileSync(join(config, "qBittorrent.ini"), [
    "[LegalNotice]", "Accepted=true",
    "[Preferences]", "WebUI\\Enabled=true", "WebUI\\Address=127.0.0.1", `WebUI\\Port=${port}`,
    "WebUI\\LocalHostAuth=false", "WebUI\\Username=race",
    `WebUI\\Password_PBKDF2="@ByteArray(${salt.toString("base64")}:${key.toString("base64")})"`,
    "Connection\\ResolvePeerCountries=false", "General\\StartUpWindowState=Minimized", "Advanced\\updateCheck=false",
    "[BitTorrent]", `Session\\Port=${await freePort()}`, `Session\\DefaultSavePath=${folder.replaceAll("\\", "/")}`, "",
  ].join("\n"));
  const child = spawn(exe, [`--profile=${profile}`, "--no-splash"], { stdio: "ignore" });
  const api = (path, init) => fetch(`http://127.0.0.1:${port}/api/v2/${path}`, init);
  try {
    for (let i = 0; ; i++) {
      if (await api("app/version").then((r) => r.ok, () => false)) break;
      if (i > 150) throw new Error("qBittorrent did not start");
      await wait(200);
    }
    if (up) {
      const body = new URLSearchParams({ json: JSON.stringify({ up_limit: up, limit_lan_peers: true }) });
      const set = await api("app/setPreferences", { method: "POST", body });
      if (!set.ok) throw new Error("the upload limit was not taken");
    }
    const form = new FormData();
    form.set("torrents", new Blob([fs.readFileSync(torrent)]), "a.torrent");
    const began = Date.now();
    const added = await api("torrents/add", { method: "POST", body: form });
    if (!added.ok) throw new Error(`not added: ${added.status} ${await added.text()}`);
    for (;;) {
      await wait(250);
      const [it] = await api(`torrents/info?hashes=${hash}`).then((r) => r.json());
      const t = (Date.now() - began) / 1000;
      if (it?.progress === 1) return { t, have: it.size, done: true };
      if (t > LIMIT) return { t, have: it?.completed ?? 0, done: false, note: { seeds: it?.num_seeds, leechs: it?.num_leechs, fetched: it?.downloaded, up: it?.uploaded } };
    }
  } finally {
    await api("app/shutdown", { method: "POST" }).catch(() => {});
    await Promise.race([new Promise((done) => child.once("close", done)), wait(15000).then(() => child.kill())]);
  }
}

if (arg("real")) {
  const torrent = arg("real");
  const hash = arg("hash");
  const got = Object.fromEntries(racers.map(([who]) => [who, []]));
  for (let round = 0; round < ROUNDS; round++) {
    for (let i = 0; i < racers.length; i++) {
      const [who, exe] = racers[(i + round) % racers.length];
      const folder = join(WORK, `real-${who}-${round}`);
      fs.rmSync(folder, { recursive: true, force: true });
      fs.mkdirSync(folder, { recursive: true });
      const r = await (who.startsWith("qbt") ? qbt(exe, torrent, folder, hash) : ours(exe, torrent, folder));
      // qBittorrent counts the blocks of pieces it has not finished, so they are
      // counted for everybody.
      r.have += r.part ?? 0;
      got[who].push(r.have / 1e6);
      console.log(`${round + 1} ${who}: ${(r.have / 1e6).toFixed(1)} MB in ${r.t.toFixed(0)} s ${JSON.stringify(r.note ?? "")} ${r.wrong ?? ""}`);
      await wait(1000);
      fs.rmSync(folder, { recursive: true, force: true, maxRetries: 20, retryDelay: 300 });
      await wait(4000);
    }
  }
  for (const [who] of racers) console.log(`${who}: median ${median(got[who]).toFixed(1)} MB`);
  process.exit(0);
}

const results = {};
async function run(name) {
  const rows = Object.fromEntries(racers.map(([who]) => [who, []]));
  for (let round = 0; round < ROUNDS; round++) {
    for (let i = 0; i < racers.length; i++) {
      const [who, exe] = racers[(i + round) % racers.length];
      const s = await swarm(name);
      const folder = join(WORK, `${name}-${who}-${round}`);
      fs.rmSync(folder, { recursive: true, force: true });
      fs.mkdirSync(folder, { recursive: true });
      const torrent = join(folder, "a.torrent");
      fs.writeFileSync(torrent, s.torrent);
      let got;
      try {
        got = await (who.startsWith("qbt") ? qbt(exe, torrent, folder, s.hash, s.scene.up) : ours(exe, torrent, folder, s.scene.up));
      } catch (error) { got = { done: false, wrong: String(error) }; }
      if (got.done && !(await s.check(join(folder, `swarm-${name}.bin`)))) got.wrong = "WRONG BYTES";
      got.extra = +((s.stats.sent / s.size - (got.have ?? 0) / s.size) * 100).toFixed(1);
      got.stats = s.stats;
      s.close();
      rows[who].push(got);
      console.log(`${name} ${round + 1} ${who}: ${got.done ? `${got.t.toFixed(1)} s` : `NOT DONE, ${((got.have ?? 0) / s.size * 100).toFixed(0)}% at ${got.t?.toFixed(0)} s`}, ${got.extra}% twice, ${s.stats.connections} connections${got.wrong ? `  ${got.wrong}` : ""}`);
      await wait(300);
      fs.rmSync(folder, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
    }
  }
  results[name] = rows;
}

await Promise.all(scenes.filter((s) => s !== "far").map(run));
if (scenes.includes("far")) await run("far");
console.log("\nmedian seconds");
for (const name of scenes) {
  console.log(`${name.padEnd(9)}${racers.map(([who]) => `${who} ${median(results[name][who].map((r) => (r.done ? r.t : Infinity))).toFixed(1)}`).join("   ")}`);
}
if (arg("json")) fs.writeFileSync(arg("json"), JSON.stringify(results, null, 1));
