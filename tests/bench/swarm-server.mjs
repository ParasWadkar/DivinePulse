// A swarm on this machine, made of peers that behave the way strangers do.
//
//   node swarm-server.mjs <scene>      (swarm.mjs starts it)
//
// Real swarms cannot be raced in: who is there, and how fast, is different
// every minute. Here every program meets the same peers doing the same things.
// Each peer has an address of its own (127.0.1.x), since clients will not
// talk to one address twice, and they are handed out by a tracker.
//
// What a peer can do:
//   bps     how fast it sends, in bytes a second
//   rtt     how far away it is, in milliseconds
//   turn    [on, off] in seconds: unchokes for so long, then chokes for so
//           long. What had been asked for when it chokes is thrown away,
//           as the protocol says and as everybody does.
//   after   does not unchoke for this many seconds
//   mute    answers everything except a request for data
//   has     the share of the pieces it has, chosen by its own number
//   trades  wants things itself, and unchokes whoever has sent it this many
//           bytes a second of late; anybody else for 10 s in every 60
//
// A scene may also have `up`, what the program being raced may send in bytes a
// second, and `web`, a web server with the same file, which the torrent names.

import { createHash } from "node:crypto";
import { createServer as createHttp } from "node:http";
import { createServer } from "node:net";

const MIB = 1048576;
const BLOCK = 16384;
const times = (n, peer) => Array.from({ length: n }, (_, i) => (typeof peer === "function" ? peer(i) : { ...peer }));

export const SCENES = {
  steady: {
    say: "8 peers, 1.5 MB/s each, 60 ms away", mib: 192,
    peers: times(8, { bps: 1.5e6, rtt: 60 }),
  },
  turns: {
    say: "20 peers, 600 KB/s each, who take turns: 8 s on, 12 s off", mib: 96,
    peers: times(20, (i) => ({ bps: 6e5, rtt: 80, turn: [8, 12], start: (i * 7) % 20 })),
  },
  patient: {
    say: "12 good peers who each keep you waiting 15 to 26 s first, and one slow one who does not", mib: 128,
    peers: [{ bps: 2e5, rtt: 60 }, ...times(12, (i) => ({ bps: 1e6, rtt: 60, after: 15 + i }))],
  },
  mixed: {
    say: "3 good peers, 12 slow ones and 5 who take requests and never answer", mib: 96,
    peers: [
      ...times(3, { bps: 2e6, rtt: 50 }),
      ...times(12, (i) => ({ bps: 15e3 + 5e3 * i, rtt: 150 })),
      ...times(5, { bps: 1e6, rtt: 100, mute: true }),
    ],
  },
  line: {
    say: "the same, and a line of 1.2 MB/s for all of them together", mib: 32, line: 1.2e6,
    peers: [
      ...times(3, { bps: 2e6, rtt: 50 }),
      ...times(12, (i) => ({ bps: 15e3 + 5e3 * i, rtt: 150 })),
      ...times(5, { bps: 1e6, rtt: 100, mute: true }),
    ],
  },
  trade: {
    say: "24 peers still fetching, who send 400 KB/s to whoever sends them 30 KB/s; 400 KB/s to send with", mib: 64, up: 4e5,
    peers: [
      ...times(24, (i) => ({ bps: 4e5, rtt: 60, has: 0.6, trades: 3e4, start: (i * 5) % 60 })),
      ...times(2, { bps: 1e5, rtt: 60 }),
    ],
  },
  web: {
    say: "3 peers of 300 KB/s, and a web server of 8 MB/s, 80 ms away", mib: 128,
    peers: times(3, { bps: 3e5, rtt: 60 }), web: { bps: 8e6, rtt: 80 },
  },
  crowd: {
    say: "260 peers who never send anything, and 10 of 400 KB/s", mib: 192,
    peers: times(270, (i) => (i % 27 === 13 ? { bps: 4e5, rtt: 60 } : { bps: 1e5, rtt: 60, after: 1e5 })),
  },
  far: {
    say: "3 quick peers a long way off: 40 MB/s each, 180 ms", mib: 768,
    peers: times(3, { bps: 40e6, rtt: 180 }),
  },
};

// The same bytes for everybody, made rather than read: piece n is a pattern
// that only piece n has.
const pieceLen = (mib) => (mib >= 512 ? 2 * MIB : mib >= 96 ? MIB : 256 * 1024);
function content(mib) {
  const len = pieceLen(mib);
  const count = (mib * MIB) / len;
  const base = Buffer.alloc(len + 4096);
  let x = 0x9e3779b9;
  for (let i = 0; i + 4 <= base.length; i += 4) {
    x ^= x << 13; x ^= x >>> 17; x ^= x << 5;
    base.writeInt32LE(x | 0, i);
  }
  const pieces = Array.from({ length: count }, (_, n) => {
    const piece = Buffer.from(base.subarray(0, len));
    for (let at = 0; at < len; at += BLOCK) piece.writeUInt32BE(n * 65536 + at / BLOCK, at);
    return piece;
  });
  return { len, count, pieces };
}

const ben = (v) =>
  Buffer.isBuffer(v) ? Buffer.concat([Buffer.from(`${v.length}:`), v])
  : typeof v === "string" ? ben(Buffer.from(v))
  : typeof v === "number" ? Buffer.from(`i${v}e`)
  : Array.isArray(v) ? Buffer.concat([Buffer.from("l"), ...v.map(ben), Buffer.from("e")])
  : Buffer.concat([Buffer.from("d"), ...Object.keys(v).sort().flatMap((k) => [ben(k), ben(v[k])]), Buffer.from("e")]);

/**
 * Lets `bps` bytes a second through, in the order asked.
 *
 * Timers here are up to 16 ms late, which at a block every 11 ms is most of
 * the time. What a late one cost is given back to the next.
 */
class Pipe {
  constructor(bps) { this.bps = bps; this.free = 0; }
  /** When `bytes` asked for now would be through, in ms. */
  take(bytes, now) {
    this.free = Math.max(this.free, now - 60) + (bytes / this.bps) * 1000;
    return this.free;
  }
}

export async function swarm(name, { port = 0 } = {}) {
  const scene = SCENES[name];
  const data = content(scene.mib);
  const info = {
    length: scene.mib * MIB, name: `swarm-${name}.bin`, "piece length": data.len, private: 1,
    pieces: Buffer.concat(data.pieces.map((p) => createHash("sha1").update(p).digest())),
  };
  const hash = createHash("sha1").update(ben(info)).digest();
  const line = scene.line ? new Pipe(scene.line) : undefined;
  const stats = { sent: 0, asked: 0, thrown: 0, connections: 0, taken: 0, web: 0 };
  const began = Date.now();
  const open = new Set();
  const servers = [];

  for (const [i, peer] of scene.peers.entries()) {
    const server = createServer((socket) => serve(socket, peer, i));
    const at = await new Promise((done, fail) => {
      server.once("error", fail);
      server.listen(0, `127.0.${1 + (i >> 7)}.${1 + (i & 127)}`, () => done(server.address().port));
    });
    servers.push(server);
    peer.at = [127, 0, 1 + (i >> 7), 1 + (i & 127), at >> 8, at & 255];
  }

  function serve(socket, peer, number) {
    socket.setNoDelay(true);
    open.add(socket);
    stats.connections++;
    const pipe = new Pipe(peer.bps);
    const timers = new Set();
    let queue = [], running = false, choked = true, hands = false, got = Buffer.alloc(0), alive = true;
    const later = (ms, what) => {
      const t = setTimeout(() => { timers.delete(t); if (alive) what(); }, ms);
      timers.add(t);
    };
    // Everything said arrives half a round trip later, and so does what was heard.
    const say = (buffer) => later(peer.rtt / 2, () => socket.write(buffer));
    const word = (id, body = Buffer.alloc(0)) => {
      const head = Buffer.alloc(5);
      head.writeUInt32BE(1 + body.length); head[4] = id;
      return Buffer.concat([head, body]);
    };
    const choke = (yes) => {
      choked = yes;
      if (yes) { stats.thrown += queue.length; queue = []; }
      say(word(yes ? 0 : 1));
    };
    // What it wants, out of what the other side says it has.
    const wants = new Set();
    let owed = 0, unchoked = false, recent = [];
    const ask = () => {
      while (unchoked && owed < 8 && wants.size) {
        const [next] = wants;
        wants.delete(next);
        const [piece, block] = next.split(":").map(Number);
        const body = Buffer.alloc(12);
        body.writeUInt32BE(piece, 0); body.writeUInt32BE(block * BLOCK, 4); body.writeUInt32BE(BLOCK, 8);
        owed++;
        say(word(6, body));
      }
    };
    const offered = (piece) => {
      if (!peer.trades || mine(piece)) return;
      if (!wants.size && !owed) say(word(2));
      for (let b = 0; b < data.len / BLOCK; b++) wants.add(`${piece}:${b}`);
      ask();
    };
    const trade = () => {
      const now = Date.now();
      recent = recent.filter((at) => now - at < 10000);
      const turn = ((now - began) / 1000 + peer.start) % 60 < 10;
      const pays = (recent.length * BLOCK) / 10 >= peer.trades;
      if ((pays || turn) === choked) choke(!choked);
      later(1000, trade);
    };
    const turns = () => {
      if (peer.trades) return trade();
      if (peer.after) return later(peer.after * 1000, () => choke(false));
      if (!peer.turn) return choke(false);
      const [on, off] = peer.turn;
      // By the swarm's clock, so that somebody new does not start a turn.
      const tick = () => {
        const at = ((Date.now() - began) / 1000 + (peer.start ?? 0)) % (on + off);
        const now = at < on;
        if (now === choked) choke(!now);
        later(((now ? on : on + off) - at) * 1000 + 5, tick);
      };
      tick();
    };
    const pump = () => {
      if (running) return;
      const next = queue.shift();
      if (!next) return;
      running = true;
      const now = Date.now();
      let due = pipe.take(next.len, now);
      if (line) due = Math.max(due, line.take(next.len, now));
      const go = () => {
        running = false;
        const head = Buffer.alloc(13);
        head.writeUInt32BE(9 + next.len); head[4] = 7;
        head.writeUInt32BE(next.piece, 5); head.writeUInt32BE(next.begin, 9);
        stats.sent += next.len;
        const block = data.pieces[next.piece].subarray(next.begin, next.begin + next.len);
        say(Buffer.concat([head, block]));
        pump();
      };
      const wait = due - now;
      if (wait < 2) setImmediate(() => alive && go());
      else later(wait, go);
    };
    const mine = (p) => !peer.has || ((p * 2654435761 + number * 40503) >>> 0) % 1000 < peer.has * 1000;
    const hear = (id, body) => {
      if (id === 6 && !choked) {
        stats.asked++;
        if (peer.mute) return;
        queue.push({ piece: body.readUInt32BE(0), begin: body.readUInt32BE(4), len: body.readUInt32BE(8) });
        pump();
      } else if (id === 8) {
        const [piece, begin] = [body.readUInt32BE(0), body.readUInt32BE(4)];
        queue = queue.filter((q) => q.piece !== piece || q.begin !== begin);
      } else if (id === 0) { unchoked = false; owed = 0; }
      else if (id === 1) { unchoked = true; ask(); }
      else if (id === 4) offered(body.readUInt32BE(0));
      else if (id === 5) for (let p = 0; p < data.count; p++) { if (body[p >> 3] & (0x80 >> (p & 7))) offered(p); }
      else if (id === 7) { stats.taken += body.length - 8; recent.push(Date.now()); owed = Math.max(0, owed - 1); ask(); }
    };
    socket.on("data", (chunk) => {
      got = got.length ? Buffer.concat([got, chunk]) : chunk;
      if (!hands) {
        if (got.length < 68) return;
        hands = true;
        if (!got.subarray(28, 48).equals(hash)) return socket.destroy();
        got = got.subarray(68);
        const id = Buffer.from(`-SW0001-${String(number).padStart(12, "0")}`);
        const bits = Buffer.alloc(Math.ceil(data.count / 8));
        for (let p = 0; p < data.count; p++) {
          if (mine(p)) bits[p >> 3] |= 0x80 >> (p & 7);
        }
        // Says how many requests it will hold, as nearly everybody does.
        const reserved = Buffer.alloc(8);
        reserved[5] = 0x10;
        const extended = word(20, Buffer.concat([Buffer.from([0]), ben({ m: {}, reqq: 500, v: "swarm" })]));
        say(Buffer.concat([Buffer.from("\x13BitTorrent protocol"), reserved, hash, id, extended, word(5, bits)]));
        turns();
      }
      while (got.length >= 4) {
        const len = got.readUInt32BE(0);
        if (got.length < 4 + len) break;
        const [id, body] = [got[4], Buffer.from(got.subarray(5, 4 + len))];
        got = got.subarray(4 + len);
        if (len) later(peer.rtt / 2, () => hear(id, body));
      }
    });
    const gone = () => { alive = false; open.delete(socket); timers.forEach(clearTimeout); };
    socket.on("error", gone);
    socket.on("close", gone);
  }

  const tracker = createHttp((req, res) => {
    if (req.url.startsWith("/announce")) {
      return res.end(ben({ interval: 1800, peers: Buffer.from(scene.peers.flatMap((p) => p.at)) }));
    }
    res.end(JSON.stringify(stats));
  });
  await new Promise((done) => tracker.listen(port, "127.0.0.1", done));
  servers.push(tracker);
  // One file, in parts, at one speed for everybody asking.
  const webPipe = scene.web && new Pipe(scene.web.bps);
  const web = scene.web && createHttp(async (req, res) => {
    const [, from, to] = /bytes=(\d+)-(\d+)/.exec(req.headers.range ?? "") ?? [];
    if (from === undefined) return res.writeHead(416).end();
    await new Promise((done) => setTimeout(done, scene.web.rtt));
    const gone = new Promise((done) => res.once("close", done));
    const end = Math.min(Number(to) + 1, info.length);
    res.writeHead(206, { "content-length": end - from, "content-range": `bytes ${from}-${end - 1}/${info.length}` });
    for (let at = Number(from); at < end && !res.destroyed;) {
      const piece = Math.floor(at / data.len), begin = at % data.len;
      const part = data.pieces[piece].subarray(begin, Math.min(begin + 65536, data.len, begin + end - at));
      const now = Date.now();
      const due = webPipe.take(part.length, now);
      if (due - now > 2) await new Promise((done) => setTimeout(done, due - now));
      stats.sent += part.length; stats.web += part.length;
      if (!res.write(part)) await Promise.race([new Promise((done) => res.once("drain", done)), gone]);
      at += part.length;
    }
    res.end();
  });
  if (web) {
    await new Promise((done) => web.listen(0, "127.0.0.1", done));
    servers.push(web);
  }
  const torrent = ben({ ...(web && { "url-list": `http://127.0.0.1:${web.address().port}/file.bin` }), announce: `http://127.0.0.1:${tracker.address().port}/announce`, info });
  return {
    torrent, hash: hash.toString("hex"), stats, scene, size: info.length,
    async check(file) {
      const { open: openFile } = await import("node:fs/promises");
      const handle = await openFile(file);
      const buffer = Buffer.alloc(data.len);
      for (let n = 0; n < data.count; n++) {
        await handle.read(buffer, 0, data.len, n * data.len);
        if (!buffer.equals(data.pieces[n])) { await handle.close(); return false; }
      }
      await handle.close();
      return true;
    },
    close() { open.forEach((s) => s.destroy()); servers.forEach((s) => s.close()); tracker.closeAllConnections(); web?.closeAllConnections(); },
  };
}
