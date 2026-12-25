# Speed report: DivinePulse against the other download managers

Raced on 25 and 26 December 2026. The reasons behind the numbers, and what to
change, are in [speed-research.md](speed-research.md). The raw results are in
[`tests/bench/results/race-2026-12-25`](../tests/bench/results/race-2026-12-25).

## The short answer

DivinePulse 0.7.0 is the fastest of the eight programs when a server behaves: it
won on servers that cap each connection and on far-away servers, and was within
about 6% of the best where everyone shares one limit.

It is badly behind when a server misbehaves:

- **One slow connection:** 10.6 s, where the best took 3.0 s.
- **A server that refuses extra connections:** 21.2 s, last of everyone, and
  slower than a plain browser download (16.8 s).
- **A connection that goes silent:** 38.5 s, where the best took 6.8 s. The
  command line never finished at all.

Trial versions of three fixes bring those to 3.2 s, 4.7 s and 4.2 s, without
losing speed in the three scenes DivinePulse already did well in. They are a
trial, not product code. **None of this is in the app yet.**

## Results

Seconds to fetch one 64 MiB file. Lower is better, best in bold. Every file was
checked byte for byte. The last column is the trial build.

| Server | DivinePulse 0.7.0 | Gopeed 2.0.0 | aria2, tuned | FDM 6 | AB DM 1.12 | Neat 1.4 | Ghost 4.7.1 | Surge 0.13.1 | aria2, default | One connection | *Trial build* |
|---|---|---|---|---|---|---|---|---|---|---|---|
| Each connection capped | **1.21** | 1.27 | 1.27 | 2.07 | 2.21 | 2.28 | 2.33 | 2.56 | 16.89 | 16.84 | *1.21* |
| One limit shared by all | 4.42 | 4.46 | 4.37 | 4.62 | 4.70 | 4.40 | 4.41 | 4.56 | 4.20 | **4.17** | *4.27* |
| Far away (250 ms) | **1.63** | 2.37 | 1.71 | 3.71 | 2.64 | 2.92 | 2.98 | 3.02 | 17.12 | 17.05 | *1.64* |
| One connection in four is slow | 10.63 | 6.14 | 3.95 | **2.97** | 6.93 | 4.06 | 4.08 | 12.32 | 16.88 | 16.83 | *3.16* |
| Refuses more than 4 connections | 21.22 | 9.73 | 4.45 | 4.58 | 5.49 | **4.37** | 4.47 | 4.80 | 16.88 | 16.84 | *4.73* |
| One connection in four goes silent | 38.47 | 17.32 | 41.05 | never | 12.34 | 20.11 | 36.44 | **6.82** | 16.84 | 16.83 | *4.22* |
| No limits, same PC | 0.14 | 0.13 | 0.21 | 0.17 | 0.13 | 0.20 | 0.27 | 0.27 | 0.27 | **0.09** | *not run* |

"Never" means not finished after 45 s. The trial was raced in the same rounds as
seven rivals (not default aria2 or the single connection) in the first five scenes. In those rounds it was
first on capped, shared and far, level with FDM on the slow connection (3.16 s
each), and fifth of eight on refusals, 8% behind Neat. The silent scene was run
for the trial alone, so 4.22 s is set against the rivals' earlier times.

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
- Medians of three rounds in rotating order. The silent scene had two rounds and
  the single connection had one.

## What this does not show

- **Internet Download Manager was not tested.** It is paid software and was not
  chosen for this test. No claim is made about it.
- XDM was downloaded but not raced, because its window could not be driven
  automatically. Motrix was not raced: it asks for an agreement to be accepted
  first. It runs on the aria2 engine.
- One file size, 64 MiB. Our thresholds are fixed sizes, so a much larger file
  may behave differently. This should be checked before shipping a fix.
- A made-up server on the same PC, not the internet. It shows how each program
  reacts to trouble, not how often real servers cause it.
- Few rounds, on a PC that was also in normal use. Differences under about 5%
  mean nothing here.
