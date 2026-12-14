//! Reads the file list out of a `.torrent` file.
//!
//! Only what the catalog needs: the torrent's name, piece length and files
//! with their sizes and BEP 52 pieces roots. The engine checks the torrent
//! properly when it is added; this is for listing it.

use std::collections::BTreeMap;

/// Deepest nesting accepted. A v2 file tree nests one level per folder.
const MAX_DEPTH: usize = 64;
/// Most values accepted in one file, against malicious inputs.
const MAX_VALUES: usize = 2_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<Value<'a>>),
    Dict(BTreeMap<&'a [u8], Value<'a>>),
}

impl<'a> Value<'a> {
    pub fn get(&self, key: &str) -> Option<&Value<'a>> {
        match self {
            Value::Dict(d) => d.get(key.as_bytes()),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&'a [u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&'a str> {
        self.as_bytes().and_then(|b| std::str::from_utf8(b).ok())
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(n) => Some(*n),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("not valid bencode at byte {0}")]
    Syntax(usize),
    #[error("nested too deeply or too large")]
    Limit,
    #[error("not a torrent: {0}")]
    Shape(&'static str),
}

struct Parser<'a> {
    buf: &'a [u8],
    pos: usize,
    values: usize,
}

impl<'a> Parser<'a> {
    fn value(&mut self, depth: usize) -> Result<Value<'a>, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::Limit);
        }
        self.values += 1;
        if self.values > MAX_VALUES {
            return Err(Error::Limit);
        }
        match self.buf.get(self.pos) {
            Some(b'i') => {
                self.pos += 1;
                let text = self.until(b'e')?;
                let valid = !text.is_empty()
                    && text != b"-0"
                    && !(text.len() > 1 && text[0] == b'0')
                    && !(text.len() > 2 && text.starts_with(b"-0"));
                let n = std::str::from_utf8(text)
                    .ok()
                    .filter(|_| valid)
                    .and_then(|s| s.parse().ok())
                    .ok_or(Error::Syntax(self.pos))?;
                Ok(Value::Int(n))
            }
            Some(b'l') => {
                self.pos += 1;
                let mut items = Vec::new();
                while self.buf.get(self.pos) != Some(&b'e') {
                    items.push(self.value(depth + 1)?);
                }
                self.pos += 1;
                Ok(Value::List(items))
            }
            Some(b'd') => {
                self.pos += 1;
                let mut map = BTreeMap::new();
                while self.buf.get(self.pos) != Some(&b'e') {
                    let key = self.bytes()?;
                    let value = self.value(depth + 1)?;
                    map.insert(key, value);
                }
                self.pos += 1;
                Ok(Value::Dict(map))
            }
            Some(b'0'..=b'9') => Ok(Value::Bytes(self.bytes()?)),
            _ => Err(Error::Syntax(self.pos)),
        }
    }

    fn until(&mut self, end: u8) -> Result<&'a [u8], Error> {
        let start = self.pos;
        let len = self.buf[start..]
            .iter()
            .position(|&b| b == end)
            .ok_or(Error::Syntax(start))?;
        self.pos = start + len + 1;
        Ok(&self.buf[start..start + len])
    }

    fn bytes(&mut self) -> Result<&'a [u8], Error> {
        let at = self.pos;
        let len: usize = std::str::from_utf8(self.until(b':')?)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(Error::Syntax(at))?;
        let end = self.pos.checked_add(len).ok_or(Error::Syntax(at))?;
        let out = self.buf.get(self.pos..end).ok_or(Error::Syntax(at))?;
        self.pos = end;
        Ok(out)
    }
}

/// Decodes one bencoded value that fills the whole buffer.
pub fn decode(buf: &[u8]) -> Result<Value<'_>, Error> {
    let mut p = Parser {
        buf,
        pos: 0,
        values: 0,
    };
    let v = p.value(0)?;
    if p.pos != buf.len() {
        return Err(Error::Syntax(p.pos));
    }
    Ok(v)
}

/// One file of a torrent. Padding files are left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFile {
    /// Path inside the torrent, without the torrent's name, '/'-separated.
    pub path: String,
    pub size: u64,
    /// BEP 52 pieces root in lowercase hex; v2 torrents only.
    pub pieces_root: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metainfo {
    pub name: String,
    pub piece_length: u64,
    /// 2 for v2 and hybrid torrents, 1 otherwise.
    pub meta_version: i64,
    pub files: Vec<TorrentFile>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn path_of(parts: &[&str]) -> String {
    parts.join("/")
}

fn walk_tree<'a>(
    node: &BTreeMap<&'a [u8], Value<'a>>,
    prefix: &mut Vec<&'a str>,
    out: &mut Vec<TorrentFile>,
) -> Result<(), Error> {
    for (name, child) in node {
        let Value::Dict(child) = child else {
            return Err(Error::Shape("file tree entry is not a dictionary"));
        };
        if name.is_empty() {
            // A file: its properties sit under the empty key.
            let size = child
                .get(&b"length"[..])
                .and_then(Value::as_int)
                .and_then(|n| u64::try_from(n).ok())
                .ok_or(Error::Shape("file without a length"))?;
            let root = child.get(&b"pieces root"[..]).and_then(Value::as_bytes);
            out.push(TorrentFile {
                path: path_of(prefix),
                size,
                pieces_root: root.filter(|r| r.len() == 32).map(hex),
            });
        } else {
            let part = std::str::from_utf8(name).map_err(|_| Error::Shape("path is not UTF-8"))?;
            prefix.push(part);
            walk_tree(child, prefix, out)?;
            prefix.pop();
        }
    }
    Ok(())
}

/// Reads a `.torrent` file's name and files. Prefers the v2 file tree when
/// there is one; otherwise uses the v1 file list, without padding files.
pub fn parse(buf: &[u8]) -> Result<Metainfo, Error> {
    let root = decode(buf)?;
    let info = root.get("info").ok_or(Error::Shape("no info dictionary"))?;
    let name = info
        .get("name.utf-8")
        .or_else(|| info.get("name"))
        .and_then(Value::as_str)
        .ok_or(Error::Shape("no name"))?
        .to_owned();
    let piece_length = info
        .get("piece length")
        .and_then(Value::as_int)
        .and_then(|n| u64::try_from(n).ok())
        .filter(|&n| n > 0)
        .ok_or(Error::Shape("no piece length"))?;
    let meta_version = info
        .get("meta version")
        .and_then(Value::as_int)
        .unwrap_or(1);

    let mut files = Vec::new();
    if let Some(Value::Dict(tree)) = info.get("file tree") {
        // A single-file v2 torrent lists its file under the torrent's name,
        // which is also how v1 names it.
        walk_tree(tree, &mut Vec::new(), &mut files)?;
    } else if let Some(Value::List(list)) = info.get("files") {
        for f in list {
            let attr = f.get("attr").and_then(Value::as_str).unwrap_or("");
            if attr.contains('p') {
                continue;
            }
            let size = f
                .get("length")
                .and_then(Value::as_int)
                .and_then(|n| u64::try_from(n).ok())
                .ok_or(Error::Shape("file without a length"))?;
            let Some(Value::List(parts)) = f.get("path.utf-8").or_else(|| f.get("path")) else {
                return Err(Error::Shape("file without a path"));
            };
            let parts: Option<Vec<&str>> = parts.iter().map(Value::as_str).collect();
            let parts = parts.ok_or(Error::Shape("path is not UTF-8"))?;
            files.push(TorrentFile {
                path: path_of(&parts),
                size,
                pieces_root: None,
            });
        }
    } else {
        let size = info
            .get("length")
            .and_then(Value::as_int)
            .and_then(|n| u64::try_from(n).ok())
            .ok_or(Error::Shape("no files and no length"))?;
        files.push(TorrentFile {
            path: name.clone(),
            size,
            pieces_root: None,
        });
    }
    Ok(Metainfo {
        name,
        piece_length,
        meta_version,
        files,
    })
}

/// Where the bencoded value starting at `i` ends.
fn skip(buf: &[u8], i: usize, depth: usize) -> Result<usize, Error> {
    if depth > MAX_DEPTH {
        return Err(Error::Shape("nested too deeply"));
    }
    match buf.get(i) {
        Some(b'i') => buf[i..]
            .iter()
            .position(|&b| b == b'e')
            .map(|n| i + n + 1)
            .ok_or(Error::Shape("unterminated integer")),
        Some(b'l' | b'd') => {
            let mut j = i + 1;
            while buf.get(j) != Some(&b'e') {
                if j >= buf.len() {
                    return Err(Error::Shape("unterminated list"));
                }
                j = skip(buf, j, depth + 1)?;
            }
            Ok(j + 1)
        }
        Some(b'0'..=b'9') => {
            let colon = buf[i..]
                .iter()
                .position(|&b| b == b':')
                .ok_or(Error::Shape("bad string length"))?;
            let len: usize = std::str::from_utf8(&buf[i..i + colon])
                .ok()
                .and_then(|s| s.parse().ok())
                .ok_or(Error::Shape("bad string length"))?;
            let end = i + colon + 1 + len;
            if end > buf.len() {
                return Err(Error::Shape("string runs past the end"));
            }
            Ok(end)
        }
        _ => Err(Error::Shape("not a bencoded value")),
    }
}

/// The info hashes of a `.torrent` file: the SHA-1 of its info dictionary
/// when it has v1 pieces, and the SHA-256 when it is v2 or hybrid. Hex.
pub fn info_hashes(buf: &[u8]) -> Result<(Option<String>, Option<String>), Error> {
    use sha1::{Digest as _, Sha1};
    use sha2::Sha256;
    let root = decode(buf)?;
    let info = root.get("info").ok_or(Error::Shape("no info dictionary"))?;
    let v1 = info.get("pieces").is_some();
    let v2 = info.get("meta version").and_then(Value::as_int) == Some(2);
    // Find the info dictionary's bytes as they are in the file.
    if buf.first() != Some(&b'd') {
        return Err(Error::Shape("not a dictionary"));
    }
    let mut i = 1;
    let span = loop {
        if buf.get(i) == Some(&b'e') || i >= buf.len() {
            return Err(Error::Shape("no info dictionary"));
        }
        let key_end = skip(buf, i, 1)?;
        let colon = buf[i..key_end].iter().position(|&b| b == b':').unwrap_or(0);
        let key = &buf[i + colon + 1..key_end];
        let value_end = skip(buf, key_end, 1)?;
        if key == b"info" {
            break &buf[key_end..value_end];
        }
        i = value_end;
    };
    Ok((
        v1.then(|| hex(&Sha1::digest(span))),
        v2.then(|| hex(&Sha256::digest(span))),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bencode_values_decode() {
        assert_eq!(decode(b"i42e").unwrap(), Value::Int(42));
        assert_eq!(decode(b"i-7e").unwrap(), Value::Int(-7));
        assert_eq!(decode(b"4:spam").unwrap(), Value::Bytes(b"spam"));
        let v = decode(b"d3:bar4:spam3:fooi42e1:ll1:ai1eee").unwrap();
        assert_eq!(v.get("bar").and_then(Value::as_str), Some("spam"));
        assert_eq!(v.get("foo").and_then(Value::as_int), Some(42));
        for bad in [
            &b""[..],
            b"i42",
            b"i04e",
            b"i-0e",
            b"ie",
            b"5:spam",
            b"l",
            b"d3:foo",
            b"i1ei2e",
            b"x",
        ] {
            assert!(decode(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
        let deep = format!("{}{}", "l".repeat(100), "e".repeat(100));
        assert_eq!(decode(deep.as_bytes()), Err(Error::Limit));
    }

    #[test]
    fn v1_torrents_list_files_without_padding() {
        let t = b"d4:infod5:filesld6:lengthi5e4:pathl1:a5:x.bineed4:attr1:p6:lengthi3e4:pathl4:.pad1:3eed6:lengthi7e4:pathl5:y.bineee4:name3:set12:piece lengthi16384eee";
        let m = parse(t).unwrap();
        assert_eq!(m.name, "set");
        assert_eq!(m.meta_version, 1);
        assert_eq!(
            m.files,
            vec![
                TorrentFile {
                    path: "a/x.bin".into(),
                    size: 5,
                    pieces_root: None
                },
                TorrentFile {
                    path: "y.bin".into(),
                    size: 7,
                    pieces_root: None
                },
            ]
        );
        let single = b"d4:infod6:lengthi9e4:name5:f.bin12:piece lengthi16384eee";
        assert_eq!(parse(single).unwrap().files[0].path, "f.bin");
    }

    #[test]
    fn hybrid_torrents_use_the_v2_file_tree() {
        let bytes = include_bytes!("../../fixtures/pirateface/echovlm.torrent");
        let m = parse(bytes).unwrap();
        assert_eq!(m.name, "EchoVLM");
        assert_eq!(m.meta_version, 2);
        assert_eq!(m.piece_length, 16 * 1024 * 1024);
        assert_eq!(m.files.len(), 17, "pad files are left out");
        let shard = m
            .files
            .iter()
            .find(|f| f.path == "model-00001-of-00005.safetensors")
            .unwrap();
        assert_eq!(shard.size, 6_872_785_360);
        assert!(shard.pieces_root.as_ref().is_some_and(|r| r.len() == 64));
        // A file of one 16 KiB block has its SHA-256 as its pieces root.
        let small = m.files.iter().find(|f| f.path == "config.json").unwrap();
        assert_eq!(
            small.pieces_root.as_deref(),
            Some("06cda37c12a11489977af27a83283f707815474ac845cc42037205d460d07d25")
        );
    }

    #[test]
    fn info_hash_is_taken_over_the_info_bytes() {
        use sha1::{Digest as _, Sha1};
        let info = b"d6:lengthi3e4:name1:a12:piece lengthi16384e6:pieces0:e";
        let mut t = b"d8:announce3:x:y4:info".to_vec();
        t.extend_from_slice(info);
        t.push(b'e');
        let (v1, v2) = info_hashes(&t).unwrap();
        assert_eq!(v1.unwrap(), hex(&Sha1::digest(info)));
        assert!(v2.is_none());
        assert!(info_hashes(b"d4:infoi3e").is_err());
    }
}
