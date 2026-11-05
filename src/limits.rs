//! Numeric caps from the design. Later passes enforce them; this module only names them.

/// Default page size, in bytes.
pub const DEFAULT_PAGE_SIZE: u32 = 4096;

/// Page sizes accepted at create.
pub const ALLOWED_PAGE_SIZES: [u32; 4] = [4096, 8192, 16_384, 32_768];

/// Serialized tuple budget. Overflow pages hold the rest of one tuple.
///
/// `payload_len` is a `u32`. This cap is 1 MiB, the design ceiling for one
/// inline tuple. A nested relation past the ceiling is stored in its own tree.
pub const MAX_TUPLE_BYTES: usize = 1024 * 1024;

/// Attributes in one heading.
pub const MAX_ATTRIBUTES: usize = 64;

/// Bytes in an attribute, relation, or type name.
pub const MAX_NAME_BYTES: usize = 64;

/// Attributes in one key.
pub const MAX_KEY_ATTRIBUTES: usize = 8;

/// Memcomparable key bytes.
pub const MAX_ENCODED_KEY: usize = 1024;

/// Nested tuple, relation, or sum values.
pub const MAX_VALUE_NESTING: u32 = 4;

/// Type parameters on one generic sum.
pub const MAX_TYPE_PARAMS: usize = 4;

/// Nested type applications, as in `Option<Option<Int>>`.
pub const MAX_TYPE_APP_DEPTH: u32 = 8;

/// User relations, indexes, or constraints.
pub const MAX_CATALOG_OBJECTS: u32 = 10_000;

/// Default tuples produced or read per statement.
pub const DEFAULT_FUEL: u64 = 10_000_000;

/// Plan nodes.
pub const MAX_PLAN_NODES: usize = 10_000;

/// Rewrite fixpoint iterations.
pub const MAX_REWRITE_ITERS: u32 = 64;

/// View inlining depth.
pub const MAX_VIEW_INLINE: u32 = 16;

/// B+tree descent. Deeper is corruption.
pub const MAX_BTREE_DEPTH: u32 = 64;

/// Committed WAL frames before an automatic checkpoint.
pub const DEFAULT_CHECKPOINT_FRAMES: u32 = 1024;

/// Resident buffer pool.
pub const DEFAULT_BUFFER_POOL: usize = 64 * 1024 * 1024;

/// Resident dirty bytes before spill.
pub const DEFAULT_OVERLAY_SPILL: usize = 64 * 1024 * 1024;

/// Hash table memory.
pub const DEFAULT_HASH_MEMORY: usize = 32 * 1024 * 1024;

/// In-memory sort budget.
pub const DEFAULT_SORT_MEMORY: usize = 16 * 1024 * 1024;

/// Hosts may not raise a memory cap above this.
pub const MAX_MEMORY_CAP: usize = 1024 * 1024 * 1024;

/// Bytes in one `execute_script` source.
pub const MAX_SCRIPT_BYTES: usize = 1024 * 1024;

/// `Dec` precision bounds.
pub const DEC_PRECISION_MIN: u8 = 1;
pub const DEC_PRECISION_MAX: u8 = 38;
