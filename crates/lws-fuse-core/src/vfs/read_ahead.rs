//! Reading ahead in one open file.
//!
//! Programs read in small pieces, of 4 KiB when hashing a file, and each would cost a request. So at
//! least [`FIRST_WINDOW`] is fetched and kept, and the reads that follow are served from it. While
//! they go on in sequence, the window doubles with each fetch, up to [`LAST_WINDOW`]. A read
//! elsewhere starts again with the first.
//!
//! What is fetched has to be of the version that was read first. If somebody else replaces the file meanwhile, the
//! program gets an error, rather than the beginning of one version and the end of another.

use std::future::Future;

use bytes::Bytes;

use crate::storage::{RangeRead, Validator};
use crate::{Error, ErrorKind, Result, StoragePath};

const FIRST_WINDOW: usize = 128 * 1024;
const LAST_WINDOW: usize = 4 * 1024 * 1024;

/// A part of a file.
#[derive(Debug, Clone, Default)]
pub(super) struct Block {
    data: Bytes,
    start: u64,
    /// The file ends with it.
    at_end: bool,
    version: Option<Validator>,
}

impl Block {
    /// The beginning of the file, as far as it is in here, and no more than one first window of it.
    fn beginning(&self) -> Option<Self> {
        let length = self.data.len().min(FIRST_WINDOW);
        (self.start == 0).then(|| Self {
            // Not a slice, which would keep all of a large block.
            data: Bytes::copy_from_slice(&self.data[..length]),
            start: 0,
            at_end: self.at_end && length == self.data.len(),
            version: self.version.clone(),
        })
    }
}

/// The same for what is fetched into a local copy: how much at a time.
#[derive(Debug, Default)]
pub(super) struct Window {
    /// Where the next fetch begins, if it goes on in sequence.
    next: u64,
    size: usize,
}

impl Window {
    /// How much to fetch from `offset` on, at least.
    pub(super) fn at(&mut self, offset: u64) -> usize {
        let goes_on = offset == self.next && self.size > 0;
        self.size = if goes_on {
            (self.size * 2).min(LAST_WINDOW)
        } else {
            FIRST_WINDOW
        };
        self.size
    }

    /// Notes up to where it has been fetched.
    pub(super) fn ends(&mut self, end: u64) {
        self.next = end;
    }
}

#[derive(Debug)]
pub(super) struct ReadAhead {
    /// What was last fetched.
    block: Block,
    /// Where the next read begins, if it goes on in sequence.
    next: u64,
    window: usize,
    /// The version of what was read, and where the file was then.
    version: Option<(StoragePath, Validator)>,
}

impl Default for ReadAhead {
    fn default() -> Self {
        Self {
            block: Block::default(),
            next: 0,
            window: FIRST_WINDOW,
            version: None,
        }
    }
}

impl ReadAhead {
    /// Whether nothing has been read yet.
    pub(super) fn is_new(&self) -> bool {
        self.next == 0 && self.block.data.is_empty()
    }

    /// Goes on from what someone else has fetched of the file at `path`.
    pub(super) fn begin_with(&mut self, path: &StoragePath, block: Block) {
        self.version = block.version.clone().map(|v| (path.clone(), v));
        self.block = block;
    }

    /// The beginning of the file, if it was fetched last.
    pub(super) fn beginning(&self) -> Option<Block> {
        self.block.beginning()
    }

    /// Reads up to `length` bytes from `offset` of the file at `path`, with `fetch` if the block does not hold them.
    ///
    /// # Errors
    /// [`ErrorKind::Changed`] if what is fetched is of another version than what was read before. A file that is at
    /// another path now is another resource, as far as the server is concerned, and begins again.
    pub(super) async fn read<F, A>(
        &mut self,
        path: &StoragePath,
        offset: u64,
        length: usize,
        fetch: F,
    ) -> Result<RangeRead>
    where
        F: FnOnce(u64, usize) -> A,
        A: Future<Output = Result<RangeRead>>,
    {
        let end = offset.saturating_add(length as u64);
        let held = self.block.start + self.block.data.len() as u64;
        if offset < self.block.start || (end > held && !self.block.at_end) {
            if offset != self.next {
                self.window = FIRST_WINDOW;
            } else if !self.block.data.is_empty() {
                self.window = (self.window * 2).min(LAST_WINDOW);
            }
            let wanted = length.max(self.window);
            let mut read = fetch(offset, wanted).await?;
            let version = read.validator();
            if let Some(now) = &version {
                if let Some((at, was)) = &self.version {
                    if at == path && was != now {
                        let message =
                            format!("{path} has been changed on the server while it was read");
                        return Err(Error::new(ErrorKind::Changed, message));
                    }
                }
                self.version = Some((path.clone(), now.clone()));
            }
            if read.range_ignored {
                read.data.truncate(length);
                return Ok(read);
            }
            self.block = Block {
                at_end: read.data.len() < wanted,
                data: read.data.into(),
                start: offset,
                version,
            };
        }
        self.next = end;
        let data = &self.block.data;
        let from = usize::try_from(offset - self.block.start).unwrap_or(usize::MAX);
        let from = from.min(data.len());
        let to = from.saturating_add(length).min(data.len());
        Ok(RangeRead {
            data: data[from..to].to_vec(),
            range_ignored: false,
            etag: None,
            modified: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const SIZE: usize = 3 * 1024 * 1024;

    fn path() -> StoragePath {
        StoragePath::parse("/f").unwrap()
    }

    #[test]
    fn more_is_fetched_at_a_time_as_long_as_it_goes_on() {
        let mut window = Window::default();
        assert_eq!(window.at(0), FIRST_WINDOW);
        window.ends(100);
        assert_eq!(window.at(100), FIRST_WINDOW * 2);
        window.ends(200);
        assert_eq!(window.at(200), FIRST_WINDOW * 4);
        assert_eq!(window.at(300), FIRST_WINDOW, "elsewhere");
        for at in 1..20 {
            window.ends(at);
            window.at(at);
        }
        assert_eq!(window.at(19), LAST_WINDOW);
    }

    /// A file on a server, and the ranges fetched of it.
    struct Server {
        file: Vec<u8>,
        fetches: RefCell<Vec<(u64, usize)>>,
    }

    impl Server {
        fn with(size: usize) -> Self {
            Self {
                file: (0..size).map(|i| (i * 31 % 251) as u8).collect(),
                fetches: RefCell::default(),
            }
        }

        async fn read(&self, ahead: &mut ReadAhead, offset: usize, length: usize) -> Vec<u8> {
            let fetch = |from: u64, length: usize| async move {
                self.fetches.borrow_mut().push((from, length));
                let from = (from as usize).min(self.file.len());
                let to = (from + length).min(self.file.len());
                Ok(RangeRead {
                    data: self.file[from..to].to_vec(),
                    range_ignored: false,
                    etag: None,
                    modified: None,
                })
            };
            let read = ahead
                .read(&path(), offset as u64, length, fetch)
                .await
                .unwrap();
            read.data
        }
    }

    #[tokio::test]
    async fn small_reads_in_sequence_need_few_fetches() {
        let server = Server::with(SIZE);
        let mut ahead = ReadAhead::default();
        let mut all = Vec::new();
        for offset in (0..SIZE).step_by(4096) {
            all.extend(server.read(&mut ahead, offset, 4096).await);
        }
        assert!(all == server.file);
        let kib: Vec<_> = server.fetches.take().iter().map(|f| f.1 / 1024).collect();
        assert_eq!(kib, [128, 256, 512, 1024, 2048]);
    }

    #[tokio::test]
    async fn the_window_stops_growing() {
        let server = Server::with(4 * LAST_WINDOW);
        let mut ahead = ReadAhead::default();
        for offset in (0..server.file.len()).step_by(FIRST_WINDOW) {
            server.read(&mut ahead, offset, FIRST_WINDOW).await;
        }
        let largest = server.fetches.take().iter().map(|f| f.1).max();
        assert_eq!(largest, Some(LAST_WINDOW));
    }

    #[tokio::test]
    async fn a_read_elsewhere_starts_again_with_the_first_window() {
        let server = Server::with(SIZE);
        let mut ahead = ReadAhead::default();
        server.read(&mut ahead, 0, FIRST_WINDOW).await;
        server.read(&mut ahead, FIRST_WINDOW, 4096).await; // in sequence
        server.read(&mut ahead, 2_000_000, 4096).await; // elsewhere
        let got = server.read(&mut ahead, 2_004_096, 4096).await; // in the block now
        assert!(got == server.file[2_004_096..2_008_192]);
        server.read(&mut ahead, 1_000, 10).await; // back, before the block
        let fetches = [
            (0, FIRST_WINDOW),
            (FIRST_WINDOW as u64, 2 * FIRST_WINDOW),
            (2_000_000, FIRST_WINDOW),
            (1_000, FIRST_WINDOW),
        ];
        assert_eq!(server.fetches.take(), fetches);
    }

    #[tokio::test]
    async fn a_large_read_is_fetched_at_once() {
        let server = Server::with(8 * 1024 * 1024);
        let mut ahead = ReadAhead::default();
        let got = server.read(&mut ahead, 0, 6 * 1024 * 1024).await;
        assert_eq!(got.len(), 6 * 1024 * 1024);
        assert_eq!(server.fetches.take().len(), 1);
    }

    #[tokio::test]
    async fn the_end_of_the_file_is_known() {
        let server = Server::with(10_000);
        let mut ahead = ReadAhead::default();
        for (offset, length) in [(0, 4096), (8192, 10_000 - 8192), (10_000, 0), (99_999, 0)] {
            let got = server.read(&mut ahead, offset, 4096).await;
            assert_eq!(got.len(), length, "from {offset}");
        }
        assert_eq!(server.fetches.take().len(), 1);
    }

    #[tokio::test]
    async fn an_ignored_range_is_passed_on_and_not_kept() {
        let mut ahead = ReadAhead::default();
        for _ in 0..2 {
            let fetch = |_, _| async {
                Ok(RangeRead {
                    data: vec![1, 2, 3, 4, 5, 6],
                    range_ignored: true,
                    etag: None,
                    modified: None,
                })
            };
            let read = ahead.read(&path(), 0, 4, fetch).await.unwrap();
            assert!(read.range_ignored, "fetched again");
            assert_eq!(read.data, [1, 2, 3, 4]);
        }
    }
}
