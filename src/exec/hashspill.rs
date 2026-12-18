//! Length-prefixed tuple runs for hash partitions.
//!
//! A partition is one `{db}-tmp-{pid}-{seq}` file. The cursor records the path
//! and unlinks it on drop. Bucket `depth` is key byte `depth`, or `0` past the
//! end, so equal keys never split and unequal keys do.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, ErrorKind, Result};
use crate::limits::MAX_TUPLE_BYTES;
use crate::storage::codec::{Layout, decode_tuple, encode_tuple};
use crate::storage::vfs::{self};
use crate::value::Tuple;

use super::ops::Ctx;

/// Key byte used for this generation. Equal keys stay together.
pub(super) fn bucket(key: &[u8], depth: u32) -> u8 {
    usize::try_from(depth)
        .ok()
        .and_then(|index| key.get(index).copied())
        .unwrap_or(0)
}

/// Past this depth a key has no further byte that can separate it.
pub(super) const DEPTH_LIMIT: u32 = 1024;

pub(super) fn exhausted() -> Error {
    Error::new(
        ErrorKind::Limits(crate::error::LimitKind::Memory),
        "hash memory is exhausted",
    )
}

pub(super) fn room(ctx: &Ctx) -> usize {
    ctx.hash_memory.saturating_sub(ctx.hash_used)
}

pub(super) fn release(ctx: &mut Ctx, bytes: usize) {
    ctx.hash_used = ctx.hash_used.saturating_sub(bytes);
}

/// Count records and the sum of their encoded lengths.
pub(super) fn inspect(path: &Path) -> Result<(usize, usize)> {
    let mut file = File::open(path)?;
    let mut count = 0usize;
    let mut bytes = 0usize;
    let mut len_buf = [0u8; 4];
    loop {
        if !fill(&mut file, &mut len_buf)? {
            return Ok((count, bytes));
        }
        let len = usize::try_from(u32::from_le_bytes(len_buf)).map_err(|_| bad_run())?;
        if len > MAX_TUPLE_BYTES {
            return Err(bad_run());
        }
        skip(&mut file, len)?;
        count += 1;
        bytes = bytes.saturating_add(len);
    }
}

pub(super) fn read_tuples(path: &Path, columns: &[Layout]) -> Result<Vec<Tuple>> {
    let mut reader = TupleReader::open(path, columns)?;
    let mut rows = Vec::new();
    while let Some(tuple) = reader.next()? {
        rows.push(tuple);
    }
    Ok(rows)
}

pub(super) struct TupleReader {
    file: File,
    columns: Vec<Layout>,
}

impl TupleReader {
    pub(super) fn open(path: &Path, columns: &[Layout]) -> Result<Self> {
        Ok(Self {
            file: File::open(path)?,
            columns: columns.to_vec(),
        })
    }

    pub(super) fn next(&mut self) -> Result<Option<Tuple>> {
        let mut len_buf = [0u8; 4];
        if !fill(&mut self.file, &mut len_buf)? {
            return Ok(None);
        }
        let len = usize::try_from(u32::from_le_bytes(len_buf)).map_err(|_| bad_run())?;
        if len > MAX_TUPLE_BYTES {
            return Err(bad_run());
        }
        let mut body = vec![0u8; len];
        if !fill(&mut self.file, &mut body)? {
            return Err(bad_run());
        }
        decode_tuple(&body, &self.columns).map(Some)
    }
}

pub(super) struct RunFile {
    pub(super) path: PathBuf,
    file: File,
}

pub(super) fn create_run(ctx: &mut Ctx) -> Result<RunFile> {
    let path = vfs::sort_run_path(&ctx.db_path);
    let file = vfs::create_exclusive(&path)?;
    ctx.runs.push(path.clone());
    Ok(RunFile { path, file })
}

pub(super) fn write_encoded(file: &mut File, bytes: &[u8]) -> Result<()> {
    let len = u32::try_from(bytes.len()).map_err(|_| bad_run())?;
    file.write_all(&len.to_le_bytes())?;
    file.write_all(bytes)?;
    Ok(())
}

impl RunFile {
    pub(super) fn write_tuple(&mut self, tuple: &Tuple) -> Result<usize> {
        let encoded = encode_tuple(tuple)?;
        let bytes = encoded.len();
        write_encoded(&mut self.file, &encoded)?;
        Ok(bytes)
    }
}

/// Drop the unused `bytes` so a later read sees a finished file.
pub(super) fn finish(run: RunFile) -> PathBuf {
    run.path
}

fn skip(file: &mut File, len: usize) -> Result<()> {
    file.seek(SeekFrom::Current(
        i64::try_from(len).map_err(|_| bad_run())?,
    ))?;
    Ok(())
}

fn fill(file: &mut File, buf: &mut [u8]) -> Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(bad_run()),
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(true)
}

fn bad_run() -> Error {
    Error::new(
        ErrorKind::Io {
            kind: std::io::ErrorKind::InvalidData,
        },
        "hash run tuple is too large",
    )
}
