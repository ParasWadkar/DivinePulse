# What is different here

This is [librqbit](https://github.com/ikatson/rqbit) 9.1.0 by Igor Katson, as
published on crates.io, under the Apache License 2.0 in `LICENSE`. DivinePulse
changes it as follows. Everything changed is marked `DivinePulse:` where it is
declared. The web interface, the examples and the lock file are left out.

1. **A torrent waits for a gate before each request** (`limits::DownloadGate`,
   `SessionOptions::download_gate`, `ManagedTorrent::set_download_gate`). Its
   own limits are fixed when a torrent is added and know nothing of downloads
   that are not torrents. With the gate, a torrent goes through the same limit
   as everything else in the app, and that limit can be changed while it runs.

2. **A piece taken over from another peer is gone on with, not begun again**
   (`PieceTracker::chunks_to_request`). When a quick peer took a piece from a
   slow one it asked for all of it, including what was already on disk. The
   same goes for a piece whose peer hung up.

3. **A peer whose piece was taken stops asking for the rest of it**
   (`still_ours`, in `torrent_state/live/mod.rs`).

4. **When a piece from two peers fails its check, neither is dropped**, since
   there is no telling which was wrong. It is fetched again from the start.
   Such a piece also leaves the average that decides who is quick alone.

5. **Files get names Windows can hold** (`file_info::local_names`), each one
   its own. A name with a `?` in it failed the whole torrent, one with a `:`
   put the file where nobody would find it, and one beginning `C:` was not
   written to the torrent's folder at all.

Measured with one quick peer and five slow ones, by the test
`slow_peers_cost_little_beside_a_quick_one` in `crates/idm-torrent`: 12.1% of
the torrent was fetched twice before and 3.4% after, and it finished in 3.9
seconds rather than 4.3.

To run the library's own tests, which the workspace's do not include:

    cargo test --lib --no-default-features --features rust-tls

from this folder.
