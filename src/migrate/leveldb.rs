//! Just enough of LevelDB to read Chromium's `localStorage` without opening the database:
//! each log and table is read whole, and nothing in the folder is written, locked or copied.

use std::collections::HashMap;
use std::path::Path;

const BLOCK: usize = 32 * 1024;
const TABLE_MAGIC: u64 = 0xdb47_7524_8b80_fb57;
/// A block or batch larger than this isn't `localStorage`'s.
const MAX_BYTES: usize = 64 << 20;

/// By user key: the sequence number of its latest write and the value (`None`: deleted).
type Latest = HashMap<Vec<u8>, (u64, Option<Vec<u8>>)>;

/// The current value of every key `wanted` names, from all the logs and tables in `dir`.
// shortcut: the MANIFEST isn't read, so a deleted key could come back if an old table
// outlived the compaction that dropped its deletion mark.
pub fn read(dir: &Path, wanted: impl Fn(&[u8]) -> bool) -> HashMap<Vec<u8>, Vec<u8>> {
    let mut latest = Latest::new();
    let mut put = |key: &[u8], seq: u64, value: Option<&[u8]>| {
        if wanted(key) && latest.get(key).is_none_or(|(at, _)| seq >= *at) {
            latest.insert(key.to_vec(), (seq, value.map(<[u8]>::to_vec)));
        }
    };
    for path in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
        let ext = path.extension().and_then(|e| e.to_str());
        if !matches!(ext, Some("log" | "ldb" | "sst")) {
            continue;
        }
        let Ok(file) = std::fs::read(&path) else {
            log::warn!("couldn't read {}", path.display());
            continue;
        };
        let whole = if ext == Some("log") { log(&file, &mut put) } else { table(&file, &mut put) };
        if whole.is_none() {
            log::warn!("{}: cut short or not understood", path.display());
        }
    }
    latest.into_iter().filter_map(|(k, (_, v))| Some((k, v?))).collect()
}

fn varint(b: &[u8], at: &mut usize) -> Option<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let byte = *b.get(*at)?;
        *at += 1;
        n |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(n);
        }
    }
    None
}

fn slice<'a>(b: &'a [u8], at: &mut usize, len: u64) -> Option<&'a [u8]> {
    let len = usize::try_from(len).ok()?;
    let out = b.get(*at..at.checked_add(len)?)?;
    *at += len;
    Some(out)
}

fn prefixed<'a>(b: &'a [u8], at: &mut usize) -> Option<&'a [u8]> {
    let len = varint(b, at)?;
    slice(b, at, len)
}

type Put<'a> = dyn FnMut(&[u8], u64, Option<&[u8]>) + 'a;

/// A write-ahead log: records split over 32 KiB blocks, each whole one a batch of writes.
/// What a running app has only half written ends the reading.
fn log(file: &[u8], put: &mut Put) -> Option<()> {
    let mut record = Vec::new();
    for block in file.chunks(BLOCK) {
        let mut at = 0;
        while at + 7 <= block.len() {
            let len = u16::from_le_bytes([block[at + 4], block[at + 5]]) as usize;
            let kind = block[at + 6];
            at += 7;
            // Zeroes: room set aside and not written.
            if kind == 0 && len == 0 {
                break;
            }
            let data = block.get(at..at + len)?;
            at += len;
            // 1 whole, 2 first, 3 middle, 4 last.
            if matches!(kind, 1 | 2) {
                record.clear();
            }
            record.extend_from_slice(data);
            if matches!(kind, 1 | 4) {
                batch(&record, put)?;
                record.clear();
            }
        }
    }
    Some(())
}

fn batch(b: &[u8], put: &mut Put) -> Option<()> {
    let seq = u64::from_le_bytes(b.get(..8)?.try_into().ok()?);
    let count = u32::from_le_bytes(b.get(8..12)?.try_into().ok()?);
    let mut at = 12;
    for i in 0..u64::from(count) {
        let tag = *b.get(at)?;
        at += 1;
        let key = prefixed(b, &mut at)?;
        let value = match tag {
            1 => Some(prefixed(b, &mut at)?),
            0 => None,
            _ => return None,
        };
        put(key, seq.checked_add(i)?, value);
    }
    Some(())
}

/// A sorted table: a footer points at the index, the index at the data blocks.
fn table(file: &[u8], put: &mut Put) -> Option<()> {
    let footer = file.get(file.len().checked_sub(48)?..)?;
    if u64::from_le_bytes(footer[40..].try_into().ok()?) != TABLE_MAGIC {
        return None;
    }
    let mut at = 0;
    let _metaindex = (varint(footer, &mut at)?, varint(footer, &mut at)?);
    let index = (varint(footer, &mut at)?, varint(footer, &mut at)?);
    entries(&block(file, index)?, &mut |_, handle| {
        let mut at = 0;
        let data = (varint(handle, &mut at)?, varint(handle, &mut at)?);
        entries(&block(file, data)?, &mut |key, value| {
            // The key ends with its write's sequence number and kind.
            let (user, tail) = key.split_at(key.len().checked_sub(8)?);
            let tail = u64::from_le_bytes(tail.try_into().ok()?);
            put(user, tail >> 8, (tail & 0xff == 1).then_some(value));
            Some(())
        })
    })
}

fn block(file: &[u8], (offset, size): (u64, u64)) -> Option<Vec<u8>> {
    let mut at = usize::try_from(offset).ok()?;
    let data = slice(file, &mut at, size)?;
    match *file.get(at)? {
        0 => Some(data.to_vec()),
        1 => unsnappy(data),
        _ => None,
    }
}

/// A block's entries, whose keys share their start with the one before.
/// Called with each key and value of a block; `None` stops the walk.
type Each<'a> = dyn FnMut(&[u8], &[u8]) -> Option<()> + 'a;

fn entries(block: &[u8], each: &mut Each<'_>) -> Option<()> {
    let restarts = u32::from_le_bytes(block.get(block.len().checked_sub(4)?..)?.try_into().ok()?) as usize;
    let end = block.len().checked_sub(4 + restarts.checked_mul(4)?)?;
    let block = &block[..end];
    let (mut at, mut key) = (0, Vec::new());
    while at < end {
        let shared = usize::try_from(varint(block, &mut at)?).ok()?;
        let own = varint(block, &mut at)?;
        let len = varint(block, &mut at)?;
        if shared > key.len() {
            return None;
        }
        key.truncate(shared);
        key.extend_from_slice(slice(block, &mut at, own)?);
        each(&key, slice(block, &mut at, len)?)?;
    }
    Some(())
}

/// Snappy's raw format.
fn unsnappy(b: &[u8]) -> Option<Vec<u8>> {
    let mut at = 0;
    let size = usize::try_from(varint(b, &mut at)?).ok().filter(|n| *n <= MAX_BYTES)?;
    let mut out = Vec::with_capacity(size);
    while at < b.len() {
        let tag = b[at];
        at += 1;
        let little = |at: &mut usize, n: usize| Some(slice(b, at, n as u64)?.iter().rev().fold(0usize, |v, &x| v << 8 | usize::from(x)));
        let (len, back) = match tag & 3 {
            0 => {
                let mut len = usize::from(tag >> 2);
                if len >= 60 {
                    len = little(&mut at, len - 59)?;
                }
                out.extend_from_slice(slice(b, &mut at, len as u64 + 1)?);
                if out.len() > size {
                    return None;
                }
                continue;
            }
            1 => (usize::from(tag >> 2 & 7) + 4, usize::from(tag >> 5) << 8 | little(&mut at, 1)?),
            2 => (usize::from(tag >> 2) + 1, little(&mut at, 2)?),
            _ => (usize::from(tag >> 2) + 1, little(&mut at, 4)?),
        };
        if back == 0 || back > out.len() || out.len() + len > size {
            return None;
        }
        // A copy may run into what it is writing: a byte at a time.
        for _ in 0..len {
            out.push(out[out.len() - back]);
        }
    }
    (out.len() == size).then_some(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn push_varint(out: &mut Vec<u8>, mut n: usize) {
        while n >= 0x80 {
            out.push(n as u8 | 0x80);
            n >>= 7;
        }
        out.push(n as u8);
    }

    fn with_len(out: &mut Vec<u8>, b: &[u8]) {
        push_varint(out, b.len());
        out.extend_from_slice(b);
    }

    /// A log holding one batch of writes (`None`: a deletion), split into records as
    /// LevelDB does.
    pub fn log_file(seq: u64, writes: &[(&[u8], Option<&[u8]>)]) -> Vec<u8> {
        let mut batch = seq.to_le_bytes().to_vec();
        batch.extend_from_slice(&(writes.len() as u32).to_le_bytes());
        for (key, value) in writes {
            batch.push(u8::from(value.is_some()));
            with_len(&mut batch, key);
            if let Some(v) = value {
                with_len(&mut batch, v);
            }
        }
        let mut file = Vec::new();
        let (mut rest, mut first) = (&batch[..], true);
        loop {
            let room = BLOCK - file.len() % BLOCK - 7;
            let (now, later) = rest.split_at(rest.len().min(room));
            let kind = match (first, later.is_empty()) {
                (true, true) => 1,
                (true, false) => 2,
                (false, false) => 3,
                (false, true) => 4,
            };
            file.extend_from_slice(&[0; 4]);
            file.extend_from_slice(&(now.len() as u16).to_le_bytes());
            file.push(kind);
            file.extend_from_slice(now);
            (rest, first) = (later, false);
            if rest.is_empty() {
                return file;
            }
        }
    }

    /// A table of one data block, stored as `packed` with compression `kind`.
    fn table_file(packed: &[u8], kind: u8) -> Vec<u8> {
        let mut file = packed.to_vec();
        file.push(kind);
        file.extend_from_slice(&[0; 4]);
        let mut handle = Vec::new();
        push_varint(&mut handle, 0);
        push_varint(&mut handle, packed.len());
        let index_at = file.len();
        let mut index = vec![0, 1, handle.len() as u8, b'k'];
        index.extend_from_slice(&handle);
        index.extend_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
        file.extend_from_slice(&index);
        file.extend_from_slice(&[0; 5]);
        let mut footer = vec![0, 0];
        push_varint(&mut footer, index_at);
        push_varint(&mut footer, index.len());
        footer.resize(40, 0);
        footer.extend_from_slice(&TABLE_MAGIC.to_le_bytes());
        file.extend_from_slice(&footer);
        file
    }

    #[test]
    fn the_latest_write_wins_across_logs_and_tables() {
        let dir = std::env::temp_dir().join(format!("tide-leveldb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Two entries of a data block, the second sharing the first's "ke".
        let internal = |key: &str, seq: u64, kind: u64| [key.as_bytes(), &(seq << 8 | kind).to_le_bytes()].concat();
        let (a, b) = (internal("kept", 1, 1), internal("key", 2, 1));
        let mut data = vec![0, a.len() as u8, 3];
        data.extend_from_slice(&a);
        data.extend_from_slice(b"old");
        data.extend_from_slice(&[2, b.len() as u8 - 2, 5]);
        data.extend_from_slice(&b[2..]);
        data.extend_from_slice(b"table");
        data.extend_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
        // The same block through snappy, as one literal.
        let mut packed = Vec::new();
        push_varint(&mut packed, data.len());
        packed.extend_from_slice(&[60 << 2, data.len() as u8 - 1]);
        packed.extend_from_slice(&data);
        std::fs::write(dir.join("000005.ldb"), table_file(&packed, 1)).unwrap();
        let big = vec![b'x'; BLOCK + 100];
        let mut log = log_file(10, &[(b"key", Some(b"new")), (b"gone", Some(b"1")), (b"gone", None), (b"big", Some(&big))]);
        // Half a record at the end, as while the app is writing.
        log.extend_from_slice(&[0, 0, 0, 0, 200, 0, 1, 9]);
        std::fs::write(dir.join("000006.log"), log).unwrap();
        std::fs::write(dir.join("LOCK"), b"").unwrap();

        let found = read(&dir, |_| true);
        assert_eq!(found.len(), 3);
        assert_eq!(found[&b"kept"[..]], b"old");
        assert_eq!(found[&b"key"[..]], b"new");
        assert_eq!(found[&b"big"[..]], big);
        assert_eq!(read(&dir, |k| k == b"key").len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn snappy_copies() {
        // "abcd", then 8 bytes from 4 back (overlapping itself), then 2 from 12 back.
        assert_eq!(unsnappy(&[14, 3 << 2, b'a', b'b', b'c', b'd', 1 | 4 << 2, 4, 2 | 1 << 2, 12, 0]).unwrap(), b"abcdabcdabcdab");
        assert_eq!(unsnappy(&[4, 1, 9]), None);
        assert_eq!(unsnappy(&[1, 3 << 2, b'a', b'b', b'c', b'd']), None);
    }
}
