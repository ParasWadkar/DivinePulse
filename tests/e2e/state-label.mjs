// Checks what the window calls a download's state.
//
// Reads the real functions out of app/ui/app.js and runs them, the same way
// duration.mjs does, so this tests what ships rather than a copy of it.
//
// The case that prompted it: five torrents came back from a restart with
// every byte already on disk, and each one sat under a full progress bar
// labelled "Queued". Both halves were true -- the bytes were there, and the
// job was waiting for a slot -- and together they read as a download that
// had stalled at the finish line. `restore_interrupted` sets a restored
// job's state from `resume_on_start` alone and never looks at what is on
// disk, so there is no word from the engine to use here; the window works it
// out from the two numbers it is already drawing.
//
//   node state-label.mjs

import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");
const source = readFileSync(join(REPO, "app", "ui", "app.js"), "utf8");

/** Lifts one declaration out of app.js by its opening text. */
function extract(opener, closer) {
  const start = source.indexOf(opener);
  if (start < 0) {
    console.error(`${opener} not found in app.js`);
    process.exit(1);
  }
  return source.slice(start, source.indexOf(closer, start) + closer.length);
}

const hasEveryByte = extract("const hasEveryByte = (job) =>", ";");
const duration = extract("function duration(seconds) {", "\n}\n");
const stateLabel = extract("function stateLabel(job) {", "\n}\n");
const label = new Function(`${hasEveryByte}\n${duration}\n${stateLabel}\nreturn stateLabel;`)();

let failures = 0;
function expect(job, wanted, why = "") {
  const got = label(job);
  const ok = got === wanted;
  console.log(
    `  ${ok ? "PASS" : "FAIL"}  ${got.padEnd(30)}${ok ? "" : `(wanted ${wanted}) `}${why}`,
  );
  if (!ok) failures += 1;
}

console.log("stateLabel()\n");

// The plain states, unchanged. One state, one name.
expect({ state: "running", downloaded: 1, total: 10 }, "Running");
expect({ state: "queued", downloaded: 0, total: 10 }, "Queued");
expect({ state: "paused", downloaded: 5, total: 10 }, "Paused");
expect({ state: "completed", downloaded: 10, total: 10 }, "Finished", "never “Complete”");
expect({ state: "failed", downloaded: 1, total: 10 }, "Failed");
expect({ state: "paused", downloaded: 0, already: {} }, "Already downloaded", "nobody paused it");
expect({ state: "cancelled", downloaded: 1, total: 10 }, "Cancelled");
expect({ state: "reconnecting", retry_in_secs: 7 }, "Reconnecting in 7s");
expect({ state: "reconnecting", retry_in_secs: 300 }, "Reconnecting in 5m 0s", "a busy server");
expect({ state: "reconnecting" }, "Reconnecting", "no countdown to report");

// The bug this file exists for.
expect(
  { state: "queued", downloaded: 1_553_000_000, total: 1_553_000_000 },
  "Waiting to be checked",
  "restored with every byte already here",
);
expect(
  { state: "running", downloaded: 1_553_000_000, total: 1_553_000_000 },
  "Checking",
  "nothing left to fetch, so it is not downloading",
);

// And the ways it must not fire.
expect(
  { state: "queued", downloaded: 0, total: 0 },
  "Queued",
  "an unknown total is not a finished one",
);
expect(
  { state: "queued", downloaded: 0, total: null },
  "Queued",
  "a magnet before its metadata lands",
);
expect(
  { state: "paused", downloaded: 10, total: 10 },
  "Paused",
  "paused is a decision somebody made; it is not checking anything",
);
expect(
  { state: "completed", downloaded: 10, total: 10 },
  "Finished",
  "a finished download is not still being checked",
);

// The torrent fields win, because they describe what it is doing now.
expect(
  { state: "running", downloaded: 0, total: 10, torrent: { choosing: true } },
  "Waiting to be told which files",
);
expect(
  { state: "completed", downloaded: 10, total: 10, torrent: { seeding: true } },
  "Seeding",
  "every byte is here, and it is giving them away rather than checking them",
);

console.log(`\nstate-label: ${failures === 0 ? "PASS" : `FAIL (${failures})`}`);
process.exit(failures === 0 ? 0 : 1);
