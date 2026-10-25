//! Host callbacks. The library writes nothing to stderr and nothing to a log file.
//!
//! The default is no observer. An observer can forward events to a tracing crate
//! the host already depends on. This crate does not.

use std::fmt;

/// A commit, a rollback, a checkpoint, a statement, recovery, or a broken page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A transaction commit finished. An empty transaction reports zeros.
    TxnCommit {
        /// `next_txn_id` at the commit.
        txn_id: u64,
        /// WAL bytes appended for this transaction, including the commit frame.
        wal_bytes: u64,
        /// Dirty pages logged. The commit frame is not one of them.
        dirty_pages: u32,
        /// Time spent in the WAL sync. `Normal` and `Off` report zero.
        sync_micros: u64,
    },
    /// A transaction rolled back.
    TxnRollback {
        /// `next_txn_id` at the rollback. It does not advance.
        txn_id: u64,
    },
    /// A checkpoint copied committed frames into the main file.
    Checkpoint {
        /// Page frames copied. An empty log reports zero.
        frames: u64,
        /// Bytes of those page images.
        bytes: u64,
        /// Time spent in the checkpoint.
        micros: u64,
    },
    /// One statement finished or failed.
    Statement {
        /// Fuel spent. A failure reports zero.
        fuel: u64,
        /// Tuples returned or written. A failure reports zero.
        rows_out: u64,
        /// Wall time around the statement.
        micros: u64,
    },
    /// `open` is about to return a corruption error.
    Corruption {
        /// Page that failed, when the checker knows it.
        page_id: Option<u32>,
    },
    /// `open` replayed or discarded a WAL. A clean file emits nothing.
    Recovered {
        /// Page frames in the committed prefix.
        frames_redone: u64,
        /// Frames after that commit. A log with no commit counts every frame.
        frames_dropped: u64,
    },
}

/// Receives [`Event`] values. The library does not format them.
pub trait Observer: Send {
    /// One event. The host must not re-enter the database from this call.
    fn on_event(&mut self, event: &Event);
}

impl fmt::Debug for dyn Observer + Send {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Observer")
    }
}
