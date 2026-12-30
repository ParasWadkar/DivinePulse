// Races DivinePulse against other download managers.
//
//   node race.mjs --rivals <folder> [--only a,b] [--scenes a,b] [--rounds 5] [--json out.json]
//
// bench.mjs asks how fast one tool is on one kind of server. This asks who
// wins on seven kinds, including ones that misbehave; race-server.mjs says
// what each does. Every file is checked byte for byte: a fast wrong answer is
// reported as WRONG.
//
// What makes it a race rather than a list of timings:
//
// - Everybody goes once per round, and the order moves along by one each
//   round, so nobody always runs on a cold or a busy machine.
// - Default settings, always. That is what people actually get. Rows that
//   are not defaults say so in their name.
// - An app that stays open is started before the clock and asked by the same
//   interface its browser extension or phone app uses. A command-line tool is
//   timed from being started, which includes starting: that is what using it
//   costs. DivinePulse is measured both ways, one against each kind.
// - Two clocks. "Asked" runs from giving the tool the address, and is what a
//   person waits. "First byte asked for" runs from the first request the
//   server sees, and is the engine alone: it leaves out how slowly some
//   tools are handed an address. Two rivals have only a window, and a script
//   presses their buttons, so only the second clock means anything there.
// - The clock stops when the finished file is there under its own name, or
//   when the tool says it is finished if it writes under that name early.

import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import { connect } from "node:net";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = fileURLToPath(new URL(".", import.meta.url));
const arg = (name, fallback) => {
  const at = process.argv.indexOf(`--${name}`);
  return at === -1 ? fallback : process.argv[at + 1];
};
const list = (name) => arg(name, "").split(",").filter(Boolean);
const RIVALS = arg("rivals", "");
const ROUNDS = Number(arg("rounds", 5));
const SIZE = Number(arg("size", 64)) * 1048576;
const OURS = arg("ours", join(HERE, "..", "..", "target", "release", "idm.exe"));
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const MB = 1e6;
const MIB = 1048576;

const SCENES = {
  capped: { say: "each connection held to 4 MB/s, 30 ms away", q: { bps: 4 * MB, rtt: 30 } },
  shared: { say: "16 MB/s for all connections together, 30 ms away", q: { total: 16 * MB, rtt: 30 } },
  far: { say: "each connection held to 4 MB/s, 250 ms away", q: { bps: 4 * MB, rtt: 250 } },
  uneven: { say: "one connection in four runs at a tenth of the speed", q: { bps: 4 * MB, rtt: 30, trouble: "uneven" } },
  stall: { say: "one connection in four goes silent after a second", q: { bps: 4 * MB, rtt: 30, trouble: "stall" } },
  limit: { say: "the server refuses more than 4 connections", q: { bps: 4 * MB, rtt: 30, limit: 4 } },
  open: { say: "no limits, same machine", q: {} },
  // Scenes from a benchmark that did have IDM, asked for by name. Each has a
  // size of its own, to be given with --size.
  "idm-capped": { say: "100 MiB, 2 MiB/s per connection", mib: 100, q: { bps: 2 * MIB } },
  "idm-far": { say: "100 MiB, 150 ms away, 4 MiB/s per connection", mib: 100, q: { bps: 4 * MIB, rtt: 150 } },
  "idm-slow": { say: "32 MiB, one connection in three at 128 KiB/s", mib: 32, q: { bps: 4 * MIB, every: 3, slow: MIB / 8 } },
  "idm-limit": { say: "50 MiB, 2 connections allowed, 2 MiB/s each", mib: 50, q: { bps: 2 * MIB, limit: 2, curt: 1 } },
  "idm-cut": { say: "50 MiB, every 2nd connection cut after 2 MiB, 4 MiB/s", mib: 50, q: { bps: 4 * MIB, every: 2, cut: 2 * MIB } },
};

const where = (...parts) => join(RIVALS, "app", ...parts);
const found = (path) => (fs.existsSync(path) ? path : null);
const find = (dir, name) => {
  if (!fs.existsSync(dir)) return null;
  for (const entry of fs.readdirSync(dir, { recursive: true })) {
    if (entry.toLowerCase().endsWith(name)) return join(dir, entry);
  }
  return null;
};
const ARIA2 = () =>
  process.env.ARIA2_EXE ?? find(join(process.env.LOCALAPPDATA, "Microsoft", "WinGet", "Packages"), "aria2c.exe");

/** Runs a command-line tool. Killed at the limit, so a hang is a result too. */
const LIMIT = Number(arg("limit", 60)) * 1000;
function command(exe, args, env = {}) {
  return new Promise((resolve) => {
    const child = spawn(exe, args, { stdio: ["ignore", "ignore", "pipe"], env: { ...process.env, ...env } });
    let said = "";
    child.stderr.on("data", (data) => (said = (said + data).slice(-400)));
    const timer = setTimeout(() => ((said = "TIMEOUT"), child.kill()), LIMIT);
    child.on("error", (error) => resolve(String(error)));
    child.on("exit", (code) => {
      clearTimeout(timer);
      resolve(said === "TIMEOUT" ? said : code === 0 ? null : `exit ${code} ${said.trim().split("\n").pop()}`);
    });
  });
}

/** Asks `check` until it says something, or time runs out. */
async function until(check, limit = LIMIT, every = 10) {
  const end = Date.now() + limit;
  for (;;) {
    const value = await check();
    if (value !== undefined && value !== false) return value;
    if (Date.now() > end) return "TIMEOUT";
    await wait(every);
  }
}
const landed = (path, size) => () => {
  try {
    return fs.statSync(path).size === size ? null : undefined;
  } catch {
    return undefined;
  }
};

/** DivinePulse left running, as the app is, and asked the way the extension asks. */
class Engine {
  async open(home, dir) {
    this.home = home;
    fs.mkdirSync(home, { recursive: true });
    fs.writeFileSync(join(home, "settings.json"), JSON.stringify({ download_dir: dir, sort_into_folders: false }));
    this.child = spawn(OURS, ["--serve", "-o", dir], {
      stdio: ["ignore", "ignore", "inherit"],
      env: { ...process.env, IDM_STATE_DIR: home },
    });
    // Or a crash of ours ends the whole race without a word about why.
    this.child.on("exit", (code, signal) => this.gone(`the engine exited: ${code ?? signal}`));
    const note = await until(() => {
      try {
        return JSON.parse(fs.readFileSync(join(home, "endpoint.json"), "utf8"));
      } catch {
        return undefined;
      }
    }, 15_000);
    this.buffer = Buffer.alloc(0);
    this.waiting = [];
    // The note is written a moment before anything answers at the address in it.
    this.socket = await until(
      () =>
        new Promise((resolve) => {
          const socket = connect(note.pipe_name);
          socket.once("connect", () => resolve(socket)).once("error", () => resolve(undefined));
        }),
      15_000,
      50,
    );
    this.socket.on("close", () => this.gone("the engine hung up"));
    this.socket.on("data", (data) => {
      this.buffer = Buffer.concat([this.buffer, data]);
      while (this.buffer.length >= 4 && this.buffer.length >= 4 + this.buffer.readUInt32LE()) {
        const length = this.buffer.readUInt32LE();
        this.waiting.shift()(JSON.parse(this.buffer.subarray(4, 4 + length)));
        this.buffer = this.buffer.subarray(4 + length);
      }
    });
    await this.ask({ kind: "hello", token: note.token, client: "cli" });
  }
  gone(message) {
    for (const answer of this.waiting?.splice(0) ?? []) answer({ kind: "error", message });
  }
  ask(message) {
    const body = Buffer.from(JSON.stringify(message));
    const head = Buffer.alloc(4);
    head.writeUInt32LE(body.length);
    this.socket.write(Buffer.concat([head, body]));
    return new Promise((resolve) => this.waiting.push(resolve));
  }
  close() {
    this.socket?.destroy();
    this.child?.kill();
  }
}
const engine = new Engine();

/** Where the apps with only a window put things. Only files this made are touched. */
const DOWNLOADS = join(homedir(), "Downloads");

/** A helper started before the races and stopped after them. */
const helpers = [];
function helper(exe, args, options = {}) {
  const child = spawn(exe, args, { stdio: "ignore", ...options });
  helpers.push(child);
  return child;
}
const post = (url, body, headers = {}) =>
  fetch(url, { method: "POST", body: JSON.stringify(body), headers: { "Content-Type": "application/json", ...headers } });

const TOOLS = [
  {
    id: "divine",
    name: "DivinePulse (command line)",
    has: () => found(OURS),
    run: (url, dir, name, _size, home) =>
      command(OURS, [url, "-o", dir, "--name", name, "-q"], { IDM_STATE_DIR: join(home, "divine-cli") }),
  },
  {
    id: "divine-8",
    name: "DivinePulse (at most 8 connections)",
    has: () => (only.includes("divine-8") ? found(OURS) : null),
    run: (url, dir, name, _size, home) =>
      command(OURS, [url, "-o", dir, "--name", name, "-q", "--max-connections", "8"], {
        IDM_STATE_DIR: join(home, "divine-8"),
      }),
  },
  {
    id: "divine-app",
    name: "DivinePulse (app engine)",
    has: () => found(OURS),
    start: (home, dir) => engine.open(join(home, "divine-app"), dir),
    run: async (url, dir, name, size) => {
      const reply = await engine.ask({ kind: "enqueue", url, filename: name });
      if (reply.kind === "error") return reply.message;
      return until(landed(join(dir, name), size));
    },
    stop: () => engine.close(),
  },
  {
    id: "surge",
    name: "Surge",
    has: () => found(where("surge", "surge.exe")),
    run: (url, dir, name, _size, home) =>
      command(where("surge", "surge.exe"), ["fetch", url, "-o", dir, "--filename", name, "-q", "--progress", "none"], {
        APPDATA: join(home, "surge"),
        LOCALAPPDATA: join(home, "surge"),
        XDG_CONFIG_HOME: join(home, "surge"),
      }),
  },
  {
    id: "gopeed",
    name: "Gopeed",
    has: () => find(where("gopeed"), "gopeed.exe"),
    start: async (home) => {
      const exe = find(where("gopeed"), "gopeed.exe");
      const at = join(home, "gopeed");
      fs.mkdirSync(at, { recursive: true });
      helper(exe, ["-A", "127.0.0.1", "-P", "19999", "-d", at, "--temp-dir", at], { cwd: at });
      await until(() => fetch("http://127.0.0.1:19999/api/v1/info").then((r) => r.ok || undefined, () => undefined), 20_000);
    },
    run: async (url, dir, name) => {
      const made = await (
        await post("http://127.0.0.1:19999/api/v1/tasks", { req: { url }, opts: { name, path: dir } })
      ).json();
      if (made.code !== 0) return `gopeed said ${JSON.stringify(made)}`;
      return until(async () => {
        const task = (await (await fetch(`http://127.0.0.1:19999/api/v1/tasks/${made.data}`)).json()).data;
        return task.status === "done" ? null : task.status === "error" ? "gopeed gave up" : undefined;
      });
    },
  },
  {
    id: "abdm",
    name: "AB Download Manager",
    has: () => find(where("abdm"), "abdownloadmanagercli.exe"),
    // Its web interface answers only its own extension, so this goes through
    // the command-line tool it comes with. The app itself has to be open.
    // It writes under the final name from the start, so the file being there
    // says nothing. Its clock stops at the last byte the server sent it.
    early: true,
    run: async (url, dir, name) => {
      const exe = find(where("abdm"), "abdownloadmanagercli.exe");
      const wrong = await command(exe, ["download", "add", "http", `--folder=${dir}`, `--name=${name}`, "--start", `--link=${url}`]);
      return wrong ?? until(quiet);
    },
  },
  {
    id: "fdm",
    name: "Free Download Manager",
    window: true,
    has: () => found(process.env.FDM_EXE ?? ""),
    run: async (url, _dir, name, size) => {
      spawn(process.env.FDM_EXE, ["--silent", url], { stdio: "ignore" });
      return until(landed(join(DOWNLOADS, name), size));
    },
  },
  {
    id: "neat",
    name: "Neat Download Manager",
    window: true,
    has: () => found("C:\\Program Files (x86)\\Neat Download Manager\\NeatDM.exe"),
    run: async (url, _dir, name, size) => {
      const wrong = await command("python", [join(HERE, "neat-add.py"), url]);
      return wrong ?? until(landed(join(DOWNLOADS, name), size));
    },
    stop: () => command("python", [join(HERE, "neat-add.py"), "--tidy"]),
  },
  {
    id: "motrix",
    name: "Motrix",
    has: () => found(process.env.MOTRIX_RPC ? "." : ""),
    run: async (url, dir, name) => {
      const ask = async (method, ...params) =>
        (await (await post(process.env.MOTRIX_RPC, { jsonrpc: "2.0", id: "1", method, params })).json()).result;
      const gid = await ask("aria2.addUri", [url], { dir, out: name });
      return until(async () => {
        const { status } = await ask("aria2.tellStatus", gid, ["status"]);
        return status === "complete" ? null : status === "error" ? "Motrix gave up" : undefined;
      });
    },
  },
  {
    id: "ghost",
    name: "Ghost Downloader",
    has: () => find(where("ghost"), "ghd.exe"),
    run: async (url, dir, name) => {
      const exe = find(where("ghost"), "ghd.exe");
      const added = await say(exe, ["add", url, "-o", dir, "--name", name, "--conflict", "overwrite"]);
      let id;
      try {
        id = JSON.parse(added).result[0].taskId;
      } catch {
        return `ghd said ${added.slice(0, 200)}`;
      }
      return command(exe, ["wait", id]);
    },
  },
  {
    id: "aria2",
    name: "aria2",
    has: ARIA2,
    run: (url, dir, name) => command(ARIA2(), ["--no-conf", "-q", "--allow-overwrite=true", "-d", dir, "-o", name, url]),
  },
  {
    id: "aria2-16",
    name: "aria2 (tuned: -x16 -s16 -k1M)",
    has: ARIA2,
    run: (url, dir, name) =>
      command(ARIA2(), ["--no-conf", "-q", "-x16", "-s16", "-k1M", "--allow-overwrite=true", "-d", dir, "-o", name, url]),
  },
  {
    id: "curl",
    name: "One connection (curl, like a browser)",
    has: () => "curl",
    run: (url, dir, name) => command("curl", ["-sS", "-f", "-o", join(dir, name), url]),
  },
];

/** Runs something quick and gives back what it printed. */
function say(exe, args) {
  return new Promise((resolve) => {
    const child = spawn(exe, args, { stdio: ["ignore", "pipe", "ignore"] });
    let text = "";
    child.stdout.on("data", (data) => (text += data));
    child.on("error", (error) => resolve(String(error)));
    child.on("exit", () => resolve(text));
  });
}

function byteAt(offset) {
  let x = (offset + 0x9e3779b9) | 0;
  x = Math.imul(x ^ (x >>> 16), 0x85ebca6b);
  x = Math.imul(x ^ (x >>> 13), 0xc2b2ae35);
  x = x ^ (x >>> 16);
  return x & 0xff;
}
const content = Buffer.allocUnsafe(SIZE);
for (let i = 0; i < SIZE; i += 1) content[i] = byteAt(i);
const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");
const EXPECTED = digest(content);
const median = (values) => [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)];

/** Everything has been sent and nobody has asked for more for a moment. */
async function quiet() {
  const now = await (await fetch(`${base}/_stats`)).json();
  return now.active === 0 && now.served >= SIZE && Date.now() - now.last > 400 ? null : undefined;
}

const child = spawn("node", [join(HERE, "race-server.mjs"), String(SIZE)], { stdio: ["ignore", "pipe", "inherit"] });
const base = await new Promise((resolve) => child.stdout.once("data", (data) => resolve(String(data).trim())));
const home = fs.mkdtempSync(join(tmpdir(), "race-"));
const dir = join(home, "files");
fs.mkdirSync(dir);

const only = list("only");
const tools = [];
for (const tool of TOOLS.filter((t) => !only.length || only.includes(t.id))) {
  if (!tool.has()) {
    console.log(`not here: ${tool.name}`);
    continue;
  }
  try {
    if ((await tool.start?.(home, dir)) === "TIMEOUT") throw new Error("it did not answer");
    tools.push(tool);
  } catch (error) {
    console.log(`would not start: ${tool.name} (${error.message})`);
  }
}

const chosen = list("scenes");
const results = {};
let count = 0;
for (const [id, scene] of Object.entries(SCENES).filter(([name, { mib }]) => (chosen.length ? chosen.includes(name) : !mib))) {
  if (scene.mib && scene.mib * MIB !== SIZE) throw new Error(`${id} wants --size ${scene.mib}`);
  results[id] = { about: scene.say, shaping: scene.q, tools: {} };
  const rows = results[id].tools;
  for (let round = 0; round < ROUNDS; round += 1) {
    for (let at = 0; at < tools.length; at += 1) {
      const tool = tools[(at + round) % tools.length];
      const row = (rows[tool.id] ??= { name: tool.name, asked: [], seconds: [], requests: [], peak: [], refused: [], sent: [], trouble: [] });
      await fetch(`${base}/_reset?${new URLSearchParams(scene.q)}`);
      const name = `race-${process.pid}-${(count += 1)}.bin`;
      const path = join(tool.window ? DOWNLOADS : dir, name);
      const began = performance.now();
      let wrong = await Promise.resolve(tool.run(`${base}/${name}`, dir, name, SIZE, home)).catch((error) => String(error));
      let ended = Date.now();
      let took = (performance.now() - began) / 1000;
      const seen = await (await fetch(`${base}/_stats`)).json();
      if (tool.early) {
        took -= (ended - seen.last) / 1000;
        ended = seen.last;
      }
      if (!wrong) {
        // A moment for an app that names the file before letting go of it.
        for (let tries = 0; tries < 20; tries += 1) {
          try {
            wrong = digest(fs.readFileSync(path)) === EXPECTED ? null : "WRONG BYTES";
            if (!wrong) break;
          } catch (error) {
            wrong = String(error.code ?? error);
          }
          await wait(100);
        }
      }
      if (wrong) row.trouble.push(String(wrong).slice(0, 160));
      else {
        if (!tool.window) row.asked.push(took);
        row.seconds.push((ended - seen.first) / 1000);
        row.requests.push(seen.requests);
        row.peak.push(seen.peak);
        row.refused.push(seen.refused);
        row.sent.push(seen.served / SIZE);
      }
      fs.rmSync(path, { force: true, maxRetries: 5 });
      await wait(150);
    }
  }
  console.log(`\n${id}: ${scene.say}`);
  for (const row of Object.values(rows).sort((a, b) => (median(a.seconds) ?? 1e9) - (median(b.seconds) ?? 1e9))) {
    const middle = median(row.seconds);
    console.log(
      `  ${row.name.padEnd(38)}` +
        (middle
          ? `${middle.toFixed(2).padStart(6)} s ${(SIZE / MB / middle).toFixed(1).padStart(7)} MB/s  ` +
            `(${Math.min(...row.seconds).toFixed(2)}-${Math.max(...row.seconds).toFixed(2)})  ` +
            `asked ${row.asked.length ? median(row.asked).toFixed(2) : "   -"}  ` +
            `${median(row.requests)} requests, ${median(row.peak)} at once, sent ${(median(row.sent) * 100).toFixed(0)}%`
          : "   never finished") +
        (row.trouble.length ? `  FAILED ${row.trouble.length}: ${row.trouble[0]}` : ""),
    );
  }
}

if (arg("json", "")) {
  const record = { measuredAt: new Date().toISOString(), sizeBytes: SIZE, rounds: ROUNDS, scenes: results };
  fs.writeFileSync(arg("json", ""), `${JSON.stringify(record, null, 1)}\n`);
}
for (const tool of tools) await tool.stop?.();
for (const one of helpers) one.kill();
child.kill();
await wait(500);
fs.rmSync(home, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
process.exit();
