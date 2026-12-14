//! An uncompressed ZIP of several files, streamed as it is read. See
//! docs/architecture.md, §8 (Client downloads).
//!
//! Model files do not compress, so entries are stored as they are. Sizes
//! are known in advance, so the length is sent up front and browsers show
//! progress; CRC-32s follow each file in a data descriptor. The archive is
//! kept under 4 GB so it needs no ZIP64, which some unzip tools (macOS's
//! among them) handle badly. Larger selections use the manifest instead.
//! A browser cannot resume a streamed archive, which is another reason to
//! keep them small.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use bytes::Bytes;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

use crate::throttle::Throttle;

/// The largest archive served: below 4 GiB, so no ZIP64 is needed.
pub const MAX_BYTES: u64 = 4_000_000_000;
const MAX_FILES: usize = 65_000;
const LOCAL: u64 = 30;
const DESCRIPTOR: u64 = 16;
const CENTRAL: u64 = 46;
const END: u64 = 22;
/// Data descriptor follows the data; names are UTF-8.
const FLAGS: u16 = 0x0008 | 0x0800;
/// Unix, ZIP 2.0, so permissions are read.
const MADE_BY: u16 = (3 << 8) | 20;
const NEEDED: u16 = 20;
/// 1980-01-01 00:00, the earliest DOS date: the files' own times would
/// tell nothing useful and would change the bytes from one request to
/// the next.
const DOS_DATE: u16 = (1 << 5) | 1;
const MODE: u32 = 0o100644 << 16;

#[derive(Debug, Clone)]
pub struct Entry {
    /// The path inside the archive.
    pub name: String,
    pub disk: PathBuf,
    pub size: u64,
}

/// The archive's exact length, or `None` if it would need ZIP64.
pub fn length(entries: &[Entry]) -> Option<u64> {
    if entries.len() > MAX_FILES {
        return None;
    }
    let mut total = END;
    for e in entries {
        if e.name.len() > u16::MAX as usize {
            return None;
        }
        let name = e.name.len() as u64;
        total += LOCAL + name + e.size + DESCRIPTOR + CENTRAL + name;
    }
    (total <= MAX_BYTES).then_some(total)
}

fn local_header(e: &Entry) -> Vec<u8> {
    let mut h = Vec::with_capacity(LOCAL as usize + e.name.len());
    h.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    h.extend_from_slice(&NEEDED.to_le_bytes());
    h.extend_from_slice(&FLAGS.to_le_bytes());
    h.extend_from_slice(&0u16.to_le_bytes()); // stored
    h.extend_from_slice(&0u16.to_le_bytes()); // time
    h.extend_from_slice(&DOS_DATE.to_le_bytes());
    h.extend_from_slice(&[0; 12]); // CRC and sizes: in the descriptor
    h.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
    h.extend_from_slice(&0u16.to_le_bytes()); // extra
    h.extend_from_slice(e.name.as_bytes());
    h
}

fn descriptor(crc: u32, size: u32) -> Vec<u8> {
    let mut d = Vec::with_capacity(DESCRIPTOR as usize);
    d.extend_from_slice(&0x0807_4b50u32.to_le_bytes());
    d.extend_from_slice(&crc.to_le_bytes());
    d.extend_from_slice(&size.to_le_bytes());
    d.extend_from_slice(&size.to_le_bytes());
    d
}

fn central(e: &Entry, crc: u32, offset: u32) -> Vec<u8> {
    let size = e.size as u32;
    let mut c = Vec::with_capacity(CENTRAL as usize + e.name.len());
    c.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    c.extend_from_slice(&MADE_BY.to_le_bytes());
    c.extend_from_slice(&NEEDED.to_le_bytes());
    c.extend_from_slice(&FLAGS.to_le_bytes());
    c.extend_from_slice(&0u16.to_le_bytes());
    c.extend_from_slice(&0u16.to_le_bytes());
    c.extend_from_slice(&DOS_DATE.to_le_bytes());
    c.extend_from_slice(&crc.to_le_bytes());
    c.extend_from_slice(&size.to_le_bytes());
    c.extend_from_slice(&size.to_le_bytes());
    c.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
    c.extend_from_slice(&[0; 8]); // extra, comment, disk, internal attributes
    c.extend_from_slice(&MODE.to_le_bytes());
    c.extend_from_slice(&offset.to_le_bytes());
    c.extend_from_slice(e.name.as_bytes());
    c
}

fn end(entries: usize, central_size: u32, central_offset: u32) -> Vec<u8> {
    let mut d = Vec::with_capacity(END as usize);
    d.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    d.extend_from_slice(&[0; 4]); // disk numbers
    d.extend_from_slice(&(entries as u16).to_le_bytes());
    d.extend_from_slice(&(entries as u16).to_le_bytes());
    d.extend_from_slice(&central_size.to_le_bytes());
    d.extend_from_slice(&central_offset.to_le_bytes());
    d.extend_from_slice(&0u16.to_le_bytes());
    d
}

type Chunk = Result<Bytes, std::io::Error>;

async fn write(tx: &mpsc::Sender<Chunk>, throttle: &Throttle, data: Vec<u8>) -> bool {
    throttle.wait(data.len()).await;
    tx.send(Ok(Bytes::from(data))).await.is_ok()
}

/// Streams the archive. Call [`length`] first: entries must fit. A file
/// that changed size or cannot be read ends the stream with an error, so
/// the client sees a failed download rather than a wrong file.
pub fn stream(entries: Vec<Entry>, throttle: Arc<Throttle>) -> Body {
    let (tx, mut rx) = mpsc::channel::<Chunk>(4);
    tokio::spawn(async move {
        let mut offset = 0u64;
        let mut directory = Vec::new();
        let mut buf = vec![0u8; 256 * 1024];
        for e in &entries {
            let header = local_header(e);
            let start = offset;
            offset += header.len() as u64;
            if !write(&tx, &throttle, header).await {
                return;
            }
            let mut file = match tokio::fs::File::open(&e.disk).await {
                Ok(f) => f,
                Err(err) => {
                    let _ = tx.send(Err(err)).await;
                    return;
                }
            };
            let mut crc = crc32fast::Hasher::new();
            let mut sent = 0u64;
            loop {
                let n = match file.read(&mut buf).await {
                    Ok(n) => n,
                    Err(err) => {
                        let _ = tx.send(Err(err)).await;
                        return;
                    }
                };
                if n == 0 {
                    break;
                }
                if sent + n as u64 > e.size {
                    break;
                }
                crc.update(&buf[..n]);
                sent += n as u64;
                if !write(&tx, &throttle, buf[..n].to_vec()).await {
                    return;
                }
            }
            if sent != e.size {
                let _ = tx
                    .send(Err(std::io::Error::other(format!(
                        "{} changed on disk",
                        e.name
                    ))))
                    .await;
                return;
            }
            offset += sent;
            let crc = crc.finalize();
            let d = descriptor(crc, e.size as u32);
            offset += d.len() as u64;
            if !write(&tx, &throttle, d).await {
                return;
            }
            directory.extend(central(e, crc, start as u32));
        }
        let central_size = directory.len() as u32;
        let central_offset = offset as u32;
        directory.extend(end(entries.len(), central_size, central_offset));
        let _ = write(&tx, &throttle, directory).await;
    });
    let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
    Body::from_stream(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn the_archive_has_its_stated_length_and_a_valid_directory() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"hello").unwrap();
        std::fs::write(&b, vec![7u8; 300_000]).unwrap();
        let entries = vec![
            Entry {
                name: "model/config.json".into(),
                disk: a,
                size: 5,
            },
            Entry {
                name: "model/weights.bin".into(),
                disk: b,
                size: 300_000,
            },
        ];
        let len = length(&entries).unwrap();
        let body = stream(entries, Arc::new(Throttle::default()));
        let bytes = body.collect().await.unwrap().to_bytes();
        assert_eq!(bytes.len() as u64, len);
        // End of central directory: two entries, directory just before it.
        let eocd = &bytes[bytes.len() - 22..];
        assert_eq!(&eocd[..4], &[0x50, 0x4b, 0x05, 0x06]);
        assert_eq!(u16::from_le_bytes([eocd[10], eocd[11]]), 2);
        let cd_size = u32::from_le_bytes(eocd[12..16].try_into().unwrap()) as usize;
        let cd_off = u32::from_le_bytes(eocd[16..20].try_into().unwrap()) as usize;
        assert_eq!(cd_off + cd_size, bytes.len() - 22);
        // The first entry's CRC is that of "hello".
        let cd = &bytes[cd_off..];
        assert_eq!(&cd[..4], &[0x50, 0x4b, 0x01, 0x02]);
        let crc = u32::from_le_bytes(cd[16..20].try_into().unwrap());
        assert_eq!(crc, crc32fast::hash(b"hello"));
        assert_eq!(&bytes[30..47], b"model/config.json");
        assert_eq!(&bytes[47..52], b"hello");
    }

    #[test]
    fn too_large_needs_the_manifest() {
        let e = Entry {
            name: "x".into(),
            disk: PathBuf::new(),
            size: MAX_BYTES,
        };
        assert_eq!(length(&[e]), None);
    }
}
