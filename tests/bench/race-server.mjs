// A server that behaves the ways real ones do, including badly.
//
// bench-server.mjs shapes bandwidth and nothing else, so it only ever asks a
// downloader how many connections it opens. What separates good ones on a
// real line is what they do when a connection turns out slow, or dies without
// saying so, or the server will not take any more of them. Each of those is a
// scenario here, chosen per run with /_reset?trouble=...&bps=...
//
// Shaping is paced by the clock rather than by counting timer ticks. Windows
// timers run late, and bench-server's "8 MB/s" is about 5 because of it.

import { createServer } from "node:http";

const SIZE = Number(process.argv[2] ?? 64 * 1048576);
const SMALL = 1 << 20;
const TICK_MS = 10;

export function byteAt(offset) {
  let x = (offset + 0x9e3779b9) | 0;
  x = Math.imul(x ^ (x >>> 16), 0x85ebca6b);
  x = Math.imul(x ^ (x >>> 13), 0xc2b2ae35);
  x = x ^ (x >>> 16);
  return x & 0xff;
}

const CONTENT = Buffer.allocUnsafe(SIZE);
for (let i = 0; i < SIZE; i += 1) CONTENT[i] = byteAt(i);

/** What this run is like. Set by /_reset, read by every request after it. */
let rules = { trouble: "none", bps: 0, total: 0, rtt: 0, limit: 0, every: 0, slow: 0, cut: 0, curt: false };
let stats;
let bucket;
/** Bumped by a reset, so a response left over from the last run counts for nothing. */
let era = 0;

function reset(query) {
  rules = {
    trouble: query.get("trouble") ?? "none",
    bps: Number(query.get("bps") ?? 0),
    total: Number(query.get("total") ?? 0),
    rtt: Number(query.get("rtt") ?? 0),
    limit: Number(query.get("limit") ?? 0),
    // Every `every`th request of any kind crawls at `slow`, or is cut off after
    // `cut` bytes, and a refusal says nothing about when to ask again (`curt`).
    // These are another project's rules, so that its numbers mean something
    // here: see "Against IDM" in docs/speed-report.md.
    every: Number(query.get("every") ?? 0),
    slow: Number(query.get("slow") ?? 0),
    cut: Number(query.get("cut") ?? 0),
    curt: query.has("curt"),
  };
  stats = { requests: 0, refused: 0, active: 0, peak: 0, served: 0, first: 0, last: 0, agents: {} };
  bucket = { tokens: 0, at: performance.now() };
  era += 1;
}
reset(new URLSearchParams());

function parseRange(header, total) {
  const match = /^bytes=(\d*)-(\d*)$/.exec((header ?? "").trim());
  if (!match || (match[1] === "" && match[2] === "")) return null;
  if (match[1] === "") return { start: Math.max(0, total - Number(match[2])), end: total };
  const start = Number(match[1]);
  const end = match[2] === "" ? total : Math.min(total, Number(match[2]) + 1);
  return start >= total || end <= start ? "bad" : { start, end };
}

/** Bytes this connection may send now, from the one bucket they all share. */
function fromBucket(want) {
  const now = performance.now();
  // A tenth of a second of burst: enough to be smooth, too little to hand a
  // short download a head start.
  bucket.tokens = Math.min(bucket.tokens + ((now - bucket.at) / 1000) * rules.total, rules.total / 10);
  bucket.at = now;
  const given = Math.min(want, Math.floor(bucket.tokens));
  bucket.tokens -= given;
  return given;
}

/**
 * Sends the way TCP does through a line that throws away what it has no room
 * for, instead of queueing it: hostels, offices and phone networks ration
 * people like that. `total` is the ration.
 *
 * Only a model, and a plain one: a window per connection that doubles, then
 * creeps; halved when something is lost; and a wait that doubles when too
 * little got through to notice the loss any other way. That last part is what
 * hurts many small connections and spares one large one.
 */
function policed({ start, end, response, mine, over }) {
  const SEGMENT = 1460;
  const round = Math.max(rules.rtt, 20);
  let offset = start;
  let window = 10;
  let calm = Infinity;
  let wait = 300;
  setTimeout(turn, 0);
  function turn() {
    if (over()) return;
    const tried = Math.min(window, Math.ceil((end - offset) / SEGMENT));
    const through = Math.floor(fromBucket(tried * SEGMENT) / SEGMENT);
    if (through > 0) {
      const next = Math.min(end, offset + through * SEGMENT);
      response.write(CONTENT.subarray(offset, next));
      mine.served += next - offset;
      mine.last = Date.now();
      offset = next;
    }
    if (offset >= end) {
      response.end();
      return;
    }
    let pause = round * (0.9 + Math.random() * 0.2);
    if (through === tried) {
      window = window < calm ? window * 2 : window + 1;
      wait = 300;
    } else if (through >= 3) {
      calm = window = Math.max(2, Math.floor(window / 2));
    } else {
      calm = Math.max(2, Math.floor(window / 2));
      window = 1;
      mine.waits = (mine.waits ?? 0) + 1;
      pause = wait;
      wait = Math.min(wait * 2, 10_000);
    }
    setTimeout(turn, pause);
  }
}

const server = createServer((request, response) => {
  const url = new URL(request.url, "http://x");
  if (url.pathname === "/_reset") {
    reset(url.searchParams);
    return response.end("ok");
  }
  if (url.pathname === "/_stats") return response.end(JSON.stringify(stats));

  const born = era;
  const mine = stats;
  mine.requests += 1;
  mine.first ||= Date.now();
  const agent = request.headers["user-agent"] ?? "none";
  mine.agents[agent] = (mine.agents[agent] ?? 0) + 1;

  const size = url.pathname.startsWith("/small/") ? SMALL : SIZE;
  const base = {
    "Accept-Ranges": "bytes",
    "Content-Type": "application/octet-stream",
    ETag: `"race-${size}"`,
    "Last-Modified": "Wed, 01 Jan 2020 00:00:00 GMT",
  };

  if (rules.limit && mine.active >= rules.limit) {
    mine.refused += 1;
    response.writeHead(503, { "Content-Length": "0", ...(rules.curt ? {} : { "Retry-After": "1" }) });
    return response.end();
  }
  const range = parseRange(request.headers.range, size);
  if (range === "bad") {
    response.writeHead(416, { "Content-Range": `bytes */${size}`, "Content-Length": "0" });
    return response.end();
  }
  const { start, end } = range ?? { start: 0, end: size };
  const headers = { ...base, "Content-Length": String(end - start) };
  if (range) headers["Content-Range"] = `bytes ${start}-${end - 1}/${size}`;

  if (request.method === "HEAD") {
    setTimeout(() => response.writeHead(range ? 206 : 200, headers).end(), rules.rtt);
    return undefined;
  }

  mine.active += 1;
  mine.peak = Math.max(mine.peak, mine.active);
  // Only requests for real work take a turn at being the bad one. Otherwise a
  // downloader's one-byte probe would use up the bad luck, and one that asks
  // no such question would get more of it.
  const real = end - start > 65536;
  const turn = real ? (mine.turns = (mine.turns ?? 0) + 1) : 0;
  const slow = rules.trouble === "uneven" && real && turn % 4 === 2;
  const dies = rules.trouble === "stall" && real && turn % 4 === 2;
  const theirs = rules.every > 0 && mine.requests % rules.every === 0;
  const bps = theirs && rules.slow ? rules.slow : slow ? rules.bps / 10 : rules.bps;
  const cut = theirs && rules.cut ? start + rules.cut : Infinity;

  let offset = start;
  let timer = null;
  let done = false;
  const finish = () => {
    if (done) return;
    done = true;
    clearTimeout(timer);
    clearInterval(timer);
    mine.active -= 1;
  };
  response.on("close", finish);
  response.on("finish", finish);

  timer = setTimeout(() => {
    if (done) return;
    response.writeHead(range ? 206 : 200, headers);
    if (rules.trouble === "policed") {
      policed({ start, end, response, mine, over: () => done || born !== era });
      return;
    }
    const began = performance.now();
    const push = () => {
      if (done || born !== era) return finish();
      // A second of data and then silence, with the connection left open: no
      // error, no close, nothing for the other end to notice but the quiet.
      const cap = Math.min(end, cut, dies ? start + rules.bps : end);
      let want = cap - offset;
      if (bps) want = Math.min(want, Math.floor(((performance.now() - began) / 1000) * bps) - (offset - start));
      if (rules.total && want > 0) want = fromBucket(Math.min(want, 262144));
      if (want > 0) {
        response.write(CONTENT.subarray(offset, offset + want));
        offset += want;
        mine.served += want;
        mine.last = Date.now();
      }
      if (offset >= end) response.end();
      // Sent first, then cut off: what was sent does arrive.
      else if (offset >= cut) response.socket?.end();
      return undefined;
    };
    if (bps || rules.total) {
      timer = setInterval(push, TICK_MS);
      push();
    } else {
      push();
    }
  }, rules.rtt);
  return undefined;
});

server.keepAliveTimeout = 30_000;
server.listen(0, "127.0.0.1", () => console.log(`http://127.0.0.1:${server.address().port}`));
