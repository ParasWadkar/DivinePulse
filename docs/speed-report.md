# Speed report: DivinePulse against the other download managers

All eight programs were raced on 25 and 26 December 2026. Three fixes came out
of that, and DivinePulse was raced again with them on 30 December. The reasons
behind the numbers are in [speed-research.md](speed-research.md). Raw results:
[the first race](../tests/bench/results/race-2026-12-25) and
[the second](../tests/bench/results/race-2026-12-30).

## The short answer

With the three fixes, DivinePulse has the best time of the eight programs in
four of the seven scenes, two of which it used to lose badly:

- **One slow connection:** 2.7 s, down from 10.6 s. The best rival took 3.0 s.
- **A connection that goes silent:** 1.8 s, down from 38.5 s, and the command
  line now finishes too. The best rival took 6.8 s.
- **A server that refuses extra connections:** 4.5 s, down from 21.2 s. That is
  about 3% behind the best, Neat, at 4.4 s.
- **Servers that behave:** as fast as before.

It is about 2% behind on a limit shared by all connections, where a single plain
connection wins. With no limits at all, on the same PC, that wins too, and Gopeed
and AB DM were also slightly ahead of us there.

The fixes are in 0.7.1. Version 0.7.0 has none of them. A fourth change, for small
files, is built but in no release yet: see [Smaller files](#smaller-files).

## Results

Seconds to fetch one 64 MiB file. Lower is better, best in bold. Every file was
checked byte for byte. The rivals' times are from the first race and were not
taken again, so small gaps between them and the first column mean little.

| Server | DivinePulse, fixed | DivinePulse 0.7.0 | Gopeed 2.0.0 | aria2, tuned | FDM 6 | AB DM 1.12 | Neat 1.4 | Ghost 4.7.1 | Surge 0.13.1 | aria2, default | One connection |
|---|---|---|---|---|---|---|---|---|---|---|---|
| Each connection capped | **1.23** | **1.21** | 1.27 | 1.27 | 2.07 | 2.21 | 2.28 | 2.33 | 2.56 | 16.89 | 16.84 |
| One limit shared by all | 4.25 | 4.42 | 4.46 | 4.37 | 4.62 | 4.70 | 4.40 | 4.41 | 4.56 | 4.20 | **4.17** |
| Far away (250 ms) | **1.65** | **1.63** | 2.37 | 1.71 | 3.71 | 2.64 | 2.92 | 2.98 | 3.02 | 17.12 | 17.05 |
| One connection in four is slow | **2.65** | 10.63 | 6.14 | 3.95 | 2.97 | 6.93 | 4.06 | 4.08 | 12.32 | 16.88 | 16.83 |
| Refuses more than 4 connections | 4.51 | 21.22 | 9.73 | 4.45 | 4.58 | 5.49 | **4.37** | 4.47 | 4.80 | 16.88 | 16.84 |
| One connection in four goes silent | **1.79** | 38.47 | 17.32 | 41.05 | never | 12.34 | 20.11 | 36.44 | 6.82 | 16.84 | 16.83 |
| No limits, same PC | 0.17 | 0.14 | 0.13 | 0.21 | 0.17 | 0.13 | 0.20 | 0.27 | 0.27 | 0.27 | **0.09** |

"Never" means not finished after 45 s.

### A larger file

256 MiB, old and new in the same sitting, in seconds.

| Server | 0.7.0 | Fixed |
|---|---|---|
| Each connection capped | 4.55 | 4.40 |
| One limit shared by all | 17.19 | 16.82 |
| Far away (250 ms) | 5.08 | 5.06 |
| One connection in four is slow | 23.66 | **8.74** |
| Refuses more than 4 connections | 72.08 | **17.40** |
| One connection in four goes silent | 44.48 | **6.75** |
| No limits, same PC | 0.48 | 0.44 |

The rivals were not raced at this size.

### Smaller files

The fourth change makes the server's first reply the first piece of the file.
Before it, that reply was only used to learn about the file. Seconds, 0.7.1
against the same code with the change:

| Server | 1 MiB, 0.7.1 | 1 MiB, changed | 16 MiB, 0.7.1 | 16 MiB, changed |
|---|---|---|---|---|
| Each connection capped | 0.38 | **0.33** | 0.42 | 0.41 |
| One limit shared by all | 0.15 | **0.10** | 1.09 | 1.08 |
| Far away (250 ms) | 0.82 | **0.55** | 0.85 | 0.85 |
| No limits, same PC | 0.04 | 0.04 | 0.09 | 0.07 |

- **Files up to 4 MiB take one request instead of two**, which saves one round
  trip. The farther the server, the more that is worth.
- **Larger files take the same time as before**, at 16, 64 and 256 MiB.
- **It can cost data.** With no limits, a 16 MiB file had 19% more sent than it
  holds, because the server was ahead of us when we stopped it. In the other
  scenes, and from 64 MiB up, there was next to none.

The rivals were not raced at these sizes either.

Torrents were compared separately: qBittorrent was about 16% ahead. See
[the benchmark notes](../tests/bench/results/README.md).

## How it was measured

- A local server (`tests/bench/race-server.mjs`) that misbehaves in one chosen
  way at a time, so every program met the same trouble.
- The clock runs from the first request the server sees to the finished file.
  This leaves out start-up time and clicking, which would punish programs that
  only have a window. AB DM claims its full file size at the start, so its clock
  stops at the last byte sent.
- Default settings. aria2 is listed twice, because its default is one connection
  per server.
- First race: medians of three rounds in rotating order. The silent scene had two
  rounds and the single connection had one.
- Second race: medians of five rounds, three for the larger file. The old version
  had two rounds with the larger file, and the slower of the two is shown.
- Smaller files: medians of five rounds.
- 0.7.1 as released also has a later fix for busy PCs. Raced again with it, every
  scene came out within the usual spread of the first column.

## What this does not show

- **Internet Download Manager was not tested.** It is paid software and was not
  chosen for this test. No claim is made about it.
- XDM was downloaded but not raced, because its window could not be driven
  automatically. Motrix was not raced: it asks for an agreement to be accepted
  first. It runs on the aria2 engine.
- The rivals were raced with one file size, 64 MiB, and not again beside the
  fixed version.
- A made-up server on the same PC, not the internet. It shows how each program
  reacts to trouble, not how often real servers cause it.
- Few rounds, on a PC that was also in normal use. Differences under about 5%
  mean nothing here.
