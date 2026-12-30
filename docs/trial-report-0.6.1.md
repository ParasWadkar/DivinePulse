# What doesn't work in 0.6.1

Tested 25 December 2026 on the installed, published 0.6.1, with an empty data
folder so nobody's real downloads were involved.

**Items 1 to 3 have been fixed since**, in 0.6.2.
Each says what changed. **Items 4 to 15 have been fixed too**: 6 and 8 in 0.7.5,
the rest in 0.7.6. They are left here as they were written.

## Broken: fixed first

### 1. Three background jobs never start in the app

The app creates its engine before the async runtime exists
(`AppState::new()` in `app/src-tauri/src/main.rs`). Three tasks in
`crates/idm-engine/src/serve.rs` check for a runtime, find none, and return
without a word. Started through `idm --serve`, where there is a runtime, the
first two were run side by side with the app and worked there.

| What stops working | What was seen |
| --- | --- |
| **Schedule** | A "stop" rule due at 15:18:00 was ignored; at 15:18:46 the app was still downloading at 1.5 MB/s. `idm --serve` had stopped by 15:18:38. A rule does take effect if settings are saved while it applies. |
| **Noticing a dead connection** | A server that went silent left the download at "running, 0 bytes" for the full 56 seconds watched, with no message and no retry. `idm --serve` noticed and retried. |
| **Saving progress** | The database still said 0 bytes after 36 seconds and 42 MB. It should be written every 15 seconds. Pausing does save it. |

The automated tests passed because they start the engine inside a runtime.

**Fixed.** The app hands the engine its runtime, and a test now builds one the
way the app does. Trying it in the app then showed a second fault behind the
first: adding a rule did not wake the schedule, so a rule due within ten
minutes could be that late, and any rule could be up to a minute late. Both
are fixed too.

### 2. Files from servers that can't send part of a file are refused

"Server doesn't support parallel downloads" or "Unable to determine file size",
and nothing is downloaded. This includes GitHub's **Download ZIP** links: three
tries out of three failed on a file curl fetched normally.

**Fixed.** These download over one connection, and the card says that an
interruption would mean starting again.

### 3. Failed downloads leave the Downloads list on restart

Five failed downloads were listed, with their New link and Try again buttons.
After a restart none were. They are still in History. Only queued, running and
paused downloads were restored (`unfinished_jobs`).

**Fixed.** A failed download stays, with its reason, until it is tried again,
cancelled or dismissed. Failures from before the fix stay in History only.
Behind it was a worse one: after a single retry the app lost track of the
download's row in the database, so one that went on to finish was still listed
as incomplete. That is fixed as well.

## Broken: smaller

4. **`idm --user` / `--password` do nothing for http and https.** A correct
   login still gets "this needs a password". They are only passed to FTP and
   SFTP. A login given to the app for one download works.
5. **`idm --json` prints nothing for streams and FTP.** HLS and DASH print no
   JSON on success, nor did a failed HLS or FTP download, and those failures
   exit with 1 instead of a specific code. The README promises one object every
   time.
6. **Streamed videos are recorded under the wrong name.** `single.m3u8` in
   History is `single.mp4` on disk. History builds its path from the recorded
   name, so Open and Show in folder should miss the file. Read from the code
   and the database, not clicked.
7. **Skipped zip entries are not reported.** The unsafe entry was correctly
   not written, but the count only goes to a debug log. The README says it is
   reported.

Fixed: 4 and 5 for every kind of download; 7 shows on the finished download.

## Works, but awkward

8. **Paused downloads start again when the app reopens**, with "Pick up
   interrupted downloads" on. It does not tell "I paused this" from "this was
   interrupted".
9. **Speed limits run high at first.** With a 500 KB/s limit: 851, 727, 585,
   460, then 501 KB/s over successive ten-second stretches.
10. **Web pages only reach yt-dlp when the page has no stated length.** That
    case worked. A page with a length was saved as a web page, or refused as in
    item 2. The refused ones now reach yt-dlp; a page from a server that can
    send part of a file is still saved as a web page.
11. **One server disagreeing with itself fails the download.** python.org's
    network was serving two versions of one image; 5 of 8 tries stopped with
    "the file changed on the server". Refusing to mix them is right; it could
    start again by itself.
12. **A paused download of unknown size still shows a moving bar.**
13. **Import doesn't count what it left out.** An `.ef2` entry that needs a
    form was skipped, but the result said 0 skipped.
14. **A stream that can't be joined leaves a `.hls.parts` folder behind.**
15. **An unticked torrent file can still appear, incomplete.** Torrent pieces
    span neighbouring files, so this is normal, but nothing explains it.

Fixed: 9 holds from the first second; 10 hands pages to yt-dlp when it is
there; 11 starts again by itself, over one connection; 12, 13 and 14 are gone;
15 is explained where the files are chosen.

## Worked

- Ordinary downloads, sorting into folders, pause and resume, and resuming
  after a restart
- Queues, order within a queue, New link, mirrors, a login for one download
- HLS and DASH video with ffmpeg; a video page through yt-dlp
- A real torrent from start to finish (264 MB), choosing files, peers and
  trackers, the listening port; a magnet link as far as its file list
- Link grabber, looking inside a zip, unpacking, the finish program and its
  refusal of `.cmd`, list export and import
- FTP and SFTP (the project's own end-to-end checks)

## Not tested

- **By hand in the window:** the Details buttons, dragging to reorder,
  Appearance, and the History menu. Clicking those in the background wasn't
  possible. Six automated window checks pass.
- **aria2 interface and web interface, live:** switching them on writes a key
  to Windows Credential Manager. Their automated tests pass.
- **A hand-off from a real browser**, and saved site passwords.
- **Defender finding something:** it would have raised a real alert.
- Fetching ffmpeg or yt-dlp from Settings, seeding, double-clicking a
  `.torrent`, proxies, shutdown when finished, the update notice, and yt-dlp on
  real video sites.
- A successful `--http3` download: the one address tried returned "not found".
