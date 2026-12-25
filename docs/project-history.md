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

Releases are tagged in the log: `a7fb2a8` 0.3.0, `add2ca8` 0.3.2, `e141856` 0.4.0.

---

## Decisions worth knowing

Things a reader would otherwise have to re-derive, or worse, re-argue.

**Seeding is opt-in and off by default.** Seeding spends somebody's upload, and on a
domestic connection that is what makes everything else feel slow. The engine has
never done it unasked; the Settings section is the asking.

**Peers are shown as counts, never a table.** Seeders and leechers, upload rate,
total given back. A per-peer list was considered and left for later.

**The update check notifies and fetches, nothing more.** It downloads the installer
as an ordinary DivinePulse download — the app dogfoods its own downloader — and the
person runs it. No Tauri updater plugin, no signing keys.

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
immediately. Debugging that left five junk registrations behind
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

---

## Threads that were never closed

Live questions, not finished work. None has been withdrawn.

- **140 Mbps on the line, 1.1 MB/s in the app** (2026-10-24). Possible causes were
  listed — per-connection or per-IP shaping at the origin, a source that will not
  parallelise — and the diagnostic questions were never answered. 1.1 MB/s is about
  9 Mbps, so the gap is real and unexplained. The benchmark harness built later
  (`tests/bench/`) can shape a server deliberately and would settle it.
- **The GitHub repo is private**, so the manual's download link does not work for
  anyone else. Three options were offered — invite collaborators, make it public,
  host the installer elsewhere — and none was chosen.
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
| Repository | `https://github.com/ParasWadkar/Divine-IDM` (private) |
| Manual | `https://claude.ai/artifact/A8vsf8rmRWQmWJbssEK3jB` — private; sharing is from the page's own menu |
| Benchmarks | `tests/bench/results/README.md`, with the exact commands that produced each number |
| App state | `%LOCALAPPDATA%\DivineIDM` — `state.sqlite3`, `settings.json`, `endpoint.json`, `torrents/`, `dht.json` |
| Installed app | `…\Packages\Claude_pzs8sxrjxfjjc\LocalCache\Local\DivinePulse\divinepulse.exe` |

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
- `2a572d79…` (222 MB, Nov 16 – Dec 25) — the 0.2.x–0.4.0 sessions. Its work is in
  the commits; this file holds what was not.
