// A window with something in it, for looking at.
//
// Paste into the console of the harness (see serve.mjs), or fetch and run it:
//
//   await import("/harness/scenario.js")
//
// It stands in for the engine: figures move, an order that is set is kept,
// and choosing files changes what the torrent says it is fetching. Nothing
// here is a test by itself.

const GB = 1024 ** 3;
const MB = 1024 ** 2;
const snapshot = window.__REPLIES__.snapshot;

const job = (id, filename, state, rest = {}) => ({
  id,
  url: `https://files.example.invalid/${encodeURIComponent(filename)}`,
  filename,
  output_dir: "D:\\Downloads",
  state,
  downloaded: 0,
  bytes_per_sec: 0,
  connections: 0,
  speed_limit: 0,
  position: id,
  ...rest,
});

const files = [
  ["Season 1/01 - The Beginning.mkv", 1.4 * GB, 1.4 * GB],
  ["Season 1/02 - The Middle.mkv", 1.3 * GB, 0.6 * GB],
  ["Season 1/03 - The End.mkv", 1.5 * GB, 0],
  ["Extras/Sample.mkv", 60 * MB, 0],
  ["Extras/Cover.jpg", 2 * MB, 2 * MB],
].map(([path, length, downloaded], index) => ({
  index,
  path,
  length,
  downloaded,
  padding: false,
  chosen: true,
}));

const swarm = {
  uploaded: 40 * MB,
  upload_bytes_per_sec: 0.4 * MB,
  seeders: 9,
  leechers: 4,
  known: 143,
  connecting: 3,
  seeding: false,
  choosing: false,
};

snapshot.jobs = [
  job(1, "ubuntu-24.04.1-desktop-amd64.iso", "running", {
    downloaded: 2.1 * GB,
    total: 5.8 * GB,
    bytes_per_sec: 41 * MB,
    connections: 8,
  }),
  job(2, "A.Show.S01.1080p", "running", {
    url: "magnet:?xt=urn:btih:a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
    downloaded: 2 * GB,
    total: 4.3 * GB,
    bytes_per_sec: 6 * MB,
    connections: 13,
    torrent: { ...swarm, file_count: files.length, eta_secs: 402 },
  }),
  job(3, "stream-with-no-length.mp4", "running", {
    downloaded: 88 * MB,
    bytes_per_sec: 2 * MB,
    connections: 1,
  }),
  job(4, "Cities.Skylines.II.rar", "failed", {
    downloaded: 4 * GB,
    total: 12 * GB,
    error: "The server no longer has that file. The address has probably changed.",
    error_kind: "http.not_found",
  }),
  job(5, "archive-backup-2024.7z", "queued", { total: 700 * MB }),
  job(6, "lecture-notes.pdf", "queued", { total: 3 * MB }),
  job(7, "installer.exe", "completed", { downloaded: 90 * MB, total: 90 * MB }),
];
snapshot.settings.torrent_port = 51413;
snapshot.torrent_port = 60211;
snapshot.torrent_reached = true;

const emit = () => window.__EMIT__("snapshot", structuredClone(snapshot));
const find = (id) => snapshot.jobs.find((one) => one.id === id);
let inOrder = null;

const details = () => ({
  folder: "D:\\Downloads\\Video\\A.Show.S01.1080p",
  files: structuredClone(files),
  files_measured: true,
  in_order: inOrder ?? undefined,
  peers: [
    { address: "203.0.113.9:51413", client: "qBittorrent/5.2.3", transport: "tcp", fetched: 900 * MB, uploaded: 4 * MB, incoming: true },
    { address: "198.51.100.20:6881", client: "Transmission 4.0.6", transport: "uTP", fetched: 420 * MB, uploaded: 30 * MB, incoming: false },
    { address: "[2001:db8::7]:6881", transport: "tcp", fetched: 0, uploaded: 0, incoming: false },
  ],
  trackers: ["https://tracker.example.org", "udp://open.example.net:6969"],
});

Object.assign(window.__REPLIES__, {
  snapshot: () => structuredClone(snapshot),
  torrent_details: details,
  fetch_in_order: ({ file }) => ((inOrder = file), details()),
  choose_torrent_files: ({ id, files: chosen }) => {
    for (const file of files) file.chosen = chosen.includes(file.index);
    const torrent = find(id)?.torrent;
    if (torrent) torrent.choosing = false;
  },
  reorder_jobs: ({ order }) => order.forEach((id, at) => (find(id).position = at)),
  pause_job: ({ id }) => (find(id).state = "paused"),
  resume_job: ({ id }) => (find(id).state = "queued"),
  cancel_job: ({ id }) => (find(id).state = "cancelled"),
  dismiss_job: ({ id }) => {
    snapshot.jobs = snapshot.jobs.filter((one) => one.id !== id);
  },
});

window.scenario = { snapshot, emit, find, files, job, GB, MB };
clearInterval(window.__TICK__);
window.__TICK__ = setInterval(() => {
  for (const one of snapshot.jobs) {
    if (one.state !== "running") continue;
    one.bytes_per_sec *= 0.9 + Math.random() * 0.2;
    one.downloaded = Math.min(one.downloaded + one.bytes_per_sec / 2, one.total ?? Infinity);
  }
  emit();
}, 500);
emit();
