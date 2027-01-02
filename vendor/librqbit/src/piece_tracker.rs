//! DivinePulse: who is asked for what, one block at a time.
//!
//! As published, a piece belonged to one peer, which asked for all of it at
//! once, and the only way another could help was to take the piece over. That
//! left three things to go wrong: a peer that stopped sending kept the piece, a
//! fast peer with nothing left to do sat beside a slow one finishing, and no one
//! but the owner could use what arrived late.
//!
//! Here every block is somebody's or nobody's. A piece is still begun by one
//! peer and mostly finished by it, which keeps few of them open, but any peer
//! may take blocks nobody has asked for, and at the end of a torrent one that
//! would bring a block much sooner than the peer it was asked of may ask too.
//!
//! A piece is always in exactly one of these:
//! - have: whole and checked
//! - queued: to be begun, or begun and left by everybody
//! - open: somebody is asking for blocks of it
//! - being checked: whole, and neither of the above until its hash is known
//! - not selected

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr},
    time::{Duration, Instant},
};

use buffers::ByteBuf;
use librqbit_core::lengths::{ChunkInfo, ValidPieceIndex};
use peer_binary_protocol::Piece;

use crate::{
    chunk_tracker::{ChunkMarkingResult, ChunkTracker},
    file_info::FileInfo,
    type_aliases::{FileInfos, FilePriorities, PeerHandle},
};

/// The most peers a block is asked of, this side of somebody being overdue.
const ASKED_OF: usize = 2;

/// Somebody who has been asked for a block, and when it ought to be here.
#[derive(Debug, Clone, Copy)]
struct Ask {
    peer: PeerHandle,
    due: Instant,
}

/// A piece somebody is asking for blocks of.
#[derive(Debug)]
struct OpenPiece {
    started: Instant,
    /// Who has been asked for each block. One that is here has nobody.
    asks: Vec<Vec<Ask>>,
    /// Blocks that are neither here nor asked of anybody.
    free: u32,
    /// Peers now working through it.
    hands: u32,
}

/// A peer wanting something to ask for.
pub struct WantBlock<'a, P, R> {
    pub peer: PeerHandle,
    /// When a block asked of this peer now would arrive.
    pub due: Instant,
    pub file_priorities: &'a FilePriorities,
    pub file_infos: &'a FileInfos,
    pub peer_has_piece: P,
    /// How many connected peers have a piece.
    pub copies: R,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Wanted {
    pub block: ChunkInfo,
    /// Whom it had been asked of already.
    pub also_asked: Option<PeerHandle>,
}

/// A piece with its last block in place.
#[derive(Debug, PartialEq, Eq)]
pub struct Whole {
    pub took: Duration,
    /// Whether one peer sent all of it. Nobody else's can be told apart.
    pub from_one: bool,
}

/// What became of a block that was written.
#[derive(Debug, Default)]
pub struct Arrived {
    pub whole: Option<Whole>,
    /// Others asked for the same block, who need not bother.
    pub call_off: Vec<PeerHandle>,
}

pub struct PieceTracker {
    chunks: ChunkTracker,
    open: HashMap<ValidPieceIndex, OpenPiece>,
    /// The piece each peer is working through.
    current: HashMap<PeerHandle, ValidPieceIndex>,
    /// Who sent some of a piece that is not checked yet.
    senders: HashMap<ValidPieceIndex, Vec<PeerHandle>>,
    /// Pieces several peers sent, and wrongly. They are fetched again from one,
    /// which then can be told to be the liar if it is.
    from_one_only: HashSet<ValidPieceIndex>,
}

/// Stands for whoever sent what was here before anybody was watching.
const SOMEBODY: PeerHandle = PeerHandle::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

impl PieceTracker {
    pub fn new(chunks: ChunkTracker) -> Self {
        Self {
            chunks,
            open: HashMap::new(),
            current: HashMap::new(),
            senders: HashMap::new(),
            from_one_only: HashSet::new(),
        }
    }

    pub fn chunks(&self) -> &ChunkTracker {
        &self.chunks
    }

    /// Puts everything open back in the queue, for a pause. What has arrived
    /// of it stays arrived.
    pub fn into_chunks(mut self) -> ChunkTracker {
        for piece in self.open.into_keys() {
            self.chunks.requeue_begun_piece(piece);
        }
        self.chunks
    }

    /// Finds the next block to ask `want.peer` for, and notes that it was.
    ///
    /// `watched` are wanted before anything else, in that order: what somebody
    /// is playing.
    pub fn next_block<P, R>(
        &mut self,
        want: WantBlock<'_, P, R>,
        watched: impl Iterator<Item = ValidPieceIndex>,
    ) -> Option<Wanted>
    where
        P: Fn(ValidPieceIndex) -> bool,
        R: Fn(ValidPieceIndex) -> u32,
    {
        self.next_block_of(&want, watched)
    }

    fn next_block_of<P, R>(
        &mut self,
        want: &WantBlock<'_, P, R>,
        watched: impl Iterator<Item = ValidPieceIndex>,
    ) -> Option<Wanted>
    where
        P: Fn(ValidPieceIndex) -> bool,
        R: Fn(ValidPieceIndex) -> u32,
    {
        // The piece it is in the middle of.
        if let Some(piece) = self.current.get(&want.peer).copied() {
            if let Some(block) = self.take_free(piece, want) {
                return Some(block);
            }
            self.leave(want.peer);
        }

        // What is being watched, whoever else is at it.
        for piece in watched {
            if self.chunks.is_piece_have(piece) || !(want.peer_has_piece)(piece) {
                continue;
            }
            if self.chunks.is_piece_queued(piece) {
                self.begin(piece);
            }
            if let Some(block) = self.join(piece, want) {
                return Some(block);
            }
            if let Some(block) = self.sooner(want, std::iter::once(piece)) {
                return Some(block);
            }
        }

        // Something not begun, or begun and left: those first, since a part of
        // a piece is no use to anybody, then whatever fewest others have. Going
        // from the front instead, everybody ends up holding the same half.
        let next = self
            .chunks
            .iter_queued_pieces(want.file_priorities, want.file_infos)
            .filter(|piece| (want.peer_has_piece)(*piece))
            .min_by_key(|piece| (!self.senders.contains_key(piece), (want.copies)(*piece)));
        if let Some(piece) = next {
            self.begin(piece);
            return self.join(piece, want);
        }

        // Nothing to begin, so help with what is open: the one with most left.
        let helped = self
            .open
            .iter()
            .filter(|(piece, open)| {
                open.free > 0
                    && (want.peer_has_piece)(**piece)
                    && !self.from_one_only.contains(piece)
            })
            .max_by_key(|(_, open)| open.free)
            .map(|(piece, _)| *piece);
        if let Some(piece) = helped {
            return self.join(piece, want);
        }

        let open: Vec<_> = self.open.keys().copied().collect();
        self.sooner(want, open.into_iter())
    }

    /// Finds a long stretch to ask `want.peer` for all at once, of about `bytes`.
    ///
    /// For somebody who has everything and sends what is asked for in order, at
    /// `rate` bytes a second. It is taken from the back of the longest stretch
    /// nobody has begun, which is where it is least in anybody's way; once there
    /// is none, whatever can be helped with.
    pub fn next_stretch<P, R, W>(
        &mut self,
        mut want: WantBlock<'_, P, R>,
        watched: impl Fn() -> W,
        bytes: u64,
        rate: f64,
    ) -> Vec<ChunkInfo>
    where
        P: Fn(ValidPieceIndex) -> bool,
        R: Fn(ValidPieceIndex) -> u32,
        W: Iterator<Item = ValidPieceIndex>,
    {
        let first_due = want.due;
        let due = |before: u64| first_due + Duration::from_secs_f64(before as f64 / rate.max(1.0));
        let lengths = *self.chunks.get_lengths();

        let being_watched = watched().any(|piece| !self.chunks.is_piece_have(piece));
        let mut best: std::ops::Range<u32> = 0..0;
        if !being_watched {
            let mut from = 0;
            for index in 0..=lengths.total_pieces() {
                let fresh = lengths.validate_piece_index(index).is_some_and(|piece| {
                    self.chunks.is_piece_queued(piece) && !self.senders.contains_key(&piece)
                });
                if fresh {
                    continue;
                }
                if index - from > best.end - best.start {
                    best = from..index;
                }
                from = index + 1;
            }
        }
        let mut blocks = Vec::new();
        if !best.is_empty() {
            let pieces = (bytes / u64::from(lengths.default_piece_length())).max(1);
            let from = best.start.max(
                best.end
                    .saturating_sub(pieces.try_into().unwrap_or(u32::MAX)),
            );
            let mut before = 0;
            for index in from..best.end {
                let Some(piece) = lengths.validate_piece_index(index) else {
                    continue;
                };
                self.begin(piece);
                let Some(open) = self.open.get_mut(&piece) else {
                    continue;
                };
                for (block, asks) in lengths.iter_chunk_infos(piece).zip(&mut open.asks) {
                    asks.push(Ask {
                        peer: want.peer,
                        due: due(before),
                    });
                    before += u64::from(block.size);
                    blocks.push(block);
                }
                open.free = 0;
            }
            return blocks;
        }

        // A request for every scrap would be all journey, so a handful together.
        let mut before = 0;
        while before < bytes.min(1 << 20) {
            want.due = due(before);
            let Some(found) = self.next_block_of(&want, watched()) else {
                break;
            };
            before += u64::from(found.block.size);
            blocks.push(found.block);
        }
        blocks.sort_by_key(|block| (block.piece_index.get(), block.chunk_index));
        blocks
    }

    /// Whether there is anything in the queue, whoever has it.
    pub fn nothing_to_begin(&self, priorities: &FilePriorities, infos: &FileInfos) -> bool {
        self.chunks
            .iter_queued_pieces(priorities, infos)
            .next()
            .is_none()
    }

    /// Takes a piece out of the queue.
    fn begin(&mut self, piece: ValidPieceIndex) {
        self.chunks.reserve_needed_piece(piece);
        let all = self.chunks.get_lengths().iter_chunk_infos(piece).count();
        let missing = self.chunks.missing_chunks(piece).len();
        if missing < all {
            self.senders.entry(piece).or_insert_with(|| vec![SOMEBODY]);
        } else {
            self.senders.remove(&piece);
        }
        #[allow(clippy::cast_possible_truncation)]
        self.open.insert(
            piece,
            OpenPiece {
                started: Instant::now(),
                asks: vec![Vec::new(); all],
                free: missing as u32,
                hands: 0,
            },
        );
    }

    /// Makes a piece the one `want.peer` is at, and takes its first free block.
    fn join<P, R>(&mut self, piece: ValidPieceIndex, want: &WantBlock<'_, P, R>) -> Option<Wanted> {
        if self.from_one_only.contains(&piece)
            && self.open.get(&piece).is_some_and(|open| {
                open.hands > 0 || open.asks.iter().flatten().any(|ask| ask.peer != want.peer)
            })
        {
            return None;
        }
        let block = self.take_free(piece, want)?;
        self.open.get_mut(&piece)?.hands += 1;
        self.current.insert(want.peer, piece);
        Some(block)
    }

    fn leave(&mut self, peer: PeerHandle) {
        if let Some(piece) = self.current.remove(&peer)
            && let Some(open) = self.open.get_mut(&piece)
        {
            open.hands = open.hands.saturating_sub(1);
        }
    }

    fn take_free<P, R>(
        &mut self,
        piece: ValidPieceIndex,
        want: &WantBlock<'_, P, R>,
    ) -> Option<Wanted> {
        let open = self.open.get_mut(&piece)?;
        if open.free == 0 {
            return None;
        }
        let here = self.chunks.chunks_here(piece)?;
        let at = (0..open.asks.len()).find(|at| open.asks[*at].is_empty() && !here[*at])?;
        open.asks[at].push(Ask {
            peer: want.peer,
            due: want.due,
        });
        open.free -= 1;
        let block = self.chunks.get_lengths().iter_chunk_infos(piece).nth(at)?;
        Some(Wanted {
            block,
            also_asked: None,
        })
    }

    /// A block somebody else has been asked for that `want.peer` would bring a
    /// good deal sooner. The one that is furthest away.
    fn sooner<P, R>(
        &mut self,
        want: &WantBlock<'_, P, R>,
        among: impl Iterator<Item = ValidPieceIndex>,
    ) -> Option<Wanted>
    where
        P: Fn(ValidPieceIndex) -> bool,
    {
        let now = Instant::now();
        let mine = want.due.saturating_duration_since(now);
        // Two of everything would be paid for with the line, so only where it
        // is clearly worth it. Somebody overdue may never come.
        let worth = mine + mine / 2 + Duration::from_millis(200);
        let mut best: Option<(Duration, ValidPieceIndex, usize)> = None;
        for piece in among {
            if self.from_one_only.contains(&piece) || !(want.peer_has_piece)(piece) {
                continue;
            }
            let Some(open) = self.open.get(&piece) else {
                continue;
            };
            for (at, asks) in open.asks.iter().enumerate() {
                if asks.is_empty() || asks.iter().any(|ask| ask.peer == want.peer) {
                    continue;
                }
                let coming = asks
                    .iter()
                    .map(|ask| match ask.due.checked_duration_since(now) {
                        Some(left) => left,
                        // Late by more than it can be out by.
                        None if now - ask.due > Duration::from_secs(1) => Duration::MAX,
                        None => Duration::ZERO,
                    })
                    .min()
                    .unwrap_or(Duration::MAX);
                if asks.len() >= ASKED_OF && coming != Duration::MAX {
                    continue;
                }
                if coming > worth && best.is_none_or(|(most, ..)| coming > most) {
                    best = Some((coming, piece, at));
                }
            }
        }
        let (_, piece, at) = best?;
        let asks = &mut self.open.get_mut(&piece)?.asks[at];
        let also_asked = asks.first().map(|ask| ask.peer);
        asks.push(Ask {
            peer: want.peer,
            due: want.due,
        });
        let block = self.chunks.get_lengths().iter_chunk_infos(piece).nth(at)?;
        Some(Wanted { block, also_asked })
    }

    /// Forgets everything asked of a peer that will not be sending it: it has
    /// gone, or choked, or gone quiet. Returns whether that left anything for
    /// others to do.
    pub fn release(&mut self, peer: PeerHandle) -> bool {
        self.leave(peer);
        let mut freed = false;
        let mut left = Vec::new();
        for (piece, open) in &mut self.open {
            for asks in &mut open.asks {
                let before = asks.len();
                asks.retain(|ask| ask.peer != peer);
                if asks.len() != before {
                    freed = true;
                    if asks.is_empty() {
                        open.free += 1;
                    }
                }
            }
            if open.hands == 0 && open.asks.iter().all(Vec::is_empty) {
                left.push(*piece);
            }
        }
        for piece in left {
            self.open.remove(&piece);
            if self.from_one_only.contains(&piece) {
                // The next one begins at the beginning, or it would be two again.
                self.chunks.mark_piece_broken_if_not_have(piece);
                self.senders.remove(&piece);
            } else {
                self.chunks.requeue_begun_piece(piece);
            }
        }
        freed
    }

    /// Whether `peer` is still to bring this block: nobody else has, and it has
    /// not been given up on.
    pub fn is_awaited(&self, block: &ChunkInfo, peer: PeerHandle) -> bool {
        self.open.get(&block.piece_index).is_some_and(|open| {
            open.asks[block.chunk_index as usize]
                .iter()
                .any(|ask| ask.peer == peer)
        })
    }

    /// Whether a block that has just come in is still of use, and if so, notes
    /// who sent it. Asked for or not: one that was given up on and comes after
    /// all is as good as any.
    pub fn is_wanted(&mut self, block: &ChunkInfo, peer: PeerHandle) -> bool {
        let piece = block.piece_index;
        let at = block.chunk_index as usize;
        if !self.open.contains_key(&piece) && !self.chunks.is_piece_queued(piece) {
            return false;
        }
        if self.chunks.chunks_here(piece).is_none_or(|here| here[at]) {
            return false;
        }
        if self.from_one_only.contains(&piece)
            && !self
                .open
                .get(&piece)
                .is_some_and(|open| open.asks[at].iter().any(|ask| ask.peer == peer))
        {
            return false;
        }
        let senders = self.senders.entry(piece).or_default();
        if !senders.contains(&peer) {
            senders.push(peer);
        }
        true
    }

    /// Notes that a block is on disk. `None` is a block no torrent of this
    /// shape has.
    pub fn block_written(
        &mut self,
        block: &Piece<ByteBuf<'_>>,
        peer: PeerHandle,
    ) -> Option<Arrived> {
        let info = self.chunks.get_lengths().chunk_info_from_received_data(
            self.chunks
                .get_lengths()
                .validate_piece_index(block.index)?,
            block.begin,
            block.len().try_into().ok()?,
        )?;
        let piece = info.piece_index;
        let queued = self.chunks.is_piece_queued(piece);
        if !queued && !self.open.contains_key(&piece) {
            // Somebody else's copy of it was the last one needed.
            return Some(Arrived::default());
        }
        let was_here = self.chunks.chunks_here(piece)?[info.chunk_index as usize];
        let marked = self.chunks.mark_chunk_downloaded(block)?;

        let mut call_off = Vec::new();
        if let Some(open) = self.open.get_mut(&piece) {
            let asks = std::mem::take(&mut open.asks[info.chunk_index as usize]);
            if asks.is_empty() && !was_here {
                open.free = open.free.saturating_sub(1);
            }
            call_off.extend(
                asks.into_iter()
                    .map(|ask| ask.peer)
                    .filter(|who| *who != peer),
            );
        }

        let whole = matches!(marked, ChunkMarkingResult::Completed).then(|| {
            // Out of everybody's hands while it is checked.
            self.chunks.reserve_needed_piece(piece);
            self.current.retain(|_, at| *at != piece);
            let took = self.open.remove(&piece).map(|open| open.started.elapsed());
            let senders = self.senders.get(&piece).map_or(0, Vec::len);
            Whole {
                took: took.unwrap_or_default(),
                from_one: senders <= 1,
            }
        });
        Some(Arrived { whole, call_off })
    }

    /// The piece is what the torrent says it is.
    pub fn mark_piece_hash_ok(&mut self, piece: ValidPieceIndex) {
        self.senders.remove(&piece);
        self.from_one_only.remove(&piece);
        // Chosen again while it was being checked, it may have been begun again.
        self.open.remove(&piece);
        self.current.retain(|_, at| *at != piece);
        self.chunks.mark_piece_downloaded(piece);
    }

    /// It is not, and is fetched again from the start.
    pub fn mark_piece_hash_failed(&mut self, piece: ValidPieceIndex) {
        if self.senders.remove(&piece).is_some_and(|who| who.len() > 1) {
            self.from_one_only.insert(piece);
        }
        self.chunks.mark_piece_broken_if_not_have(piece);
    }

    /// Update which files are selected for download.
    pub fn update_only_files(
        &mut self,
        file_infos: &FileInfos,
        new_only_files: &HashSet<usize>,
    ) -> anyhow::Result<crate::chunk_tracker::HaveNeededSelected> {
        let hns = self.chunks.update_only_files(file_infos, new_only_files)?;
        // Choosing a file again queues its pieces, and some may be open still
        // from before it was let go. Nobody else is to begin those.
        for piece in self.open.keys() {
            self.chunks.reserve_needed_piece(*piece);
        }
        Ok(hns)
    }

    /// Update per-file have bytes when a piece completes. Returns remaining bytes for the file.
    pub fn update_file_have_on_piece_completed(
        &mut self,
        piece_id: ValidPieceIndex,
        file_id: usize,
        file_info: &FileInfo,
    ) -> u64 {
        self.chunks
            .update_file_have_on_piece_completed(piece_id, file_id, file_info)
    }

    /// Flush the have pieces bitfield to disk.
    pub fn flush_have_pieces(&mut self, flush_async: bool) -> anyhow::Result<()> {
        self.chunks.get_have_pieces_mut().flush(flush_async)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bitv::BitV as _, type_aliases::BF};
    use librqbit_core::lengths::Lengths;

    const BLOCK: u32 = 16384;

    fn peer(id: u8) -> PeerHandle {
        PeerHandle::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, id)), 6881)
    }

    /// A torrent of one file, and whoever is asked of it.
    struct Bench {
        tracker: PieceTracker,
        files: FileInfos,
        order: FilePriorities,
    }

    impl Bench {
        fn new(pieces: u32, blocks_each: u32) -> Self {
            let lengths =
                Lengths::new(u64::from(pieces * blocks_each * BLOCK), blocks_each * BLOCK).unwrap();
            let files = vec![FileInfo {
                relative_filename: "test.dat".into(),
                offset_in_torrent: 0,
                len: lengths.total_length(),
                piece_range: 0..pieces,
                attrs: Default::default(),
            }];
            let none = || {
                BF::from_boxed_slice(vec![0u8; lengths.piece_bitfield_bytes()].into_boxed_slice())
            };
            let mut all = none();
            all[..pieces as usize].fill(true);
            let chunks = ChunkTracker::new(none().into_dyn(), all, lengths, &files).unwrap();
            Self {
                tracker: PieceTracker::new(chunks),
                files,
                order: vec![0],
            }
        }

        fn piece(&self, index: u32) -> ValidPieceIndex {
            self.tracker
                .chunks()
                .get_lengths()
                .validate_piece_index(index)
                .unwrap()
        }

        /// What `id` is asked for, when it takes `due_in` seconds to bring a
        /// block: the piece, the block in it, and whom it was asked of before.
        fn ask(&mut self, id: u8, due_in: f64) -> Option<(u32, u32, Option<PeerHandle>)> {
            self.ask_where(id, due_in, |_| true, |_| 1, &[])
        }

        fn ask_where(
            &mut self,
            id: u8,
            due_in: f64,
            has: impl Fn(u32) -> bool,
            copies: impl Fn(u32) -> u32,
            watched: &[u32],
        ) -> Option<(u32, u32, Option<PeerHandle>)> {
            let watched: Vec<_> = watched.iter().map(|piece| self.piece(*piece)).collect();
            let want = WantBlock {
                peer: peer(id),
                due: Instant::now() + Duration::from_secs_f64(due_in),
                file_priorities: &self.order,
                file_infos: &self.files,
                peer_has_piece: |piece: ValidPieceIndex| has(piece.get()),
                copies: |piece: ValidPieceIndex| copies(piece.get()),
            };
            self.tracker
                .next_block(want, watched.into_iter())
                .map(|w| (w.block.piece_index.get(), w.block.chunk_index, w.also_asked))
        }

        /// `id` sends a block. `None` if it was no longer of any use.
        fn send(&mut self, id: u8, piece: u32, block: u32) -> Option<Arrived> {
            let info = self
                .tracker
                .chunks()
                .get_lengths()
                .iter_chunk_infos(self.piece(piece))
                .nth(block as usize)
                .unwrap();
            if !self.tracker.is_wanted(&info, peer(id)) {
                return None;
            }
            let bytes = vec![0u8; BLOCK as usize];
            self.tracker
                .block_written(&Piece::from_data(piece, block * BLOCK, &bytes), peer(id))
        }
    }

    #[test]
    fn a_peer_works_through_one_piece_before_beginning_another() {
        let mut b = Bench::new(4, 2);
        let asked: Vec<_> = (0..4).map(|_| b.ask(1, 1.0).unwrap()).collect();
        assert_eq!(
            asked,
            [(0, 0, None), (0, 1, None), (3, 0, None), (3, 1, None)]
        );
        // And nobody else is put on the same ones while there are others.
        assert_eq!(b.ask(2, 1.0), Some((1, 0, None)));
    }

    #[test]
    fn only_what_a_peer_has_is_asked_of_it() {
        let mut b = Bench::new(4, 1);
        assert_eq!(
            b.ask_where(1, 1.0, |p| p == 2, |_| 1, &[]),
            Some((2, 0, None))
        );
        assert_eq!(b.ask_where(1, 1.0, |p| p == 2, |_| 1, &[]), None);
        // Nor is it asked to hurry along something it does not have.
        assert_eq!(b.ask_where(2, 0.0, |_| false, |_| 1, &[]), None);
    }

    #[test]
    fn what_fewest_have_goes_first() {
        let mut b = Bench::new(5, 1);
        let copies = |p: u32| if p == 2 { 1 } else { 9 };
        assert_eq!(b.ask_where(1, 1.0, |_| true, copies, &[]).unwrap().0, 2);
    }

    #[test]
    fn what_is_being_watched_goes_before_everything() {
        let mut b = Bench::new(5, 2);
        let copies = |p: u32| if p == 2 { 1 } else { 9 };
        assert_eq!(
            b.ask_where(1, 1.0, |_| true, copies, &[3, 1]),
            Some((3, 0, None))
        );
        // By several at once, if need be.
        assert_eq!(
            b.ask_where(2, 1.0, |_| true, copies, &[3, 1]),
            Some((3, 1, None))
        );
        assert_eq!(
            b.ask_where(3, 1.0, |_| true, copies, &[3, 1]),
            Some((1, 0, None))
        );
    }

    #[test]
    fn a_piece_somebody_left_is_gone_on_with_by_another() {
        let mut b = Bench::new(3, 3);
        b.ask(1, 1.0);
        b.ask(1, 1.0);
        b.send(1, 0, 0).unwrap();
        assert!(b.tracker.release(peer(1)));
        // Before anything nobody has begun, and only what is missing of it.
        assert_eq!(b.ask(2, 1.0), Some((0, 1, None)));
        assert_eq!(b.ask(2, 1.0), Some((0, 2, None)));
        assert_eq!(b.ask(2, 1.0).unwrap().0, 2);
        b.send(2, 0, 1).unwrap();
        let whole = b.send(2, 0, 2).unwrap().whole.unwrap();
        assert!(!whole.from_one);
    }

    #[test]
    fn nothing_is_freed_by_a_peer_that_was_asked_nothing() {
        let mut b = Bench::new(1, 1);
        assert!(!b.tracker.release(peer(1)));
        b.ask(1, 1.0);
        assert!(!b.tracker.release(peer(2)));
        assert!(b.tracker.release(peer(1)));
    }

    #[test]
    fn at_the_end_the_idle_help_with_what_is_open() {
        let mut b = Bench::new(1, 4);
        assert_eq!(b.ask(1, 9.0), Some((0, 0, None)));
        assert_eq!(b.ask(2, 9.0), Some((0, 1, None)));
        assert_eq!(b.ask(1, 9.0), Some((0, 2, None)));
        assert_eq!(b.ask(2, 9.0), Some((0, 3, None)));
    }

    #[test]
    fn a_block_is_asked_of_two_only_when_the_second_is_much_sooner() {
        let mut b = Bench::new(1, 1);
        assert_eq!(b.ask(1, 10.0), Some((0, 0, None)));
        assert_eq!(b.ask(2, 9.0), None);
        assert_eq!(b.ask(3, 1.0), Some((0, 0, Some(peer(1)))));
        // Two is enough, and never the same one twice.
        assert_eq!(b.ask(4, 0.1), None);
        assert_eq!(b.ask(3, 0.1), None);

        // Whoever is first, the other is told not to bother.
        let block = b
            .tracker
            .chunks()
            .get_lengths()
            .iter_chunk_infos(b.piece(0))
            .next()
            .unwrap();
        assert!(b.tracker.is_awaited(&block, peer(3)));
        let arrived = b.send(1, 0, 0).unwrap();
        assert!(!b.tracker.is_awaited(&block, peer(3)));
        assert_eq!(arrived.call_off, [peer(3)]);
        assert!(arrived.whole.unwrap().from_one);
        assert!(b.send(3, 0, 0).is_none());
    }

    #[test]
    fn somebody_overdue_is_not_waited_for() {
        let mut b = Bench::new(1, 1);
        let long_ago = Instant::now() - Duration::from_secs(3);
        b.ask(1, 1.0);
        b.tracker
            .open
            .get_mut(&b.tracker.current[&peer(1)])
            .unwrap()
            .asks[0][0]
            .due = long_ago;
        assert_eq!(b.ask(2, 60.0), Some((0, 0, Some(peer(1)))));
    }

    #[test]
    fn a_block_that_comes_after_all_is_used() {
        let mut b = Bench::new(2, 2);
        b.ask(1, 1.0);
        b.ask(1, 1.0);
        b.tracker.release(peer(1));
        // Nobody has taken it on, and the first peer sends the lot.
        assert!(b.send(1, 0, 0).unwrap().whole.is_none());
        assert!(b.send(1, 0, 1).unwrap().whole.unwrap().from_one);
        // It is being checked, so it is nobody's to begin.
        assert_eq!(b.ask(2, 1.0).unwrap().0, 1);
        b.tracker.mark_piece_hash_ok(b.piece(0));
        assert!(b.tracker.chunks().is_piece_have(b.piece(0)));
        assert!(b.send(1, 0, 0).is_none());
    }

    #[test]
    fn a_wrong_piece_from_several_is_fetched_again_from_one() {
        let mut b = Bench::new(1, 2);
        assert_eq!(b.ask(1, 1.0), Some((0, 0, None)));
        assert_eq!(b.ask(2, 1.0), Some((0, 1, None)));
        b.send(1, 0, 0).unwrap();
        assert!(!b.send(2, 0, 1).unwrap().whole.unwrap().from_one);
        b.tracker.mark_piece_hash_failed(b.piece(0));

        assert_eq!(b.ask(3, 9.0), Some((0, 0, None)));
        assert_eq!(b.ask(4, 0.0), None, "nobody helps, however quick");
        assert!(b.send(1, 0, 1).is_none(), "nor is anything else let in");
        // That one leaves, and the next begins again from nothing.
        b.send(3, 0, 0).unwrap();
        b.tracker.release(peer(3));
        assert_eq!(b.ask(4, 1.0), Some((0, 0, None)));
        assert_eq!(b.ask(4, 1.0), Some((0, 1, None)));
        b.send(4, 0, 0).unwrap();
        assert!(b.send(4, 0, 1).unwrap().whole.unwrap().from_one);
    }

    #[test]
    fn a_long_stretch_is_taken_where_nobody_is() {
        let mut b = Bench::new(10, 2);
        b.ask(1, 1.0);
        assert_eq!(
            b.ask_where(1, 1.0, |p| p == 4, |_| 1, &[]),
            Some((0, 1, None))
        );
        assert_eq!(
            b.ask_where(1, 1.0, |p| p == 4, |_| 1, &[]),
            Some((4, 0, None))
        );
        let stretch = |b: &mut Bench, pieces: u32, watched: &[u32]| {
            let watched: Vec<_> = watched.iter().map(|piece| b.piece(*piece)).collect();
            let want = WantBlock {
                peer: peer(9),
                due: Instant::now(),
                file_priorities: &b.order,
                file_infos: &b.files,
                peer_has_piece: |_| true,
                copies: |_| 1,
            };
            b.tracker
                .next_stretch(
                    want,
                    || watched.iter().copied(),
                    u64::from(pieces * 2 * BLOCK),
                    1e6,
                )
                .iter()
                .map(|block| (block.piece_index.get(), block.chunk_index))
                .collect::<Vec<_>>()
        };
        // The end of the longest, in order, and whole pieces.
        assert_eq!(stretch(&mut b, 2, &[]), [(8, 0), (8, 1), (9, 0), (9, 1)]);
        // All of one shorter than was asked for.
        let all: Vec<_> = (1..4).flat_map(|piece| [(piece, 0), (piece, 1)]).collect();
        assert_eq!(stretch(&mut b, 9, &[]), all);
        // What is being watched comes first here too.
        assert_eq!(stretch(&mut b, 1, &[6])[..2], [(6, 0), (6, 1)]);
    }

    #[test]
    fn a_pause_keeps_what_has_come() {
        let mut b = Bench::new(2, 2);
        b.ask(1, 1.0);
        b.send(1, 0, 0).unwrap();
        assert_eq!(b.tracker.chunks().bytes_in_part_pieces(), u64::from(BLOCK));
        let Bench {
            tracker,
            files,
            order,
        } = b;
        let tracker = PieceTracker::new(tracker.into_chunks());
        let mut b = Bench {
            tracker,
            files,
            order,
        };
        // In the queue's own order, for nobody remembers that it was begun.
        assert_eq!(b.ask(2, 1.0), Some((0, 1, None)));
        // And whoever finishes it is not blamed for the rest.
        assert!(!b.send(2, 0, 1).unwrap().whole.unwrap().from_one);
    }

    #[test]
    fn letting_a_file_go_and_choosing_it_again_loses_nothing() {
        let mut b = Bench::new(2, 2);
        b.ask(1, 1.0);
        b.send(1, 0, 0).unwrap();
        b.tracker
            .update_only_files(&b.files, &HashSet::new())
            .unwrap();
        b.tracker
            .update_only_files(&b.files, &HashSet::from([0]))
            .unwrap();
        // The first piece is open still, and the second is there to begin.
        assert_eq!(b.ask(2, 1.0), Some((1, 0, None)));
        assert_eq!(b.ask(1, 1.0), Some((0, 1, None)));
        assert!(b.send(1, 0, 1).unwrap().whole.unwrap().from_one);
    }
}
