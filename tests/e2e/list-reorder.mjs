// Checks where a dragged download lands.
//
// Two small functions decide it, and they are read out of app/ui/app.js and
// run, so this tests what ships. The rest of a drag is events and pixels,
// and is looked at in tests/ui-harness.
//
// The case worth guarding: `reordered` takes the row out before putting it
// back, so a place worked out with the row still counted is one too far for
// every drag downwards and right for every drag up. It looks correct until
// somebody drags the other way.
//
//   node list-reorder.mjs

import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");
const source = readFileSync(join(REPO, "app", "ui", "app.js"), "utf8");

function lift(name) {
  const start = source.indexOf(`function ${name}(`);
  if (start < 0) {
    console.error(`${name}() not found in app.js`);
    process.exit(1);
  }
  const end = source.indexOf("\n}\n", start) + 3;
  return new Function(`${source.slice(start, end)}\nreturn ${name};`)();
}
const insertionIndex = lift("insertionIndex");
const reordered = lift("reordered");

let failures = 0;
function expect(what, got, wanted) {
  const ok = JSON.stringify(got) === JSON.stringify(wanted);
  console.log(`  ${ok ? "PASS" : "FAIL"}  ${what}${ok ? "" : ` -- got ${JSON.stringify(got)}, wanted ${JSON.stringify(wanted)}`}`);
  if (!ok) failures += 1;
}

const ROWS = ["a", "b", "c", "d"];
const HEIGHT = 100;

/** Carries the row at `from` until its own middle is at `y`. */
function drag(from, y) {
  const middles = ROWS.map((_, at) => at * HEIGHT + HEIGHT / 2);
  // As the window does: the row in hand is not one of those it passes.
  const others = middles.filter((_, at) => at !== from);
  return reordered(ROWS, from, insertionIndex(others, y)).join("");
}

console.log("dragging a download\n");
expect("put back where it was", drag(1, 150), "abcd");
expect("a nudge changes nothing", drag(1, 170), "abcd");
expect("down one", drag(0, 160), "bacd");
expect("up one", drag(1, 40), "bacd");
expect("down to the end", drag(0, 9999), "bcda");
expect("up to the start", drag(3, -9999), "dabc");
expect("down two", drag(0, 260), "bcad");
expect("up two", drag(3, 140), "adbc");
expect("the list it was given is left alone", ROWS.join(""), "abcd");

// Nothing is lost or said twice, whichever row goes wherever.
let whole = true;
for (let from = 0; from < ROWS.length; from += 1) {
  for (let y = -50; y <= 450; y += 10) {
    if ([...drag(from, y)].sort().join("") !== "abcd") whole = false;
  }
}
expect("every drag keeps every row", whole, true);

// The window has to send the order it is showing, or the engine starts the
// downloads in another one.
expect(
  "the window tells the engine",
  /invoke\("reorder_jobs", \{ order: ids \}\)/.test(source),
  true,
);

console.log(failures === 0 ? "\nlist-reorder: PASS" : `\nlist-reorder: ${failures} FAILED`);
process.exit(failures === 0 ? 0 : 1);
