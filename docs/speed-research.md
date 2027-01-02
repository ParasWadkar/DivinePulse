# Why some download managers beat us, and what to change

Companion to [speed-report.md](speed-report.md). The rivals' behaviour comes from
reading their published source, except for FDM and Neat, which are closed: for
those there are only the measurements.

**Changes 1 to 3 are in 0.7.1.** Change 4 is in 0.7.2. "What we do" and the line
numbers below describe 0.7.0, before them.

## What to change, in order

| # | Change | 0.7.0 | Now | State |
|---|---|---|---|---|
| 1 | Give up on a silent connection after 3 s | 38.5 s, or never | 1.8 s | built |
| 2 | Keep the connections a server allows when it refuses more | 21.2 s | 4.5 s | built |
| 3 | Take work from slow connections, by their speed and not by fixed sizes | 10.6 s | 2.7 s | built |
| 4 | Use the first request to fetch data | 0.82 s for 1 MiB far away | 0.55 s | built |
| 5 | Settle on fewer connections sooner when they share one limit | | at most about 2% | not tried, medium |
| 6 | Waste less on slow torrent peers | 16% behind qBittorrent | level with it | built |

The first three were where the big losses were. The throwaway code they were first
tried with is kept as
[`trial-fixes.patch`](../tests/bench/results/race-2026-12-25/trial-fixes.patch).

## 1. Silent connections

**What we do.** Nothing in the read loop (`crates/idm-net/src/fetch.rs`) limits
how long we wait for the next bytes. The app is rescued by a watchdog,
`STALL_AFTER` (`crates/idm-engine/src/serve.rs:1542`), but it waits 30 s and acts
only when the *whole* download is quiet. The command line has no watchdog and
hangs. Even with every byte in hand, we wait for the stragglers
(`crates/idm-net/src/download.rs:1593`).

**What the others do.**

- Surge, the fastest here, checks every second and reassigns work after 3 s of
  silence.
- AB DM gives up after 5 s, Gopeed after 15 s, Ghost after 30 s, aria2 after 60 s.
  The finishing order follows those numbers closely.
- Users report this in the wild: IDM has [a help page on
  it](https://idm.internetdownloadmanager.com/register/new_faq/problems4.html),
  and [axel](https://github.com/axel-download-accelerator/axel/issues/391) and
  [SABnzbd](https://forums.sabnzbd.org/viewtopic.php?p=114173) have the same
  complaint.

**Change.** Time out after 3 s without data, hand the rest of that piece to
another connection, and drop stragglers once the file is complete. The real
version must also cover waiting for the reply headers, which the trial does not,
and must not punish a line that is slow or paused as a whole.

## 2. Servers that refuse extra connections

**What we do.** Each refusal pauses the whole scheduler for half a second
(`crates/idm-net/src/download.rs:1442`) and lowers the connection limit again
(`ConnController::observe`, `crates/idm-core/src/sched/conn.rs`). Opening 16
connections to a server that allows 4 brings 12 refusals at once. We treat them
as 12 separate warnings and fall to a single connection for 30 s.

**What the others do.**

- Surge backs off once per burst and obeys the server's `Retry-After`.
- XDM treats a refusal as "one connection too many": that piece waits, the rest
  carry on.
- Gopeed retries each refused connection by itself, waiting longer each time.

**This is common.** Real servers have refused at [more than five
connections](https://learn.microsoft.com/en-us/answers/questions/608792/how-detect-the-server-supported-connection-count.html)
and at [the fourth](https://trac.osgeo.org/osgeo/ticket/216). nginx has a
[connection limit](https://docs.nginx.com/nginx/admin-guide/security-controls/controlling-access-proxied-http/)
built in, and the server can say when to come back with
[Retry-After](https://developer.mozilla.org/docs/Web/HTTP/Headers/Retry-After).

**Change.** Treat one burst as one event, keep the number of connections the
server accepted, honour `Retry-After`, and never pause the scheduler. The trial
is still 8% behind Neat and made 44 requests to Neat's 13, so it asks again too
often. Honouring `Retry-After` should help with that.

## 3. Slow connections

**What we do.** We can already move work from a slow connection to a fast one,
but the limits are fixed sizes (`crates/idm-core/src/sched/steal.rs:137`): at
least 8 or 16 MiB must be left, halves of at least 4 MiB, a gain of at least 2 s.
Pieces of a 64 MiB file are 4 MiB, so it could never happen, and in every run it
happened zero times.

**What the others do.**

- IDM describes the classic method: a new connection [takes half of the largest
  piece left](https://www.internetdownloadmanager.com/support/segmentation.html).
- AB DM does this down to about 1 MiB, Gopeed to 512 KiB, XDM to 256 KiB.
- Ghost splits whichever piece would finish last, and takes a whole piece from a
  connection four times slower than the rest.
- XDM races a small last piece on two connections and keeps the winner. Google
  describes the same idea for slow servers in [The Tail at
  Scale](https://research.google/pubs/pub40801/), for [only a few per cent more
  load](https://blog.acolyer.org/2015/01/15/the-tail-at-scale/).

**What the trial taught us.** Copying that directly makes us *worse* elsewhere.
On a shared limit the first version sent 134% of the file and took 5.7 s instead
of 4.4 s: there, a connection is slow only because the others are fast. Five
attempts to spot that case failed. The rule that worked: **help only when the
total speed has dropped.** With it, the shared limit is unharmed and the slow
connection scene falls to 3.2 s for 6% extra data.

**Change.** Judge a connection against its neighbours and the round-trip time,
act only when total speed falls, and race the last small piece.

**Checked again in the finished version.** With that rule taken out, a shared
limit costs 23% more data and 22% more time, and the slow connection scene
gains only a quarter of a second. The rule stays.

## Found while building them

- **Work was downloaded twice.** After part of a connection's work was moved, that
  connection still handed the moved part back when it finished, so it was given
  out again. Hidden until now because work was never moved. Every unfinished byte
  now has exactly one owner (`crates/idm-net/src/crew.rs`).
- **Bytes could be lost in a race.** Two connections racing for the end of a file
  can deliver the same place in pieces of different sizes. The writer kept the
  later piece, even when it was the shorter one, and the download could then fail
  as stalled. It now keeps the longer one.
- The second turned up under a server that is slow, silent, refusing and dropping
  all at once. The finished version was run against it 87 times, and every file
  came out right.

- **The help for slow connections often did not start on a busy PC.** GitHub's slow
  test machine showed it, and running the tests on a quarter of one processor
  core showed why:
  - in files under 16 MiB there was often no good connection to compare with;
  - help that was called off early still used up the allowance for fetching data
    twice;
  - it was off altogether when the user had chosen the number of connections;
  - several requests timing out together stretched the next wait from ten seconds
    to two minutes;
  - connections that were only waiting left no room for others to go round them.

  All five were fixed before 0.7.1 was released.

- **One of a server's addresses may not work, and work kept going there.** A large
  host answers from several addresses and we spread the connections over all of
  them. From one home line, one of the four GitHub sends files from never answered.
  A quarter of each download went there, waited ten seconds, and was sent there
  again. Fixed in 0.7.7: a connection that has not been *made* while its
  neighbours' have moves to an address that works, and a rescue no longer goes down
  a connection on which nothing moves (`crates/idm-net/src/edges.rs`). The whole
  13 MB installer from GitHub, six rounds in shuffled order:

  | | Middle | Quickest | Slowest |
  | --- | ---: | ---: | ---: |
  | 0.7.6 | 16.1 s | 11.4 s | 34.3 s |
  | With the fix | 12.0 s | 11.3 s | 12.2 s |
  | curl, one connection | 11.0 s | 10.8 s | 19.1 s |

  That line carries about 1.2 MB/s and one connection fills it, so there is
  nothing for more connections to win; the last second is not explained by any
  one thing. The seven race scenes take as long as they did.

## 4. Smaller gains

- **The first request.** We ask for one byte to learn about the file
  (`PROBE_BYTES`, `crates/idm-net/src/download.rs:69`), then start. Ghost and
  Gopeed use that reply as their first piece. **Built:** we now ask for 4 MiB and
  keep it. Asking for 8 MiB would also cover files up to that size in one request,
  but on a fast line it had the server send 44% more than a 16 MiB file holds,
  against 19% with 4 MiB.
- **Number of connections.** More is not always faster: published studies find [a
  best number for each
  path](https://arxiv.org/pdf/1707.05730), and tune it [while the transfer
  runs](https://arxiv.org/pdf/1708.03053). We find it too, but late, and cut
  connections on the way cost up to 5% extra data on a shared limit in 0.7.0.
- **Torrents.** The gap to qBittorrent is data fetched twice when a peer is slow.
  **Built:** what is asked of whom was written anew inside librqbit. Waste turned
  out to be the smaller part of it. Peers who choke and unchoke by turns, as nearly
  all do, were being hung up on. See [what is
  different](../vendor/librqbit/CHANGES.md).

## Before calling it the fastest

1. Race the rivals again beside the fixed version, with larger files (256 MiB and
   up) and many small ones.
2. Run against real servers on a fast line.
3. Race IDM itself, if a licensed copy turns up. Until then there is only [a
   comparison with times published for it](speed-report.md#against-internet-download-manager),
   and we can claim to beat the programs in the report, not every download manager.
