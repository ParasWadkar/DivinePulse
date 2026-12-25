// Checks that a failed download stays on the Downloads list, and that the
// window and the engine agree about which failures a new address would fix.
//
// Reads the real predicate out of app/ui/app.js and runs it, the way
// state-label.mjs and duration.mjs do, so this tests what ships rather than
// a copy of it.
//
// The case that prompted it: a download whose address had changed vanished
// from the Downloads tab the instant it failed. Everything needed to deal
// with it was already on the card -- the error line and the New link button
// -- and the card was the one thing taken away. Three places in the app had
// grown apologies for that, so the filter is the thing worth pinning down.
//
// The second half is a drift guard. The window decides whether to make New
// link the wanted action by matching `job.error_kind` against a list of
// codes, and the engine has the same list in `Kind::wants_new_url`. Two
// copies of one fact, in two languages, neither able to see the other: a
// kind added to one and not the other is a button that silently stops being
// offered, or is offered on a full disk. So they are compared here.
//
//   node failed-card.mjs

import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");
const app = readFileSync(join(REPO, "app", "ui", "app.js"), "utf8");
const failure = readFileSync(
  join(REPO, "crates", "idm-engine", "src", "failure.rs"),
  "utf8",
);

let failures = 0;
function check(ok, said) {
  console.log(`  ${ok ? "PASS" : "FAIL"}  ${said}`);
  if (!ok) failures += 1;
}

/** Lifts one declaration out of a source file by its opening text. */
function extract(source, opener, closer, what) {
  const start = source.indexOf(opener);
  if (start < 0) {
    console.error(`${opener} not found in ${what}`);
    process.exit(1);
  }
  const end = source.indexOf(closer, start + opener.length);
  if (end < 0) {
    console.error(`${opener} is not closed in ${what}`);
    process.exit(1);
  }
  return source.slice(start, end + closer.length);
}

// ------------------------------------------------- what stays on the list

console.log("working()\n");

const settled = extract(app, "const settled = (job) =>", ";", "app.js");
const working = extract(app, "const working = (job) =>", ";", "app.js");
const stays = new Function(`${settled}\n${working}\nreturn working;`)();

check(stays({ state: "failed" }) === true, "a failed download stays on the list");
check(stays({ state: "running" }) === true, "a running one stays");
check(stays({ state: "queued" }) === true, "so does one waiting for a slot");
check(stays({ state: "paused" }) === true, "and one stopped for lunch");
check(stays({ state: "reconnecting" }) === true, "and one waiting for the network");
check(
  stays({ state: "cancelled" }) === false,
  "a cancelled one goes: the decision was made and is done being looked at",
);
check(
  stays({ state: "completed" }) === false,
  "a finished one goes to the strip below and to History",
);
check(
  stays({ state: "completed", torrent: { seeding: true } }) === true,
  "unless it is still giving its bytes away",
);

// The row has to be able to leave, or the list fills with read failures and
// the only way out is Cancel -- which deletes the file and records the wrong
// outcome. `working` alone cannot express that, so the list filter consults
// a set beside it, and this is the line that would be lost if somebody
// shortened the filter back to `.filter(working)`.
console.log("\nthe way out\n");

const DISMISSED = "jobs.filter((job) => working(job) && !dismissed.has(job.id))";
check(
  app.includes(DISMISSED),
  "the list filter honours the dismissed set, not `working` alone",
);
check(
  app.includes("const dismissed = new Set()"),
  "the dismissed set is window state, declared in app.js",
);
check(
  app.includes('invoke("dismiss_job", { id: job.id })'),
  "the engine is told, or the row would be back after a restart",
);
check(
  /if \(!failing\.has\(id\)\) dismissed\.delete\(id\)/.test(app),
  "an id that is no longer failing is dropped, so a retry brings the row back",
);

// -------------------------------------- the two copies of one failure list

console.log("\nNEEDS_NEW_LINK vs Kind::wants_new_url\n");

// Variant name to the dotted code it is written down as.
const codes = new Map();
const codeFn = extract(failure, "pub fn code(self) -> &'static str {", "\n    }", "failure.rs");
for (const [, variant, code] of codeFn.matchAll(/Self::(\w+) => "([^"]+)"/g)) {
  codes.set(variant, code);
}
check(codes.size > 10, `code() maps ${codes.size} kinds to codes`);

const wantsFn = extract(failure, "pub fn wants_new_url(self) -> bool {", "\n    }", "failure.rs");
const engineSide = new Set();
for (const [, variant] of wantsFn.matchAll(/Self::(\w+)/g)) {
  const code = codes.get(variant);
  if (!code) {
    console.error(`wants_new_url names Kind::${variant}, which code() does not list`);
    process.exit(1);
  }
  engineSide.add(code);
}
check(engineSide.size > 0, `the engine asks for a new address on ${engineSide.size} kinds`);

const windowLine = extract(app, "const NEEDS_NEW_LINK = new Set([", ");", "app.js");
const windowSide = new Set([...windowLine.matchAll(/"([^"]+)"/g)].map(([, code]) => code));
check(windowSide.size > 0, `the window makes New link the wanted action on ${windowSide.size}`);

for (const code of engineSide) {
  check(windowSide.has(code), `${code}: the engine says so and the window agrees`);
}
for (const code of windowSide) {
  check(engineSide.has(code), `${code}: the window says so and the engine agrees`);
}

console.log(`\nfailed-card: ${failures === 0 ? "PASS" : `FAIL (${failures})`}`);
process.exit(failures === 0 ? 0 : 1);
