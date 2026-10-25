//! Errors. The library returns these. It does not log them.

use std::fmt;

use crate::value::RelationValue;

/// `Result` for this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// A failure with a stable kind, a message, and an optional set of offending tuples.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    /// Discriminant callers match on.
    pub kind: ErrorKind,
    /// Human-readable detail. Not a stable API.
    pub message: String,
    /// At most 16 tuples when a constraint fails. Absent otherwise.
    pub offenders: Option<RelationValue>,
}

/// Why an operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Filesystem failure. The payload is only the kind, so `Error` stays `Clone`.
    Io { kind: std::io::ErrorKind },
    /// The advisory lock was not acquired before `busy_timeout`.
    Busy,
    /// A lock was poisoned.
    Poisoned,
    /// Read-only open found a non-empty WAL.
    NeedsRecovery,
    /// Overflow, division by zero, or inexact `Dec` division.
    Arithmetic,
    /// The file is not a readable database image.
    Corruption { page_id: Option<u32> },
    /// The header endian marker was reversed.
    WrongEndian,
    /// `format_version` or a bound-blob version is not 1.
    UnsupportedVersion { found: u32 },
    /// The text is not a Rel script.
    Parse { line: u32, column: u32 },
    /// A heading, constructor, or `CASE` does not type-check.
    Type,
    /// A declared constraint rejected a value.
    Constraint { name: String, kind: ConstraintKind },
    /// A prepared plan's `schema_version` is stale.
    SchemaChanged,
    /// A tuple exceeded [`crate::limits::MAX_TUPLE_BYTES`].
    TupleTooLarge { bytes: usize },
    /// Fuel, memory, depth, or a catalog cap.
    Limits(LimitKind),
    /// The operator exists in the AST and is not implemented in this build.
    Unsupported(&'static str),
    /// A bound plan violated an internal invariant.
    Internal(&'static str),
    /// `CancelToken::cancel` was observed between tuples.
    Aborted,
}

/// Which constraint failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstraintKind {
    /// Selector, cast, or sum constructor.
    Type,
    /// Candidate key.
    Key,
    /// Inclusion dependency.
    Inclusion,
    /// Stored boolean database constraint. Not evaluated in v1.
    Database,
}

/// Which resource limit fired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitKind {
    /// Buffer pool, hash, sort, or spill.
    Memory,
    /// Tuples produced or read.
    Fuel,
    /// Plan nodes.
    PlanNodes,
    /// Value nesting or type-application depth.
    Depth,
    /// Relations, indexes, or constraints.
    Relations,
    /// Script bytes.
    ScriptBytes,
    /// Tuples in one value.
    Tuples,
}

impl Error {
    /// Build an error with no offenders.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            offenders: None,
        }
    }

    /// Attach the offending relation. Callers cap it at 16 tuples.
    #[must_use]
    pub fn with_offenders(mut self, offenders: RelationValue) -> Self {
        self.offenders = Some(offenders);
        self
    }

    /// A type error.
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Type, message)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::new(ErrorKind::Io { kind: err.kind() }, err.to_string())
    }
}
