# DivinePulse

A download manager for Windows. It splits a file across many connections at
once, keeps a journal so an interrupted download carries on rather than
starting over, and hands downloads over from your browser.

It is a personal project, shared with friends. There is no telemetry and no
account. The one thing it asks for by itself is GitHub's list of new versions.

---

## Installing

1. Run the installer — `DivinePulse_<version>_x64-setup.exe`.
2. Windows will almost certainly warn you ("Windows protected your PC"). The
   installer is not code-signed, which is what that warning means — not that
   anything is wrong with it. Click **More info**, then **Run anyway**.
3. When it finishes, DivinePulse starts and sits in the system tray.

To uninstall, use Add or Remove Programs like anything else.

**Updating.** From 0.7.0 on, DivinePulse asks GitHub once a day whether a newer
version has been published, downloads it, and checks it is exactly the file
GitHub lists. When it is ready a bar at the top of the window says so, and
**Update now** closes the app, updates it and opens it again. Nothing is
installed until you press that. **Settings → Updates** has a button to look
straight away, and a switch to be told about new versions without having them
downloaded.

## Setting up the browser extension

The browser part is not in the Chrome or Firefox stores yet, so it has to be
loaded by hand. This takes about a minute.

Open DivinePulse, go to **Settings → Browser Integration**, and click
**Install** next to your browser. The card shows the exact folder to point the
browser at, and the steps for that browser. In short:

**Chrome, Edge, Brave, Vivaldi, Opera**

1. Open `chrome://extensions` (or `edge://extensions`, and so on).
2. Turn on **Developer mode**, top right.
3. Click **Load unpacked** and choose the folder the card shows.

**Firefox**

1. Open `about:debugging#/runtime/this-firefox`.
2. Click **Load Temporary Add-on** and choose the `manifest.json` the card
   shows.

Then click the DivinePulse icon in the browser toolbar. It will ask DivinePulse
to pair, and a prompt appears in the app window — approve it there. That
approval is the whole security model: the app will not accept downloads from
an extension you have not approved.

> **A caveat worth knowing.** Chrome disables unpacked extensions every so
> often and will nag you about developer mode on startup. Firefox removes a
> temporary add-on when you close the browser. Until these are published to
> the stores, that is the deal. The app works fine without the extension —
> you can paste links into it directly.

## Using it

- **Paste a link.** Put it in the box at the top and press **Download**.
  Paste several at once and they are listed to be ticked.
- **From the browser.** With the extension paired and switched on, downloads
  over 2 MB are handed to DivinePulse automatically, before the browser asks
  where to save them. Smaller ones stay in the browser, which is usually what
  you want. To leave a particular download to the browser, hold **Alt** as you
  click it, and keep holding until the browser has started it.
- **Where files go.** Settings → Download folder. Files are sorted into
  subfolders by type (`Programs`, `Archives`, `Video`, and so on).
- **Pause and resume.** The buttons next to a download's status, or **Pause
  all** and **Resume all** above the list and in the menu on the icon by the
  clock. Closing the app or losing your connection is also safe: it picks up
  where it left off, and verifies what it already has before adding to it. One
  that needs a sign-in from your browser is tried as well, and says so if the
  site wants you to click it there again.
- **Several at once.** Tick the boxes on their icons, or use Ctrl and Shift with
  the mouse as in Explorer, or Ctrl+A for all of them. A bar appears to pause,
  resume, cancel or move the ones you picked.
- **Another name.** The pencil beside a file's name changes it, also while it is
  downloading, and nothing is fetched twice. Torrents and videos are named by
  what they come from and have no pencil.
- **Taking a file somewhere.** Drag a finished download out of the list, or out
  of History, into a folder, an email or a chat. That makes a copy; the
  original stays where it was downloaded to.
- **Leaving it running.** The PC does not go to sleep by itself while something
  is downloading, though the screen still turns off. Once everything is done, or
  has stopped getting anywhere, it sleeps as usual.
- **Every connection at once.** Settings → **Connection** can have large files
  come over a cable, Wi-Fi and a plugged-in phone at the same time. With a VPN
  on, only the VPN is used.
- **Being told when it is all done.** While the window is out of sight, Windows
  shows a notice for each download, and the last of several says that everything
  is finished.
- **Choosing what goes first.** Drag a download up or down the list, or press
  Alt with an arrow key while on one of its buttons. The order you see under
  **Sort: Custom** is the order waiting downloads start in. One already
  running is not stopped to make room.
- **Torrents and magnet links.** Click a magnet link in any browser and choose
  DivinePulse when it asks, paste one in the same box, or double-click a
  `.torrent`. This needs no extension. If your magnet links already open another
  program they stay with it: **Settings → Torrents → Choose in Windows** is where
  to change that. A torrent is usually a folder of files rather than
  one file, so that folder is what appears in the list, and where other
  downloads show connections a torrent shows how much of the swarm is seeding
  and how much is leeching. A magnet link does not know its own name until the
  swarm tells it, so a new one sits briefly under whatever name the link
  carried. One with more than one file asks which of them you actually want
  before it fetches anything, and puts them in a folder of their own. Some
  torrents, most Linux images among them, also name a web server that has the
  same files. That is fetched from as well, so they arrive even when nobody is
  sharing them.
- **Inside a torrent.** **Details** on its row shows each file with its own
  progress, who you are connected to, and its trackers. Tick or untick files
  while it runs. **In order** fetches one file from the beginning, so a video
  can be opened before it is finished; it is slower overall, because a
  torrent goes fastest when it takes whatever is on offer.
- **Settings → Torrents** holds the things that decide how fast a torrent
  goes. Peers need a port to knock on, so there is one, and the app asks your
  router to forward it. **Listening for peers on** shows the port that was
  actually opened, which is a different one if another program already had
  yours. An open port is not proof that anyone outside can reach it: that is
  up to your router, and nothing here can ask it. When somebody does get
  through, it says so. Seeding is there too, and is off until you switch it
  on.
- **Holding downloads to a speed.** There is one limit for everything in
  Settings, one for each queue, and one for each download on its row. Torrents
  answer to all three like anything else, and each can be changed while they
  run. Whatever is downloading at the time shares a limit evenly.
- **How it looks.** Settings → **Appearance** has a light and a dark theme,
  five accent colours, tighter spacing, speeds in megabits or megabytes, and
  a switch for the animations. The window opens where you last left it.
- **Video tools.** Settings → **Video tools** says whether `ffmpeg` is
  available and offers to fetch it. What arrives is checked against the exact
  build DivinePulse pins — when it downloads, and again every time before it
  runs — so a copy replaced afterwards is not the one that executes.
- **Downloading only at certain times.** The **Schedule** tab slows downloads
  down, or stops them altogether, between times you choose — so you can hold
  them back during the day and let them run at full speed overnight. While a
  rule applies it decides the speed instead of the limit in Settings, and
  where two rules overlap the stricter one wins. A window whose end is
  earlier than its start runs past midnight. A PC that is asleep when waiting
  downloads may start is woken for them, unless you switch that off there or
  Windows is set not to allow it, which on battery it usually is.
- **A connection you pay for by the gigabyte.** Settings → **Stop when this
  much is downloaded** takes an amount and a time, such as 5 GB in any week.
  When it is used up everything waits, and goes on by itself when the time is
  over. What torrents send to others is not counted.
- **A link you copied.** With Settings → **Offer to download links I copy** on,
  copying the address of a file, a torrent or a video brings up an offer to
  download it. It is off until you switch it on, and nothing you copy is kept.
- **A file you already have.** If a download is the same as one you finished
  before, or as a file already in your download folder, nothing is fetched. It
  waits in the list saying when and where you got it, with **Download again**
  and **Dismiss**. A new link to the same file is recognised by its name and
  size.
- **Checking a download.** **Verify** on a finished one looks for the checksum
  its publisher gave and compares the file with it, or takes one you paste:
  SHA-256, SHA-512, SHA-1 or MD5.
- **A link that has expired.** Big downloads often use links that stop working
  after an hour or two. Click **New link** on the stopped download, paste a
  fresh address for the same file, and it carries on from where it was
  instead of starting again.
- **HTTP/3.** Used automatically where it helps, with nothing to switch on.
  The first time DivinePulse fetches from a host over `https` it asks over
  HTTP/3 and over TCP at the same time, keeps whichever answers first, and
  remembers the answer for that host on that network — so later downloads
  go straight there. QUIC matters most on the links people actually download
  over: one with latency or a little packet loss, where a stall on one
  stream no longer holds up the others. `idm --http3` insists on it and
  `idm --no-http3` refuses it, if you want to see the difference for
  yourself.
- **A video on a page.** Paste the page's address rather than hunting for
  the file. DivinePulse tries to fetch it directly first; when the page
  turns out not to be a file at all, it hands the address to **yt-dlp** —
  if you have fetched yt-dlp, in Settings, the same way as ffmpeg. YouTube
  needs **deno** from the same place as well. Nothing installs them for you:
  without them you are told what is missing and where to get it, because a
  download manager that quietly installs a program in order to perform a
  download is not a fair trade. YouTube changes often and yt-dlp follows it,
  so **Check for a newer one** beside it in Settings fetches the latest at any
  time. It is used only if its publisher's signature is good.
- **A whole playlist.** Paste its address, press **Get playlist** and tick
  which of its videos you want. For a video opened from a playlist,
  **Download** gives that one and **Get playlist** the rest. A channel's address
  works the same way.
- **New videos in a playlist or channel.** Press **Follow for new videos** in
  that same window, and from then on whatever is added to it downloads by itself
  while DivinePulse is running. It looks every six hours. Settings → **Video
  tools** lists what you follow, and stops it.
- **RSS and Atom feeds.** Paste a feed's address and press **Get links** to see
  what there is in it to download: a podcast's episodes, a site's torrents, a
  channel's videos. **Follow this feed** downloads what is new in it by itself,
  looking every hour, and can be told which words a title has to have. Entries
  that are only pages to read are left alone.
- **Only a part of a video.** Under **Only a part of a video**, below the address
  box, say from when to when. Needs `yt-dlp` and `ffmpeg`.
- **Only the sound, or with subtitles.** Settings → **Video tools** can save
  videos as sound only, as an MP3 (which needs `ffmpeg`), or with subtitles in
  the language you choose beside them.
- **A video in front of you.** Open the extension's popup on a page with a
  video and press **Grab**, or switch on **Show a download button on videos on
  this site** to have a button on the video itself. Where the video has an
  address of its own, that is what is fetched. Where it has not, as on YouTube,
  the page is sent, and the same applies as when you paste its address.
  A preview that plays under the mouse, on YouTube's front page for one, has the
  button too, and it is that video that is sent.
- **Driving it from something else.** Two ways, both off until you switch
  them on in Settings.

  The `idm` command line takes a URL and exits when the file is done, so it
  works in a script without a window open. With `--json` it prints exactly
  one JSON object on stdout — on failure as well as success — and exits with
  a code saying which kind of failure it was; `idm --help` lists them. A file
  already there is kept and the new one numbered, unless you give a `--name`:
  then that is exactly where it goes.

  The **aria2-compatible interface** lets tools written for aria2 drive
  DivinePulse instead: AriaNg, Motrix, the Android remotes, browser add-ons,
  anything that speaks aria2's JSON-RPC. Switch it on, copy the secret, and
  paste that into the client's "RPC secret" box. It listens on this PC only
  and there is no setting to change that, which is deliberate: unlike the
  web interface it *can* start downloads, so it is not something to expose
  to a network. It will not change settings or shut the program down — those
  belong to whoever is at the window.

## What it does not do

Being straight about this so nothing surprises you:

- **Encrypt the BitTorrent connection.** qBittorrent and most other clients
  can obfuscate the peer protocol, and some people need that because their
  ISP throttles plain BitTorrent, or because a tracker insists on it. The
  engine DivinePulse uses has no implementation of it at all, so this is a
  real gap rather than a setting that is missing.
- **Seed without being asked.** A torrent uploads while it is downloading,
  because that is how you get peers to send to you. Once it finishes it
  stops, unless you turn seeding on in Settings → Torrents and say when it
  should stop — a share returned, a length of time, or both. Leaving
  somebody's connection seeding indefinitely is not a thing to start doing
  on their behalf.
- **DRM-protected video** (Netflix, Prime Video and the like). Not a missing
  feature — it is not possible without the studio's decryption module.
- **Video that comes as separate picture and sound tracks** needs `ffmpeg` to
  join them, and the installer does not include one: it is larger than the
  rest of the app put together, for something most downloads never touch.
  Settings → **Video tools** will fetch it for you, and says how big the
  download is before you agree to it; a copy already on your PATH is used
  instead. Single-track video, and every ordinary file download, work without
  it either way.
- **Removing a file a virus scanner objected to.** DivinePulse hands each
  finished download to Windows Defender and never lets it delete or
  quarantine anything: a detection fails the download, says what was found,
  and leaves the file exactly where it is. Deleting it is then yours to
  decide, from the download's menu in History. Turn the check off in
  Settings if you would rather it did not run. Files over 8 GB are not
  scanned -- reading a disc image twice is a long wait for a verdict -- and
  that is reported as "not scanned" rather than as a clean bill.
- **A download button on videos everywhere.** The browser extension can
  put one on the videos of a site, but only a site you ask for, from its
  popup, while you are looking at it -- it asks for access to that one
  address and registers the script then, so on a browser where nobody has
  asked, nothing of this runs anywhere. On copy-protected video such as
  Netflix the button is there and the download is refused.
- **Learning which connection shape a site prefers.** The number of
  connections and how they are grouped comes from a table, and a download
  now records what it achieved so a later one could use the better shape --
  but acting on that is switched off. The reason is honesty about the
  evidence: two downloads minutes apart over a shared link are not a
  controlled experiment, and the measuring has only been exercised on
  loopback, where the whole argument for one shape over another does not
  apply. The rule is written and tested (a challenger has to be 15% faster,
  short downloads are discarded, nothing is remembered past a run of the
  app); what is missing is a reason to trust it, which is a measurement
  against real sites and not a code change.
- **Reaching the web interface securely, or doing much with it.** Switch
  it on in Settings and other devices on the same network can watch
  downloads and pause, resume or cancel one. That is all it can do: there
  is no route for adding a download, changing a setting, choosing a folder
  or reading a saved password, so a mistake in one of the three routes
  cannot reach a fourth. The link holds a key kept in Windows Credential
  Manager, not in the settings file, and every request must carry it.
  **The connection is not encrypted** -- it is plain HTTP, so anyone who
  can see traffic on the network can read it, the key included. It is for
  a home network, it is off by default, and both the Settings panel and
  the page itself say so rather than offering a certificate that would
  only teach you to click through a browser warning.
- **Importing what is in a list beyond the addresses.** Export writes
  everything still to download, with its mirrors, in the format
  `aria2c --input-file` takes -- so the file is one aria2c will fetch as
  well as one DivinePulse reads back. Import takes that, a bare list of
  addresses, or an `.ef2` exported from IDM. From an `.ef2` the cookies,
  user name and password are deliberately **not** imported: those are
  credentials, and a file that has been passed around should not start
  sending somebody's session to a server because it said to. An entry
  needing a form submission (`postdata`) is skipped rather than fetched,
  since the same address fetched plainly is a different file -- usually a
  login page saved under the right name. A name in a list is reduced to
  its last part, so a list cannot choose where a download lands.
- **Unpacking without being asked, or anything with a password on it.**
  Switch it on in Settings and a finished `.zip`, `.rar` or `.7z` is unpacked
  into a folder of the same name beside it -- numbered if one is already
  there, since two archives of the same name are not the same archive. `.rar`
  and `.7z` are read by a part of Windows 11 (23H2 or later); on an older
  Windows you are told they were not unpacked. An archive in several parts
  (`.part1.rar`, `.r00`, `.7z.001`, `.zip.001`) is unpacked when the last of
  them arrives, if they are in the same folder. The archive is kept. An entry
  whose name points outside that folder, or names a Windows device, or is a
  symbolic link, is skipped rather than written, and the download says how
  many were; an archive that claims to expand to more than a few gigabytes is
  refused before anything is written at all. Off by default, because writing
  files you did not ask for into a folder you did not name is hard to undo.
- **Running a command line when a download finishes.** DivinePulse runs a
  program, not a command. Settings takes the full path to a `.exe` and a list
  of arguments, one per line, and hands each line to the program as one
  argument with no shell in between. That is deliberate: a command line has
  to be parsed back into arguments by something, and a server that names its
  file `x & calc.exe` would then have run a command on your PC. For the same
  reason a `.bat`, `.cmd`, `.ps1` or `.lnk` is refused -- each is read by
  another program that would do that parsing. If you want a script, point the
  hook at the interpreter's own `.exe` and pass the script as an argument.
  The program also cannot live in a folder downloads are saved to, since a
  download could then replace it. `{path}`, `{name}` and `{folder}` are
  filled in. Whatever it exits with, the download is unaffected.
- **macOS and Linux.** Windows only.

## How fast it is

Measured, not asserted: `tests/bench/results/` has the numbers, the machine
they came from, and the commands to repeat them. Against a server shaped
the way a CDN edge is — each connection capped, 30 ms away — DivinePulse
fetched a 128 MiB file at 71.2 MB/s, against 66.7 for `aria2c -x16`, 35.5
for Ghost Downloader and 5.1 for curl — and it reached that without being
told how many connections to open.

Two results there are not flattering and are reported anyway. On a server
that caps the *client* rather than each connection, DivinePulse comes
third — aria2c and Ghost Downloader are about 2.5% faster, though they
make 54 and 48 requests to our 24. And with no latency and no cap at all —
fetching from the same machine — plain curl is 1.7 times faster than
DivinePulse and over twice as fast as the other two, because parallel
downloading is pure overhead when there is nothing to hide.

## If something goes wrong

**The browser says DivinePulse is not reachable.** The app was not running and
could not be started. Open DivinePulse yourself from the Start menu and try the
download again.

**The browser icon says it is not paired.** Click the icon, then approve the
prompt in the app window. A browser you turned down or removed does not ask
again by itself: press **Ask DivinePulse to connect** under the icon.

**A download sits on "Reconnecting".** It is retrying, and the reason it gives
is the server's. It will keep trying; pause it if you would rather stop.

**A download fails with "the server refused the request".** The link has
usually expired. Click **New link** and paste a fresh address.

---

## Building it yourself

Needs the Rust MSVC toolchain and Node.

```powershell
.\make-installer.ps1
```

The installer lands in `target\release\bundle\nsis\`.

`tools\fetch-sidecars.ps1` fetches ffmpeg, yt-dlp and deno into `sidecars\` — the
same job Settings → Video tools does at runtime, from the same manifest —
checking each against the SHA-256 its publisher states before unpacking it
and recording the hash of the program itself in `sidecars\sidecars.lock`.
That second hash is checked again every time one of them is about to run,
so a copy replaced after it was installed is not the one that executes. The
three together come to about 230 MB, which is why they are fetched rather than
kept in the repository, and why the installer does not carry them either.

For development, `register-browser.ps1` points the installed browsers at your
build in `target\release` instead of the installed copy. Run it from an
ordinary PowerShell window — not from inside a sandboxed terminal, whose
registry and AppData writes go to a private copy the browsers never see.
