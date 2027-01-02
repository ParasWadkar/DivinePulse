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

2. **Blocks are handed out one at a time, and not pieces** (`PieceTracker`,
   written anew). A piece belonged to one peer, and a quicker one that was idle
   took all of it over. Now a peer works through one piece and begins another
   while there are any. After that the idle help with what is open. A block is
   asked of a second peer only when that one would bring it a good deal sooner
   or the first is overdue, and whoever loses is told not to bother.

3. **What fewest peers have is fetched first** (`PeerStates::copies_of`). It was
   fetched from front to back.

4. **When a piece from two peers fails its check, neither is dropped**, since
   there is no telling which was wrong. It is fetched again from the start.
   Such a piece also leaves the average that decides who is quick alone.

5. **Files get names Windows can hold** (`file_info::local_names`), each one
   its own. A name with a `?` in it failed the whole torrent, one with a `:`
   put the file where nobody would find it, and one beginning `C:` was not
   written to the torrent's folder at all.

6. **What a peer was asked for is somebody else's once it chokes**
   (`on_i_am_choked`). By the protocol a choke throws requests away. They were
   waited for all the same and asked of nobody, so the peer fell silent, was
   taken for dead and was hung up on.

7. **Silence is not death** (`PeerConnection::manage_peer`, `mind_the_silence`).
   A peer was hung up on after ten quiet seconds, and one that has choked us has
   nothing to say for much longer. Only one that owes blocks is held to
   anything: others are asked after 10 s, and it is hung up on after 60.

8. **Each peer is asked for two seconds of its own speed** (`PeerFlowControl`),
   and never much more than it has shown it can send. It was 128 blocks of
   everybody.

9. **A pause keeps the blocks of unfinished pieces** (`into_chunks`).

10. **Web servers are fetched from** (`web_seed.rs`, `web_seeds_in`,
    `ManagedTorrent::set_web_seeds`; BEP 19): the `url-list` of a torrent and
    the `ws` of a magnet. Not one on this network with a question mark in its
    address, nor one that redirects here from outside.

11. **A few peers are sent to properly** (`slots.rs`), those who send most here
    and one more by turns. Everybody was unchoked, and what each got was too
    little for any of them to answer in kind.

12. **A peer that gives nothing makes room** when others are waiting: after 20
    seconds if it never has, and a minute if it did once (`room_for_a_peer`).
    There is room for 200 rather than 128.

Measured by `tests/bench/swarm.mjs`; the results are in
`tests/bench/results/README.md`.

To run the library's own tests, which the workspace's do not include:

    cargo test --lib --no-default-features --features rust-tls

from this folder.
