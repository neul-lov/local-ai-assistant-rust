//! Minimal, bounded reader for GGUF (v2/v3) header metadata.
//!
//! Only the key/value section is parsed (tensor data is never read). Large arrays such as the
//! vocabulary are skipped, keeping only their length; small numeric arrays (per-layer values) are
//! kept.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

pub const GGUF_MAGIC: &[u8; 4] = b"GGUF";
const MAX_KV: u64 = 100_000;
const MAX_STRING: u64 = 16 * 1024 * 1024;
const KEEP_ARRAY_MAX: u64 = 4096;
const READ_BUFFER: usize = 256 * 1024;

const TYPE_STRING: u32 = 8;
const TYPE_ARRAY: u32 = 9;

/// Why a header could not be read: a malformed file (`GGUFFormatError`) or an I/O error (`OSError`).
#[derive(Debug)]
pub enum GgufError {
    Format(String),
    Io(io::Error),
}

impl std::fmt::Display for GgufError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GgufError::Format(message) => f.write_str(message),
            GgufError::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for GgufError {}

impl GgufError {
    pub fn format(message: impl Into<String>) -> Self {
        GgufError::Format(message.into())
    }

    pub fn is_format(&self) -> bool {
        matches!(self, GgufError::Format(_))
    }
}

impl From<io::Error> for GgufError {
    fn from(err: io::Error) -> Self {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            GgufError::format("unexpected end of file in GGUF header")
        } else {
            GgufError::Io(err)
        }
    }
}

/// A skipped array: element type and length only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArrayInfo {
    pub element_type: u32,
    pub length: u64,
}

/// One metadata value. Integers of every width are widened to `i128` (Python `int`).
#[derive(Clone, Debug, PartialEq)]
pub enum GgufValue {
    Int(i128),
    Float(f64),
    Bool(bool),
    Str(String),
    /// A small array of scalars, kept in full.
    List(Vec<GgufValue>),
    /// A skipped array (strings, or longer than 4096 elements).
    Array(ArrayInfo),
}

#[derive(Clone, Debug)]
pub struct GgufHeader {
    pub version: u32,
    pub tensor_count: u64,
    pub metadata: HashMap<String, GgufValue>,
}

fn clamp_i64(value: i128) -> i64 {
    value.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

impl GgufHeader {
    pub fn get_int(&self, key: &str) -> Option<i64> {
        match self.metadata.get(key)? {
            GgufValue::Int(v) => Some(clamp_i64(*v)),
            // Per-layer arrays: the maximum is the conservative choice for memory estimates.
            // (Python's `isinstance(v, int)` also accepts bools inside a list.)
            GgufValue::List(values) if !values.is_empty() => {
                let mut max: Option<i128> = None;
                for v in values {
                    let n = match v {
                        GgufValue::Int(n) => *n,
                        GgufValue::Bool(b) => i128::from(*b),
                        _ => return None,
                    };
                    max = Some(max.map_or(n, |m| m.max(n)));
                }
                max.map(clamp_i64)
            }
            _ => None,
        }
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        match self.metadata.get(key)? {
            GgufValue::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn array_length(&self, key: &str) -> Option<u64> {
        match self.metadata.get(key)? {
            GgufValue::Array(info) => Some(info.length),
            GgufValue::List(values) => Some(values.len() as u64),
            _ => None,
        }
    }
}

/// Size in bytes of a scalar type, `None` for strings, arrays and unknown types.
fn scalar_size(value_type: u32) -> Option<u64> {
    match value_type {
        0 | 1 | 7 => Some(1),
        2 | 3 => Some(2),
        4..=6 => Some(4),
        10..=12 => Some(8),
        _ => None,
    }
}

fn decode_scalar(value_type: u32, raw: &[u8]) -> GgufValue {
    match value_type {
        0 => GgufValue::Int(i128::from(raw[0])),
        1 => GgufValue::Int(i128::from(raw[0] as i8)),
        2 => GgufValue::Int(i128::from(u16::from_le_bytes([raw[0], raw[1]]))),
        3 => GgufValue::Int(i128::from(i16::from_le_bytes([raw[0], raw[1]]))),
        4 => GgufValue::Int(i128::from(u32::from_le_bytes(arr4(raw)))),
        5 => GgufValue::Int(i128::from(i32::from_le_bytes(arr4(raw)))),
        6 => GgufValue::Float(f64::from(f32::from_le_bytes(arr4(raw)))),
        7 => GgufValue::Bool(raw[0] != 0),
        10 => GgufValue::Int(i128::from(u64::from_le_bytes(arr8(raw)))),
        11 => GgufValue::Int(i128::from(i64::from_le_bytes(arr8(raw)))),
        12 => GgufValue::Float(f64::from_le_bytes(arr8(raw))),
        _ => unreachable!("decode_scalar called with a non-scalar type"),
    }
}

fn arr4(raw: &[u8]) -> [u8; 4] {
    [raw[0], raw[1], raw[2], raw[3]]
}

fn arr8(raw: &[u8]) -> [u8; 8] {
    [
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]
}

struct Reader<R> {
    inner: BufReader<R>,
}

impl<R: Read + Seek> Reader<R> {
    fn read(&mut self, n: u64) -> Result<Vec<u8>, GgufError> {
        let mut buf = Vec::new();
        let got = (&mut self.inner).take(n).read_to_end(&mut buf)?;
        if got as u64 != n {
            return Err(GgufError::format("unexpected end of file in GGUF header"));
        }
        Ok(buf)
    }

    fn u32(&mut self) -> Result<u32, GgufError> {
        Ok(u32::from_le_bytes(arr4(&self.read(4)?)))
    }

    fn u64(&mut self) -> Result<u64, GgufError> {
        Ok(u64::from_le_bytes(arr8(&self.read(8)?)))
    }

    fn skip(&mut self, n: u64) -> Result<(), GgufError> {
        let offset = i64::try_from(n).map_err(|_| GgufError::format("GGUF array too large"))?;
        // Stays inside the buffer when it can: a plain `seek` would throw the buffer away and
        // read the file again for every vocabulary entry.
        self.inner.seek_relative(offset)?;
        Ok(())
    }

    fn string(&mut self) -> Result<String, GgufError> {
        let length = self.u64()?;
        if length > MAX_STRING {
            return Err(GgufError::format("GGUF string too long"));
        }
        Ok(String::from_utf8_lossy(&self.read(length)?).into_owned())
    }

    fn value(&mut self, value_type: u32) -> Result<GgufValue, GgufError> {
        if let Some(size) = scalar_size(value_type) {
            return Ok(decode_scalar(value_type, &self.read(size)?));
        }
        if value_type == TYPE_STRING {
            return Ok(GgufValue::Str(self.string()?));
        }
        if value_type == TYPE_ARRAY {
            let element_type = self.u32()?;
            let length = self.u64()?;
            if element_type == TYPE_STRING {
                for _ in 0..length {
                    let n = self.u64()?;
                    if n > MAX_STRING {
                        return Err(GgufError::format("GGUF string too long"));
                    }
                    self.skip(n)?;
                }
                return Ok(GgufValue::Array(ArrayInfo {
                    element_type,
                    length,
                }));
            }
            let Some(size) = scalar_size(element_type) else {
                return Err(GgufError::format(format!(
                    "unsupported GGUF array element type {element_type}"
                )));
            };
            if length <= KEEP_ARRAY_MAX {
                let raw = self.read(size * length)?;
                let values = raw
                    .chunks_exact(size as usize)
                    .map(|chunk| decode_scalar(element_type, chunk))
                    .collect();
                return Ok(GgufValue::List(values));
            }
            let total = size
                .checked_mul(length)
                .ok_or_else(|| GgufError::format("GGUF array too large"))?;
            self.skip(total)?;
            return Ok(GgufValue::Array(ArrayInfo {
                element_type,
                length,
            }));
        }
        Err(GgufError::format(format!(
            "unknown GGUF value type {value_type}"
        )))
    }
}

/// Parse the header of any seekable GGUF stream.
pub fn read_gguf_header_from<R: Read + Seek>(inner: R) -> Result<GgufHeader, GgufError> {
    let mut r = Reader {
        inner: BufReader::with_capacity(READ_BUFFER, inner),
    };
    if r.read(4)?.as_slice() != GGUF_MAGIC {
        return Err(GgufError::format("not a GGUF file"));
    }
    let version = r.u32()?;
    if version != 2 && version != 3 {
        return Err(GgufError::format(format!(
            "unsupported GGUF version {version}"
        )));
    }
    let tensor_count = r.u64()?;
    let kv_count = r.u64()?;
    if kv_count > MAX_KV {
        return Err(GgufError::format("too many GGUF metadata entries"));
    }
    let mut metadata = HashMap::new();
    for _ in 0..kv_count {
        let key = r.string()?;
        let value_type = r.u32()?;
        let value = r.value(value_type)?;
        metadata.insert(key, value);
    }
    Ok(GgufHeader {
        version,
        tensor_count,
        metadata,
    })
}

/// What tells one state of a file from another: device, inode, size and modification time.
type FileStamp = (u64, u64, u64, i64, i64);
/// A header read from the file, with the stamp of the file it was read from.
type CachedHeader = (FileStamp, Arc<GgufHeader>);

/// Headers already read. Model files are gigabytes and hardly ever change, while the resource
/// governor and every model listing ask for their headers again and again.
static HEADERS: LazyLock<Mutex<HashMap<PathBuf, CachedHeader>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
const MAX_CACHED_HEADERS: usize = 64;

/// The header of the file at `path`, parsed once for as long as the file stays the same.
pub fn read_gguf_header(path: &Path) -> Result<Arc<GgufHeader>, GgufError> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    let stamp = (
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
    );
    let cache = || HEADERS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((known, header)) = cache().get(path) {
        if *known == stamp {
            return Ok(header.clone());
        }
    }
    let header = Arc::new(read_gguf_header_from(file)?);
    let mut headers = cache();
    if headers.len() >= MAX_CACHED_HEADERS {
        headers.clear();
    }
    headers.insert(path.to_path_buf(), (stamp, header.clone()));
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn header_bytes(kvs: &[(&str, u32, Vec<u8>)]) -> Vec<u8> {
        let mut out = b"GGUF".to_vec();
        out.extend(3u32.to_le_bytes());
        out.extend(0u64.to_le_bytes());
        out.extend((kvs.len() as u64).to_le_bytes());
        for (key, ty, raw) in kvs {
            out.extend((key.len() as u64).to_le_bytes());
            out.extend(key.as_bytes());
            out.extend(ty.to_le_bytes());
            out.extend(raw);
        }
        out
    }

    #[test]
    fn per_layer_arrays_report_their_maximum() {
        let mut arr = 5u32.to_le_bytes().to_vec(); // i32 elements
        arr.extend(3u64.to_le_bytes());
        for v in [2i32, 8, 4] {
            arr.extend(v.to_le_bytes());
        }
        let bytes = header_bytes(&[
            ("a.heads", 9, arr),
            ("a.flag", 7, vec![1]),
            ("a.f", 6, 1.5f32.to_le_bytes().to_vec()),
        ]);
        let header = read_gguf_header_from(Cursor::new(bytes)).unwrap();
        assert_eq!(header.get_int("a.heads"), Some(8));
        assert_eq!(header.array_length("a.heads"), Some(3));
        assert_eq!(header.get_int("a.flag"), None); // bools are not ints
        assert_eq!(header.get_int("a.f"), None);
        assert_eq!(header.get_str("a.heads"), None);
    }

    #[test]
    fn rejects_unknown_types_and_long_strings() {
        let bytes = header_bytes(&[("k", 99, vec![])]);
        let err = read_gguf_header_from(Cursor::new(bytes)).unwrap_err();
        assert_eq!(err.to_string(), "unknown GGUF value type 99");
        let bytes = header_bytes(&[("k", 8, (MAX_STRING + 1).to_le_bytes().to_vec())]);
        let err = read_gguf_header_from(Cursor::new(bytes)).unwrap_err();
        assert_eq!(err.to_string(), "GGUF string too long");
        let mut v1 = b"GGUF".to_vec();
        v1.extend(1u32.to_le_bytes());
        v1.extend([0u8; 16]);
        let err = read_gguf_header_from(Cursor::new(v1)).unwrap_err();
        assert_eq!(err.to_string(), "unsupported GGUF version 1");
    }

    fn vocabulary(words: usize) -> Vec<u8> {
        let mut raw = TYPE_STRING.to_le_bytes().to_vec();
        raw.extend((words as u64).to_le_bytes());
        for i in 0..words {
            let word = "w".repeat(i % 40);
            raw.extend((word.len() as u64).to_le_bytes());
            raw.extend(word.as_bytes());
        }
        raw
    }

    #[test]
    fn values_after_a_vocabulary_larger_than_the_buffer_are_read() {
        let bytes = header_bytes(&[
            ("tokens", TYPE_ARRAY, vocabulary(50_000)),
            ("after", 4, 7u32.to_le_bytes().to_vec()),
        ]);
        assert!(bytes.len() > 2 * READ_BUFFER);
        let header = read_gguf_header_from(Cursor::new(bytes)).unwrap();
        assert_eq!(header.array_length("tokens"), Some(50_000));
        assert_eq!(header.get_int("after"), Some(7));
    }

    #[test]
    fn a_header_is_parsed_again_only_when_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.gguf");
        let write = |n: u32, pad: usize| {
            let mut bytes = header_bytes(&[("n", 4, n.to_le_bytes().to_vec())]);
            bytes.extend(vec![0u8; pad]);
            std::fs::write(&path, bytes).unwrap();
        };
        write(1, 0);
        let first = read_gguf_header(&path).unwrap();
        assert!(Arc::ptr_eq(&first, &read_gguf_header(&path).unwrap()));
        write(2, 1);
        assert_eq!(read_gguf_header(&path).unwrap().get_int("n"), Some(2));
        std::fs::remove_file(&path).unwrap();
        assert!(read_gguf_header(&path).is_err());
    }
}
