# Project history

The code says what DivinePulse does and the commit messages say why each piece is
the shape it is. This file is for the third thing: what was decided in conversation
and never written down anywhere a reader could find it.

It was compacted on **2026-12-25** from the chat transcripts of the sessions that
built the app, so those transcripts could be deleted. Where something here is also
in the commits, the commits are the authority — this is a map, not a second copy.

---

## The brief

Written 2026-10-21, and unchanged since. Quoted rather than paraphrased, because
every later argument about scope has been settled by reading it again:

> I want to make my own Internet Download Manager (IDM) so that i can download
> stuff btw this is personal use or for my friends only i dont plan to sell this
> so dont hold back, we need to make sure that the download speed is fast if
> possible even faster than the actual IDM and that is should be secure also
> should have all the features of paid idm or even more and resume feature for
> sure, make sure that you dont make an MVP as we are just going to build the
> final product, make sure its fast and then we would also need to make an
> extension for it that i will use

Three days later the bar was set against a named competitor: *"take this repo link
`https://github.com/XiaoYouChR/Ghost-Downloader-3.git` ... make our app even better
than this and more secure than this."* That is where "better than Ghost Downloader
in every way" comes from.

Working rules that follow from it, and have held since:

- **No MVPs, no feature flags.** A fix lands as default behaviour with tests.
- `cargo fmt` + `clippy -D warnings --all-features` + the full suite green per commit.
- Comments explain *why*, never *what*.
- Nothing is pushed unless asked.

---

## How it was built

Roughly 190 commits over nine working days, spread across two months.

| When | What |
|---|---|
| **Oct 21** | Engine foundation: byte extents, resume journal, test oracle. Parallel writer and the NTFS preallocation chain. The scheduler — claims, stealing, connection ramp, probe table. `idm-net` wired to reqwest. CLI and the first benchmark against real IDM. |
| **Oct 21–22** | Native messaging host, the universal browser installer, Chromium and Firefox extensions, and the pairing-approval flow that had to come first. |
| **Oct 22** | `idm-store` (SQLite: host profiles, jobs, history, queues). The Tauri window: job list, speed graph, pairing approval, settings, tray. Autostart and resume-after-reboot. `idm-media` — HLS and DASH through the ffmpeg and yt-dlp sidecars, then AES-128 so encrypted HLS downloads instead of being refused. FTP/FTPS and SFTP adapters. |
| **Oct 23** | Checksum verification. Benchmarks against IDM, aria2c and curl. The cold-start gap — the climb from four connections cost about half a second on every new host. The long native-messaging failure (below). The manual. |
| **Oct 24–27** | Speed shown as bits or bytes. Resume from History. GitHub repo and the v0.1.0 release. |
| **Oct 31 – Nov 16** | 0.2.x: queues, schedule, history, the browser-integration card, post-download actions. 0.2.1 installed and verified. |
| **Nov 20–27** | 0.2.2 fixes (drag-and-drop, the activity graph, the update check) and 0.3.x: torrent file picker, seeding, per-download and per-queue limits, Advanced login fields. |
| **Dec 10** | 0.4.0 — the torrent connectivity work. |
| **Dec 25** | 0.6.0 — what a torrent is doing and control over it (planned as 0.5.0), an order set by hand, and Appearance. 0.6.1 the same day — a database whose indexes have fallen behind is repaired when it is opened. |

Releases are in the log: `a7fb2a8` 0.3.0, `add2ca8` 0.3.2, `e141856` 0.4.0.
There was never a 0.5.0: its work and 0.6.0's touched the same list, so they
were finished together.

### What 0.4.0 got wrong

Recorded because all of it was published.

- **A port that was already taken stopped every torrent.** 0.4.0 moved from any
  free port to 51413 and had nothing to fall back on, so with another BitTorrent
  client open the whole session failed to start. 0.6.0 takes any free port
  instead and says that it did.
- **"Peers can reach this PC on" was not true.** It showed the port that had been
  opened, which says nothing about whether a router lets anyone in. It was in the
  window, the README and the release notes. The window now says *listening*, and
  says peers are getting through only once one from outside the network has.
- **It carried old helpers.** The installer was made with `cargo tauri build`
  rather than `make-installer.ps1`, so the command line tool inside it was 0.2.2
  and the browser connector was from Nov 3. The bundler now builds both itself.
- **It could not see a newer release.** The repository was renamed just before it
  went out, and the check compares the address GitHub gives with the old name.
  Every test built its address from the same constant, so all of them passed.
  Fixed in 0.6.1, with one test that spells the address out.

---

## Decisions worth knowing

Things a reader would otherwise have to re-derive, or worse, re-argue.

**Seeding is opt-in and off by default.** Seeding spends somebody's upload, and on a
domestic connection that is what makes everything else feel slow. The engine has
never done it unasked; the Settings section is the asking.

**Peers are shown as counts, never a table.** Seeders and leechers, upload rate,
total given back. A per-peer list was considered and left for later.

**Updates fetch themselves and install on one press.** Until 0.7.0 the app only said a
newer version existed. Now it downloads the installer from this repository's GitHub
releases, checks it against the SHA-256 GitHub publishes for the file, and offers
Update now, which closes the app, updates it and opens it again. Nothing installs
without that press. No Tauri updater plugin and no signing keys, so what is trusted
is GitHub and the account that publishes there. A release needs nothing special:
publish the installer as the `.exe` asset, as before.

**The window owns the view, the engine owns the work.** Filters, sort order and
"which rows have been read" live in the window and are never sent to the engine,
which also serves the CLI, the extension and the web interface.

**A download that failed stays on the list.** It used to vanish, which hid both the
error and the New link button. Three separate workarounds had grown around that
before the cause was fixed (0.3.2).

**What the app does not do**, and these are deliberate, not missing: no protocol
encryption for BitTorrent (librqbit has none at all — a real gap against
qBittorrent); no web seeds; no forced recheck or reannounce; no per-file torrent
priorities beyond include/exclude; DRM video; deleting a file Defender objected to.

---

## The rules the window is built to

Supplied on 2026-10-27 with the instruction *"use these rules … and redesign the
idms ui"*. They are why the window looks the way it does, and they are the standard
any future UI work is held to — so they are written down here rather than left in a
chat nobody can open any more.

**Nielsen's ten usability heuristics**, from the Nielsen Norman Group, quoted as
they were given:

1. **Visibility of system status** — keep users informed through appropriate, timely feedback.
2. **Match between system and the real world** — familiar language and conventions, in a natural order.
3. **User control and freedom** — clearly marked ways to leave an unwanted state and undo mistakes.
4. **Consistency and standards** — the same word or action must not mean two things.
5. **Error prevention** — stop the problem happening rather than explaining it afterwards.
6. **Recognition rather than recall** — make options visible; do not make people remember.
7. **Flexibility and efficiency of use** — accelerators for the experienced, still usable for the new.
8. **Aesthetic and minimalist design** — every irrelevant thing competes with a relevant one.
9. **Recognize, diagnose, and recover from errors** — plain language, the precise problem, a way out.
10. **Help and documentation** — when needed, searchable, concise, about the task.

And the rest of what was given with them:

- **Progressive disclosure** — show what the current task needs; reveal the rest on request.
- **Accessibility (WCAG)** — perceivable, operable, understandable, robust.
- **Never an icon alone** — pair an icon with a visible text label, and never use one
  icon for two meanings.
- **Never colour alone** — anything colour says must also be said another way.
- **Clear visual hierarchy and consistent labelling.**
- **The smallest number of statuses necessary.**
- **No automatic progress indicators.**
- **Keyboard focus must be visible** on everything a keyboard can land on.

What they produced, and what must not be quietly undone: the `iconButton` helper, so
no button can ship as a bare icon; the Finished/Incomplete badges, so History never
depends on red against green; the global `:focus-visible` ring; the ARIA tabs with
arrow-key navigation; and the toast as a live region that interrupts for a problem
and waits its turn for a confirmation.

Two things were deliberately *not* done, because the same list forbids them: no
confirmation dialog for removing a single history row (friction on a reversible,
low-stakes action, against heuristics 7 and 8), and no invented help UI when the
tooltips already satisfy heuristic 10. The second was reopened in 0.6.0, and
only for Settings: the browser's own tooltip never appears for the keyboard,
which is the accessibility rule, so the same words are now shown in a bubble
that does.

Three rules 0.6.0 added, each learned by breaking it:

- **A row is updated, never rebuilt.** Rebuilding it twice a second closed menus
  and dropped the keyboard's place. Handlers look the download up when they run,
  because the one they were made with is long out of date.
- **How the window looks stays in the window** (`app/ui/look.js`). The engine
  also serves a command line, a browser and a phone.
- **Colours are names.** Anything with a literal colour in it is wrong in one of
  the two themes.

---

## The environment, and what keeps biting

Every one of these cost at least an hour the first time.

**MSIX package redirection.** Claude's desktop app is packaged, so processes it
launches have their AppData and HKCU writes redirected into
`%LOCALAPPDATA%\Packages\Claude_pzs8sxrjxfjjc\LocalCache\...`. This produced **two
false bug reports** on 2026-10-23 — a "missing" `endpoint.json` and a "broken"
single-instance guard. Both were sandbox artifacts. Before concluding the app is
broken, check whether the same command works from a normal PowerShell window.

**That is also how the native-messaging saga ended.** Chrome said *"Specified native
messaging host not found"* for roughly two hours and a dozen rounds. The
registration was being written into the redirected hive, where Chrome never looks.
Running `register-browser.ps1` **from a normal PowerShell window** fixed it
immediately. It applies to installing as well: an installer started from inside
Claude puts the app in the redirected folder and registers the connector where no
browser looks, so the copy that runs is one the browsers cannot find. Run the
installer from a normal window too.

**It can damage the database.** A copy of the app started from inside Claude and
one started from Windows open the same `state.sqlite3` with two different logs
beside it. That is the likeliest way one machine ended up with every row intact
and two indexes out of date, which brought finished downloads back into the list
at each start. 0.6.1 repairs that on opening, but do not start the app from here.

Debugging the registration left five junk registrations behind
(`com.divine.idm8`, `com.divine.x`, `com.example.divine`, `com.paras.downloader`,
`com.paras.idm`); they were removed, but check for strays if it misbehaves again.

**`"Divine IDM is not reachable. io: ... (os error 2)"` means the app is not
running.** The missing "file" is `endpoint.json`. The host now starts the app for
anything the person actually did, and deliberately **not** for a background poll —
an app that resurrects itself after being closed is a worse bug than the one it
fixes. An eager version of this locked `divine-idm.exe` and broke the installer
build three times.

**PowerShell 5.1 has no `&&`.** Use `;`, or `if ($?) { }`. It also wraps a native
command's stderr into an `ErrorRecord` and sets `$?` false even on exit 0, so don't
redirect stderr from cargo.

**Bash heredocs mangle Windows paths.** `"D:\\_Divine\\..."` arrives as
`D:_Divine...`, and `\` line continuations in Rust collapse into runs of spaces.
Use forward slashes, `os.path.join`, or `python -I - <<'PY'`.

**`.cargo/config.toml` sets `rustflags`.** An environment `RUSTFLAGS` *replaces* it,
so pass lints as `clippy -- -D warnings`, never through the environment.

**Reading the live SQLite database read-only gives inconsistent snapshots.** It is
in WAL mode. Copy `state.sqlite3` plus `-wal` and `-shm` somewhere scratch and open
the copy.

**After any schema bump, rebuild and reinstall.** The installed app refuses a
database newer than itself and History silently empties. This cost a week once.

**A cloud session cannot build this app.** The container is Linux with no GTK or
gdk dev packages, so `idm-app` fails at `pkg-config` on `gdk-3.0`; only the non-GUI
crates compile, via `cargo build --workspace --exclude idm-app` (the package is
`idm-app`, not `app`). Six `idm-core` and `idm-net` tests also fail there — they are
Windows filesystem and volume-quota tests and fail on a clean checkout too, so they
are environmental, not a regression. A cloud session can therefore change this code
and prove the engine still passes, but it cannot see the window. Anything it touches
in `app/ui/` needs a look on Windows before it is trusted.

---

## Threads that were never closed

Live questions, not finished work. None has been withdrawn.

- **140 Mbps on the line, 1.1 MB/s in the app** (2026-10-24). Possible causes were
  listed — per-connection or per-IP shaping at the origin, a source that will not
  parallelise — and the diagnostic questions were never answered. 1.1 MB/s is about
  9 Mbps, so the gap is real and unexplained. The benchmark harness built later
  (`tests/bench/`) can shape a server deliberately and would settle it.
- **0.4.0 and earlier never hear about 0.6.1.** Their update check only accepts
  addresses under the repository's old name (below), so anyone on them has to
  fetch it by hand once. There was no published 0.6.0.
- **Whether 0.4.0 made real torrents faster was never measured.** The plan asked
  for a run against qBittorrent on the same torrent, and `tests/bench/` only
  covers HTTP.
- **The translucent window (Mica) has not been looked at.** It is off until
  somebody turns it on, because the harness cannot show it: it is drawn by
  Windows, behind the page.
- **The extensions do not stay installed.** Chrome disables unpacked extensions
  with a bubble on every start; Firefox removes temporary add-ons on every close.
  The fixes are the Chrome Web Store (**one-off $5**, published Unlisted, covers
  every Chromium browser, extension id unchanged) and Mozilla AMO signing
  (**free**, "On your own" distribution). Neither needs any code.
- **The installer is unsigned**, so SmartScreen warns. A certificate is roughly
  £200–400 a year and was judged not worth it.

---

## Where things live

| | |
|---|---|
| Repository | `https://github.com/ParasWadkar/DivinePulse` — **public**. Renamed from `Divine-IDM`, which still redirects; a clone from the old URL keeps working but should be repointed. |
| Manual | `https://claude.ai/artifact/A8vsf8rmRWQmWJbssEK3jB` — private; sharing is from the page's own menu |
| Benchmarks | `tests/bench/results/README.md`, with the exact commands that produced each number |
| App state | `%LOCALAPPDATA%\DivineIDM` — `state.sqlite3`, `settings.json`, `endpoint.json`, `torrents/`, `dht.json` |
| Installed app | `%LOCALAPPDATA%\DivinePulse\divinepulse.exe`, installed from a normal window since 0.6.1. A copy under `…\Packages\Claude_…\LocalCache\Local\DivinePulse` is a leftover from installing inside Claude |

Pinned ids, which must not drift: Chromium extension
`epjaomgmiimpmbipmfbnloinhaehdaie`; Firefox `idm@divine.local`; native messaging
host `com.divine.idm`.

---

## What this replaced

Four chat transcripts, about 326 MB:

- `9915fe9e…` (53 MB, Oct 21–27) — the origin session. Everything above comes from it.
- `765ab1c8…` (50 MB) — a fork of the same conversation, 91 of its prompts identical.
  Nothing in it that was not in `9915fe9e`.
- `453c70a6…` (0.9 MB, Oct 26) — one line about a different repository (`IOTSTUDY`),
  moved to a cloud session. Nothing to do with this project.
- `2a572d79…` (222 MB, Oct 21 – Dec 25) — the session the other two were forked
  from, and the one still running. Its work is in the commits; this file holds what
  was not.

And one cloud session, *Personal Internet Download Manager (fork)*, which ran on
2026-10-27 and produced the two commits `21a74dd` (the stuck cancelled-download bar,
and the Downloads/History round-out) and `874a333` (the heuristics pass above) on
branch `main-6bp5q6`. Both are merged into `main` and nothing on that branch is
unmerged, so the branch is stale and safe to delete. The rules section above is what
only that session knew.
