//! Chunked coinbase fields and paged transaction ids (CHIP-2026-12 Stratum
//! V2 for Bitcoin Cash, "Chunking Rules"). A field longer than its core
//! B0_64K goes as chunk frames ahead of its core message, which carries the
//! rest; a declaration of more than 65,535 transactions goes as pages ahead
//! of its DeclareMiningJob. `split` is the sender's side, `Sequences` and
//! `Pages` the receiver's; none does I/O.

use super::extensions::{CORE_FIELD_MAX, FRAME_MAX, SEQ_MAX};
use std::collections::VecDeque;

// What: the sender's split of a coinbase field: none when it fits its core
// B0_64K (the exchange is then byte for byte core Stratum V2); otherwise
// chunks of as many bytes as one frame carries after the key and the U24
// length (`head`), until at most 65,535 bytes are left for the core field.
// Every chunk but the last carries a whole frame, so at least 65,535 bytes.
// Why: CHIP rules 3 and 4: no chunks for a field that fits, chunks
// otherwise, every chunk except the last at least 65,535 bytes and close to
// the U24 limit. A sender that keeps this stays within every receiver's
// count cap.
// Look here if: a receiver closes on a chunk count, or a 65,535-byte field
// goes in chunks.
/// The chunks of `field` ahead of its core message, and the core field's
/// bytes; `head` is what precedes the chunk in its frame.
pub fn split(field: &[u8], head: usize) -> (Vec<&[u8]>, &[u8]) {
    let most = FRAME_MAX.saturating_sub(head).max(CORE_FIELD_MAX + 1);
    let mut chunks = Vec::new();
    let mut rest = field;
    while rest.len() > CORE_FIELD_MAX {
        let (chunk, tail) = rest.split_at(most.min(rest.len()));
        chunks.push(chunk);
        rest = tail;
    }
    (chunks, rest)
}

/// The most chunks one coinbase sequence may have:
/// `max(16, ceil(max_coinbase_size / 65535) + 1)`.
pub fn chunk_cap(max_coinbase_size: u64) -> usize {
    let per = CORE_FIELD_MAX as u64;
    usize::try_from(max_coinbase_size.div_ceil(per).saturating_add(1))
        .unwrap_or(usize::MAX)
        .max(16)
}

/// The most transactions one declaration lists: `floor(size_limit /
/// min_tx_size)`.
pub fn declared_cap(size_limit: u64, min_tx_size: u64) -> usize {
    usize::try_from(size_limit / min_tx_size.max(1)).unwrap_or(usize::MAX)
}

/// The most 0x01 pages one declaration may have:
/// `max(16, ceil(floor(size_limit / min_tx_size) / 65535) + 1)`.
pub fn page_cap(size_limit: u64, min_tx_size: u64) -> usize {
    declared_cap(size_limit, min_tx_size)
        .div_ceil(SEQ_MAX)
        .saturating_add(1)
        .max(16)
}

/// Keys whose ending message arrived, remembered so a late chunk for one
/// closes the connection. Bounded: the oldest are forgotten.
const ENDED_KEPT: usize = 1_024;

/// One open sequence: its key, its bytes so far, its chunk count.
struct Open<K> {
    key: K,
    bytes: Vec<u8>,
    chunks: usize,
}

// What: a receiver's open chunk sequences of one kind, keyed as the CHIP
// keys them (a request id, a channel and request or job id, a template id).
// A chunk is refused, and the connection closes, when it is empty; when its
// key's ending message already arrived; when it would open a sequence past
// the open-sequence cap; when it passes the chunk-count cap; or when the
// bytes so far pass `max_coinbase_size`. The ending message's field is
// appended to the chunks and checked against `max_coinbase_size` before the
// field is used.
// Why: CHIP "Chunking Rules" 1, 2 and 5 to 8; buffering is bounded by the
// open-sequence cap times the coinbase limit.
// Look here if: a large coinbase is refused, or a peer can make this end
// buffer without bound.
/// The open chunk sequences of one kind on one connection.
pub struct Sequences<K> {
    open: Vec<Open<K>>,
    ended: VecDeque<K>,
    /// The most sequences open at once; none for 0x07, whose stale
    /// sequences are dropped instead.
    max_open: Option<usize>,
}

impl<K: Copy + Eq> Sequences<K> {
    pub fn new(max_open: Option<usize>) -> Self {
        Self {
            open: Vec::new(),
            ended: VecDeque::new(),
            max_open,
        }
    }

    /// Sequences open now.
    pub fn open(&self) -> usize {
        self.open.len()
    }

    /// Whether `key` has a sequence open.
    pub fn is_open(&self, key: K) -> bool {
        self.open.iter().any(|open| open.key == key)
    }

    /// The keys with a sequence open.
    pub fn keys(&self) -> impl Iterator<Item = K> + '_ {
        self.open.iter().map(|open| open.key)
    }

    /// A chunk for `key`. `others` counts sequences of another kind that
    /// share the open-sequence cap (0x01 pages beside 0x05 chunks).
    pub fn chunk(
        &mut self,
        key: K,
        chunk: &[u8],
        max_coinbase_size: u64,
        others: usize,
    ) -> Result<(), &'static str> {
        if chunk.is_empty() {
            return Err("an empty chunk");
        }
        if self.ended.contains(&key) {
            return Err("a chunk after its sequence ended");
        }
        let index = self.open.iter().position(|open| open.key == key);
        if index.is_none()
            && self
                .max_open
                .is_some_and(|most| self.open.len() + others >= most)
        {
            return Err("too many chunk sequences open");
        }
        let (chunks, bytes) = index.map_or((0, 0), |index| {
            (self.open[index].chunks, self.open[index].bytes.len())
        });
        if chunks + 1 > chunk_cap(max_coinbase_size) {
            return Err("too many chunks in one sequence");
        }
        if (bytes + chunk.len()) as u64 > max_coinbase_size {
            return Err("chunks over the coinbase size limit");
        }
        let index = index.unwrap_or_else(|| {
            self.open.push(Open {
                key,
                bytes: Vec::new(),
                chunks: 0,
            });
            self.open.len() - 1
        });
        let open = &mut self.open[index];
        open.chunks += 1;
        open.bytes.extend_from_slice(chunk);
        Ok(())
    }

    /// The ending message of `key` with its field `tail`: the whole field,
    /// the chunks first. Refused when the whole is over
    /// `max_coinbase_size`.
    pub fn end(
        &mut self,
        key: K,
        tail: &[u8],
        max_coinbase_size: u64,
    ) -> Result<Vec<u8>, &'static str> {
        let mut field = match self.open.iter().position(|open| open.key == key) {
            Some(index) => self.open.remove(index).bytes,
            None => Vec::new(),
        };
        self.remember(key);
        if (field.len() + tail.len()) as u64 > max_coinbase_size {
            return Err("a coinbase field over the coinbase size limit");
        }
        field.extend_from_slice(tail);
        Ok(field)
    }

    /// Drops every open sequence `stale` names, without ending it (0x07
    /// sequences of jobs a newer job or parent replaced).
    pub fn drop_where(&mut self, stale: impl Fn(&K) -> bool) {
        self.open.retain(|open| !stale(&open.key));
    }

    /// Forgets every key `gone` names, open or ended: the key's channel
    /// closed, and a new channel may use its ids again.
    pub fn forget(&mut self, gone: impl Fn(&K) -> bool) {
        self.open.retain(|open| !gone(&open.key));
        self.ended.retain(|key| !gone(key));
    }

    fn remember(&mut self, key: K) {
        if !self.ended.contains(&key) {
            if self.ended.len() >= ENDED_KEPT {
                self.ended.pop_front();
            }
            self.ended.push_back(key);
        }
    }
}

/// One declaration's pages so far.
struct Paged {
    request: u32,
    txids: Vec<[u8; 32]>,
    pages: usize,
}

// What: a Job Declaration server's 0x01 pages, keyed by request id. A page
// is refused, and the connection closes, when it is empty; when its
// DeclareMiningJob already arrived; when it would open a ninth pending
// request id (counted with the 0x05 sequences); when it passes the page
// cap; or when the ids so far pass `floor(size_limit / min_tx_size)`. The
// DeclareMiningJob's own list is appended and checked against the same
// bound.
// Why: CHIP "0x01 DeclareMiningJob.Transactions" rule 3 and "Chunking
// Rules" 1, 5, 7 and 8.
// Look here if: a large declaration closes the connection, or pages are
// buffered without bound.
/// A Job Declaration connection's pending 0x01 pages.
#[derive(Default)]
pub struct Pages {
    open: Vec<Paged>,
    ended: VecDeque<u32>,
}

/// Pending request ids one Job Declaration connection may hold, 0x01 and
/// 0x05 together.
pub const PENDING_DECLARATIONS: usize = 8;

impl Pages {
    /// Request ids with pages pending.
    pub fn open(&self) -> usize {
        self.open.len()
    }

    /// Whether `request` has pages pending.
    pub fn is_open(&self, request: u32) -> bool {
        self.open.iter().any(|paged| paged.request == request)
    }

    /// The request ids with pages pending.
    pub fn keys(&self) -> impl Iterator<Item = u32> + '_ {
        self.open.iter().map(|paged| paged.request)
    }

    /// A page of `txids` for `request`; `others` counts the 0x05 sequences
    /// pending for other request ids.
    pub fn page(
        &mut self,
        request: u32,
        txids: &[[u8; 32]],
        size_limit: u64,
        min_tx_size: u64,
        others: usize,
    ) -> Result<(), &'static str> {
        if txids.is_empty() {
            return Err("an empty transaction page");
        }
        if self.ended.contains(&request) {
            return Err("a transaction page after its declaration");
        }
        let index = self.open.iter().position(|paged| paged.request == request);
        if index.is_none() && self.open.len() + others >= PENDING_DECLARATIONS {
            return Err("too many declarations pending");
        }
        let (pages, count) = index.map_or((0, 0), |index| {
            (self.open[index].pages, self.open[index].txids.len())
        });
        if pages + 1 > page_cap(size_limit, min_tx_size) {
            return Err("too many transaction pages");
        }
        if count + txids.len() > declared_cap(size_limit, min_tx_size) {
            return Err("more transactions than a block holds");
        }
        let index = index.unwrap_or_else(|| {
            self.open.push(Paged {
                request,
                txids: Vec::new(),
                pages: 0,
            });
            self.open.len() - 1
        });
        let paged = &mut self.open[index];
        paged.pages += 1;
        paged.txids.extend_from_slice(txids);
        Ok(())
    }

    /// The DeclareMiningJob of `request` with its own `txids`: the whole
    /// list, pages first, refused past `floor(size_limit / min_tx_size)`.
    pub fn end(
        &mut self,
        request: u32,
        txids: &[[u8; 32]],
        size_limit: u64,
        min_tx_size: u64,
    ) -> Result<Vec<[u8; 32]>, &'static str> {
        let mut list = match self.open.iter().position(|paged| paged.request == request) {
            Some(index) => self.open.remove(index).txids,
            None => Vec::new(),
        };
        if !self.ended.contains(&request) {
            if self.ended.len() >= ENDED_KEPT {
                self.ended.pop_front();
            }
            self.ended.push_back(request);
        }
        if list.len() + txids.len() > declared_cap(size_limit, min_tx_size) {
            return Err("more transactions than a block holds");
        }
        list.extend_from_slice(txids);
        Ok(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // What: the sender's split at the core field's edge and past one frame:
    // 65,535 bytes go whole in the core field, 65,536 in one chunk; a
    // 1,000,000-byte coinbase in one chunk; 17,000,000 bytes (a synthetic
    // upgrade above 16 MiB) in two chunks, the first a whole frame. Every
    // chunk but the last carries at least 65,535 bytes, and the count stays
    // within the receiver's cap (CHIP conformance CB-01, CB-02, CB-04).
    #[test]
    fn a_field_is_chunked_only_past_its_core_field() {
        let head = 7;
        for (size, chunks) in [
            (0, 0),
            (65_535, 0),
            (65_536, 1),
            (1_000_000, 1),
            (FRAME_MAX - head, 1),
            (FRAME_MAX - head + 1, 1),
            (FRAME_MAX - head + 65_536, 2),
            (17_000_000, 2),
        ] {
            let field: Vec<u8> = (0..size).map(|i| i as u8).collect();
            let (split_chunks, tail) = split(&field, head);
            assert_eq!(split_chunks.len(), chunks, "{size}");
            assert!(tail.len() <= CORE_FIELD_MAX, "{size}");
            let joined: Vec<u8> = split_chunks
                .concat()
                .into_iter()
                .chain(tail.to_vec())
                .collect();
            assert_eq!(joined, field, "{size}");
            assert!(split_chunks
                .iter()
                .all(|chunk| chunk.len() + head <= FRAME_MAX));
            if let Some((_, earlier)) = split_chunks.split_last() {
                assert!(earlier.iter().all(|chunk| chunk.len() >= CORE_FIELD_MAX));
            }
            assert!(split_chunks.len() <= chunk_cap(size.max(1) as u64));
        }
    }

    // What: the count caps of the CHIP's rule 5, at their edges: 17 chunks
    // for a 1,000,000-byte coinbase limit, 258 for 16,777,216 bytes, at
    // least 16; 16 pages at a 32,000,000-byte block, 20 at 80,000,000.
    #[test]
    fn the_count_caps_follow_the_chip() {
        assert_eq!(chunk_cap(1_000_000), 17);
        assert_eq!(chunk_cap(16_777_216), 258);
        assert_eq!(chunk_cap(65_535), 16);
        assert_eq!(chunk_cap(65_535 * 15), 16);
        assert_eq!(chunk_cap(65_535 * 15 + 1), 17);
        assert_eq!(declared_cap(32_000_000, 65), 492_307);
        assert_eq!(declared_cap(64_000_000, 65), 984_615);
        assert_eq!(declared_cap(3_200_000, 65), 49_230);
        assert_eq!(page_cap(32_000_000, 65), 16);
        assert_eq!(page_cap(80_000_000, 65), 20);
    }

    // What: a sequence at its chunk cap is taken and one more chunk closes;
    // an empty chunk closes; the whole field is the chunks then the core
    // field, refused one byte over the coinbase limit; a chunk after the
    // ending message closes; a ninth open sequence closes (CB-10, CB-09).
    #[test]
    fn sequences_hold_the_chip_bounds() {
        let limit = 1_000_000;
        let mut sequences = Sequences::new(Some(8));
        for _ in 0..chunk_cap(limit) {
            sequences.chunk(1u32, &[1], limit, 0).unwrap();
        }
        assert!(sequences.chunk(1, &[1], limit, 0).is_err());
        let mut sequences = Sequences::new(Some(8));
        assert!(sequences.chunk(1u32, &[], limit, 0).is_err());
        sequences.chunk(2, &vec![7; 600_000], limit, 0).unwrap();
        assert_eq!(
            sequences.end(2, &[8; 400_000], limit).unwrap().len(),
            1_000_000
        );
        assert!(sequences.chunk(2, &[1], limit, 0).is_err());
        sequences.chunk(3, &vec![7; 600_000], limit, 0).unwrap();
        assert!(sequences.end(3, &[8; 400_001], limit).is_err());
        let mut sequences = Sequences::new(Some(8));
        assert!(sequences
            .chunk(4u32, &vec![7; 1_000_001], limit, 0)
            .is_err());
        for key in 0..8u32 {
            sequences.chunk(key + 10, &[1], limit, 0).unwrap();
        }
        assert!(sequences.chunk(99, &[1], limit, 0).is_err());
        // Sequences of another kind count against the same cap.
        let mut sequences = Sequences::new(Some(8));
        for key in 0..7u32 {
            sequences.chunk(key, &[1], limit, 0).unwrap();
        }
        assert!(sequences.chunk(7, &[1], limit, 1).is_err());
        // No chunks: the core field alone, still checked.
        let mut sequences = Sequences::<u32>::new(Some(8));
        assert_eq!(sequences.end(5, &[1; 65_535], limit).unwrap().len(), 65_535);
        assert!(sequences.end(6, &[1; 65_535], 65_534).is_err());
        // 0x07: no cap on open sequences; stale ones are dropped.
        let mut jobs = Sequences::new(None);
        for job in 0..100u32 {
            jobs.chunk((1u32, job), &[1], limit, 0).unwrap();
        }
        jobs.drop_where(|(_, job)| *job < 99);
        assert_eq!(jobs.open(), 1);
        // A closed channel's ids start over; another channel's stay ended.
        jobs.end((1, 99), &[], limit).unwrap();
        jobs.end((2, 99), &[], limit).unwrap();
        assert!(jobs.chunk((1, 99), &[1], limit, 0).is_err());
        jobs.forget(|(channel, _)| *channel == 1);
        jobs.chunk((1, 99), &[1], limit, 0).unwrap();
        assert!(jobs.chunk((2, 99), &[1], limit, 0).is_err());
    }

    // What: pages up to floor(size_limit / 65) ids are taken, one more
    // closes, whether it arrives in a page or in DeclareMiningJob's own list
    // (JD-05, JD-06: 492,307 at the 32,000,000-byte floor, as 7 full pages
    // and 33,562 ids in DeclareMiningJob); the page cap at its edge; an
    // empty page, a page after its declaration and a ninth pending request
    // id close (JD-09).
    #[test]
    fn pages_hold_the_chip_bounds() {
        let size_limit = 32_000_000;
        let most = declared_cap(size_limit, 65);
        assert_eq!(most, 492_307);
        let page = vec![[0u8; 32]; SEQ_MAX];
        let full = most / SEQ_MAX;
        let rest = most - full * SEQ_MAX;
        assert_eq!((full, rest), (7, 33_562));
        let paged = || {
            let mut pages = Pages::default();
            for _ in 0..full {
                pages.page(1, &page, size_limit, 65, 0).unwrap();
            }
            pages
        };
        let mut pages = paged();
        assert_eq!(
            pages
                .end(1, &vec![[0u8; 32]; rest], size_limit, 65)
                .unwrap()
                .len(),
            most
        );
        assert!(paged()
            .end(1, &vec![[0u8; 32]; rest + 1], size_limit, 65)
            .is_err());
        assert!(paged()
            .page(1, &vec![[0u8; 32]; rest], size_limit, 65, 0)
            .is_ok());
        assert!(paged()
            .page(1, &vec![[0u8; 32]; rest + 1], size_limit, 65, 0)
            .is_err());
        let mut pages = Pages::default();
        for _ in 0..page_cap(size_limit, 65) {
            pages.page(1, &[[0; 32]], size_limit, 65, 0).unwrap();
        }
        assert!(pages.page(1, &[[0; 32]], size_limit, 65, 0).is_err());
        let mut pages = Pages::default();
        assert!(pages.page(1, &[], size_limit, 65, 0).is_err());
        pages.page(2, &[[0; 32]], size_limit, 65, 0).unwrap();
        pages.end(2, &[], size_limit, 65).unwrap();
        assert!(pages.page(2, &[[0; 32]], size_limit, 65, 0).is_err());
        let mut pages = Pages::default();
        for request in 0..8 {
            pages.page(request, &[[0; 32]], size_limit, 65, 0).unwrap();
        }
        assert!(pages.page(8, &[[0; 32]], size_limit, 65, 0).is_err());
        let mut pages = Pages::default();
        for request in 0..7 {
            pages.page(request, &[[0; 32]], size_limit, 65, 0).unwrap();
        }
        assert!(pages.page(7, &[[0; 32]], size_limit, 65, 1).is_err());
    }
}
