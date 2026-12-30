//! What an upload sends: small files from memory, larger ones piece by piece from the disk.
//!
//! A large file is never in memory as a whole (nor is its encrypted copy): each piece is read,
//! encrypted for the Vault, sent and dropped. All pieces of all uploads share UPLOAD_MEM_MIB.

use crate::crypto;
use anyhow::{bail, Result};
use bytes::Bytes;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::sync::Semaphore;

/// memory all uploads of this process may use for file content at once
const UPLOAD_MEM_MIB: u32 = 256;
/// large files uploading at once; more would only leave each with a few pieces at a time
const LARGE_AT_ONCE: usize = 16;
const MIB: u64 = 1024 * 1024;

fn mem_slots() -> Arc<Semaphore> {
    static S: OnceLock<Arc<Semaphore>> = OnceLock::new();
    S.get_or_init(|| Arc::new(Semaphore::new(UPLOAD_MEM_MIB as usize))).clone()
}

/// Wait until `bytes` of file content fit into the upload memory; they count while the permit lives.
pub async fn memory(bytes: u64) -> Result<tokio::sync::OwnedSemaphorePermit> {
    let mib = bytes.div_ceil(MIB).clamp(1, UPLOAD_MEM_MIB as u64) as u32;
    Ok(mem_slots().acquire_many_owned(mib).await?)
}

/// Wait for a turn to upload a large file.
pub async fn large_file() -> Result<tokio::sync::OwnedSemaphorePermit> {
    static S: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Ok(S.get_or_init(|| Arc::new(Semaphore::new(LARGE_AT_ONCE))).clone().acquire_owned().await?)
}

/// What an upload in progress should do before its next piece.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Go,
    /// syncing is paused: keep what is uploaded and continue later
    Wait,
    /// the session ends
    Stop,
}

tokio::task_local! {
    /// Set by the engine around one file's upload.
    pub static GATE: Arc<dyn Fn() -> Gate + Send + Sync>;
}

/// Wait while syncing is paused; an error when it stops. Uploads without a gate just go on.
pub async fn gate() -> Result<()> {
    loop {
        match GATE.try_with(|g| g()).unwrap_or(Gate::Go) {
            Gate::Go => return Ok(()),
            Gate::Wait => tokio::time::sleep(std::time::Duration::from_millis(500)).await,
            Gate::Stop => bail!("sync stopped"),
        }
    }
}

/// A file on disk, uploaded piece by piece.
#[derive(Clone, Debug)]
pub struct FileSource {
    path: PathBuf,
    size: u64,
    modified: u64,
    /// refuse a file another program is writing to
    strict: bool,
}

const SHARE_READ: u32 = 1;
const SHARE_ALL: u32 = 7;
const SEQUENTIAL: u32 = 0x0800_0000; // FILE_FLAG_SEQUENTIAL_SCAN: Windows drops read pages early

fn open(p: &Path, share: u32) -> Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new().read(true).share_mode(share).custom_flags(SEQUENTIAL).open(p) {
        Ok(f) => Ok(f),
        Err(e) if e.raw_os_error() == Some(32) => bail!("file is in use, retrying later"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("the file was moved or deleted before its upload ended (in use)"),
        Err(e) => Err(e.into()),
    }
}

fn stamp(m: &std::fs::Metadata) -> (u64, u64) {
    use std::os::windows::fs::MetadataExt;
    (m.len(), m.last_write_time())
}

impl FileSource {
    /// A file that nothing may write to while it uploads. It isn't locked during the upload (that can
    /// take hours): a change is noticed and ends the upload before Drime stores it.
    pub fn new(p: &Path) -> Result<Self> {
        let (size, modified) = stamp(&open(p, SHARE_READ)?.metadata()?);
        Ok(FileSource { path: p.to_path_buf(), size, modified, strict: true })
    }

    /// For backups: also takes files other programs have open, as they are.
    pub fn new_shared(p: &Path) -> Result<Self> {
        let (size, modified) = stamp(&open(p, SHARE_ALL)?.metadata()?);
        Ok(FileSource { path: p.to_path_buf(), size, modified, strict: false })
    }

    pub fn len(&self) -> u64 {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Is the file still what this upload began with, and nothing about to write to it?
    pub fn unchanged(&self) -> Result<()> {
        if self.strict && stamp(&open(&self.path, SHARE_READ)?.metadata()?) != (self.size, self.modified) {
            bail!("the file changed during its upload (in use), retrying later");
        }
        Ok(())
    }

    /// The content from the start; with `key`, encrypted for the Vault. A key is for one reader only:
    /// a second one could meet other content and encrypt it with the same nonces.
    pub fn pieces(&self, key: Option<[u8; 32]>) -> Result<Pieces> {
        let (enc, rest) = match key {
            Some(k) => {
                let (e, header) = crypto::Encryptor::new(k);
                (Some(e), header)
            }
            None => (None, vec![]),
        };
        Ok(Pieces::File(Box::new(Reader { src: self.clone(), left: self.size, enc, rest })))
    }

    async fn bytes(&self) -> Result<Bytes> {
        let mut p = self.pieces(None)?;
        let n = self.size as usize;
        tokio::task::spawn_blocking(move || p.next(n)).await?
    }
}

/// What to upload.
#[derive(Clone)]
pub enum Data {
    Mem(Bytes),
    File(FileSource),
}

impl From<Bytes> for Data {
    fn from(b: Bytes) -> Self {
        Data::Mem(b)
    }
}

impl From<FileSource> for Data {
    fn from(f: FileSource) -> Self {
        Data::File(f)
    }
}

impl Data {
    pub fn len(&self) -> u64 {
        match self {
            Data::Mem(b) => b.len() as u64,
            Data::File(f) => f.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The whole content, for the requests that take small files.
    pub async fn bytes(&self) -> Result<Bytes> {
        match self {
            Data::Mem(b) => Ok(b.clone()),
            Data::File(f) => f.bytes().await,
        }
    }

    pub fn pieces(&self) -> Result<Pieces> {
        match self {
            Data::Mem(b) => Ok(Pieces::Mem(b.clone())),
            Data::File(f) => f.pieces(None),
        }
    }
}

/// The content in order, each part of it handed out (and encrypted) exactly once.
pub enum Pieces {
    Mem(Bytes),
    File(Box<Reader>),
}

pub struct Reader {
    src: FileSource,
    /// not read from the file yet
    left: u64,
    enc: Option<crypto::Encryptor>,
    /// ready to send, from the block the last piece ended in
    rest: Vec<u8>,
}

impl Pieces {
    /// Bytes still to come, as they are sent.
    pub fn len(&self) -> u64 {
        match self {
            Pieces::Mem(b) => b.len() as u64,
            Pieces::File(r) => {
                let macs = if r.enc.is_some() { r.left.div_ceil(crypto::BLOCK as u64) * crypto::MAC as u64 } else { 0 };
                r.rest.len() as u64 + r.left + macs
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The next `n` bytes (fewer at the end). Blocking: reads and encrypts.
    pub fn next(&mut self, n: usize) -> Result<Bytes> {
        match self {
            Pieces::Mem(b) => Ok(b.split_to(n.min(b.len()))),
            Pieces::File(r) => r.next(n),
        }
    }

    /// Before Drime is told to store it: is the file still the one that was sent?
    fn unchanged(&self) -> Result<()> {
        match self {
            Pieces::Mem(_) => Ok(()),
            Pieces::File(r) => r.src.unchanged(),
        }
    }

    /// `next` off the async threads. The last piece only comes if the file didn't change meanwhile.
    pub async fn take(mut self, n: usize) -> Result<(Bytes, Pieces)> {
        if let Pieces::Mem(b) = &mut self {
            let piece = b.split_to(n.min(b.len()));
            return Ok((piece, self));
        }
        tokio::task::spawn_blocking(move || {
            let piece = self.next(n)?;
            if self.is_empty() {
                self.unchanged()?;
            }
            Ok((piece, self))
        })
        .await?
    }
}

impl Reader {
    fn next(&mut self, n: usize) -> Result<Bytes> {
        use std::io::{Read, Seek};
        // open only while a piece is read: an open file would keep the folders above it from being
        // renamed or moved for as long as the upload takes
        let mut file = open(&self.src.path, SHARE_ALL)?;
        if self.src.strict && stamp(&file.metadata()?) != (self.src.size, self.src.modified) {
            bail!("the file changed during its upload (in use), retrying later");
        }
        file.seek(std::io::SeekFrom::Start(self.src.size - self.left))?;
        let mut out = Vec::with_capacity(n + crypto::BLOCK + crypto::MAC);
        out.append(&mut self.rest);
        let mut block = vec![0u8; crypto::BLOCK];
        while out.len() < n && self.left > 0 {
            let k = self.left.min(crypto::BLOCK as u64) as usize;
            if let Err(e) = file.read_exact(&mut block[..k]) {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    bail!("the file got shorter during its upload (in use), retrying later");
                }
                return Err(e.into());
            }
            self.left -= k as u64;
            match &mut self.enc {
                Some(e) => out.extend_from_slice(&e.block(&block[..k])),
                None => out.extend_from_slice(&block[..k]),
            }
        }
        if out.len() > n {
            self.rest = out[n..].to_vec();
            out.truncate(n);
        }
        Ok(Bytes::from(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str, data: &[u8]) -> PathBuf {
        let p = std::env::temp_dir().join(format!("drime-od-upload-{}-{name}", std::process::id()));
        std::fs::write(&p, data).unwrap();
        p
    }

    fn all(mut p: Pieces, n: usize) -> Vec<u8> {
        let (total, mut out) = (p.len(), vec![]);
        while !p.is_empty() {
            let before = p.len();
            let b = p.next(n).unwrap();
            assert_eq!(b.len() as u64, before.min(n as u64));
            out.extend_from_slice(&b);
        }
        assert_eq!(out.len() as u64, total);
        out
    }

    #[test]
    fn pieces_are_the_file() {
        for size in [0usize, 1, 65535, 65536, 65537, 1_000_003] {
            let data: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
            let p = temp(&format!("plain-{size}"), &data);
            let src = FileSource::new(&p).unwrap();
            assert_eq!(src.len(), size as u64);
            for n in [70_000, 65_536, 5_000_000] {
                assert_eq!(all(src.pieces(None).unwrap(), n), data);
                let key = crypto::random_key();
                let enc = all(src.pieces(Some(key)).unwrap(), n);
                assert_eq!(enc.len() as u64, crypto::encrypted_size(size as u64));
                let base = crypto::parse_header(&enc).unwrap();
                assert_eq!(crypto::decrypt_blocks(&key, &base, 0, &enc[crypto::HEADER_SIZE..]).unwrap(), data);
            }
            std::fs::remove_file(p).unwrap();
        }
    }

    #[tokio::test]
    async fn a_change_ends_the_upload() {
        let p = temp("change", &vec![7u8; 300_000]);
        let src = FileSource::new(&p).unwrap();
        let (_, rest) = src.pieces(None).unwrap().take(100_000).await.unwrap();
        // same size, other content
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(&p, vec![8u8; 300_000]).unwrap();
        let e = rest.take(200_000).await.err().unwrap().to_string();
        assert!(e.contains("in use"), "{e}");
        // shorter
        let src = FileSource::new(&p).unwrap();
        let (_, rest) = src.pieces(None).unwrap().take(100_000).await.unwrap();
        std::fs::write(&p, vec![8u8; 150_000]).unwrap();
        assert!(rest.take(200_000).await.err().unwrap().to_string().contains("in use"));
        // another program has it open for writing
        let w = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        assert!(FileSource::new(&p).unwrap_err().to_string().contains("in use"));
        assert!(FileSource::new_shared(&p).is_ok());
        drop(w);
        // moved away
        let src = FileSource::new(&p).unwrap();
        let (_, rest) = src.pieces(None).unwrap().take(100_000).await.unwrap();
        std::fs::remove_file(p).unwrap();
        assert!(rest.take(200_000).await.err().unwrap().to_string().contains("in use"));
    }
}
