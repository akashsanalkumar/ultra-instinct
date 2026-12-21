//! Sparse, out-of-order file writing + checksum verification.
//!
//! Blocks from different adapters arrive out of order. The file is marked sparse
//! (`FSCTL_SET_SPARSE`) and pre-sized, so writing at a high offset never stalls
//! on zero-filling the gap. All writes go through one dedicated writer thread fed
//! by a bounded channel: when the disk falls behind, senders wait (DiskWatch
//! backpressure) instead of buffering unbounded memory.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use bytes::Bytes;
use tokio::sync::{mpsc, oneshot};

/// Create (or reopen, for resume) a sparse file of exactly `len` bytes.
pub fn create_sparse(path: &Path, len: Option<u64>) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    set_sparse(&file)?;
    if let Some(len) = len {
        file.set_len(len)?;
    }
    Ok(file)
}

#[cfg(windows)]
fn set_sparse(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;

    let mut returned = 0u32;
    // SAFETY: valid file handle; FSCTL_SET_SPARSE with no input buffer means "set sparse".
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        // FAT32/exFAT USB drives don't support sparse files; fall back to a normal file.
        tracing::debug!("FSCTL_SET_SPARSE unsupported: {}", io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn set_sparse(_file: &File) -> io::Result<()> {
    Ok(()) // ext4/APFS create sparse files implicitly.
}

#[cfg(windows)]
fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        offset += n as u64;
        buf = &buf[n..];
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_at(file: &File, offset: u64, buf: &[u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}

enum Cmd {
    Write { offset: u64, data: Bytes },
    Flush(oneshot::Sender<io::Result<()>>),
}

/// Handle to the writer thread. Cheap to clone.
#[derive(Clone)]
pub struct DiskWriter {
    tx: mpsc::Sender<Cmd>,
    stats: Arc<DiskStats>,
}

/// Exposed for the scheduler's DiskWatch: how far behind the disk is.
#[derive(Default)]
pub struct DiskStats {
    pub queued_bytes: AtomicU64,
    pub written_bytes: AtomicU64,
    /// Most recent write latency in microseconds.
    pub last_write_us: AtomicU64,
}

impl DiskWriter {
    /// `queue_chunks` bounds memory: with 256 KiB chunks, 64 => at most 16 MiB in flight.
    pub fn spawn(file: File, queue_chunks: usize) -> Self {
        let (tx, mut rx) = mpsc::channel::<Cmd>(queue_chunks);
        let stats = Arc::new(DiskStats::default());
        let st = stats.clone();
        std::thread::Builder::new()
            .name("ui-disk-writer".into())
            .spawn(move || {
                let mut failed: Option<io::Error> = None;
                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        Cmd::Write { offset, data } => {
                            let len = data.len() as u64;
                            if failed.is_none() {
                                let t = Instant::now();
                                match write_all_at(&file, offset, &data) {
                                    Ok(()) => {
                                        st.written_bytes.fetch_add(len, Ordering::Relaxed);
                                        st.last_write_us.store(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                                    }
                                    Err(e) => failed = Some(e),
                                }
                            }
                            st.queued_bytes.fetch_sub(len, Ordering::Relaxed);
                        }
                        Cmd::Flush(reply) => {
                            let res = match &failed {
                                Some(e) => Err(io::Error::new(e.kind(), e.to_string())),
                                None => file.sync_data(),
                            };
                            let _ = reply.send(res);
                        }
                    }
                }
            })
            .expect("spawn disk writer");
        Self { tx, stats }
    }

    /// Queue a write. Waits when the queue is full (backpressure).
    pub async fn write(&self, offset: u64, data: Bytes) -> io::Result<()> {
        self.stats.queued_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        self.tx
            .send(Cmd::Write { offset, data })
            .await
            .map_err(|_| io::Error::other("disk writer stopped"))
    }

    /// Wait until every queued write is on disk; reports the first write error, if any.
    pub async fn flush(&self) -> io::Result<()> {
        let (reply, rx) = oneshot::channel();
        self.tx.send(Cmd::Flush(reply)).await.map_err(|_| io::Error::other("disk writer stopped"))?;
        rx.await.map_err(|_| io::Error::other("disk writer stopped"))?
    }

    pub fn stats(&self) -> &DiskStats {
        &self.stats
    }
}

/// Expected checksum, parsed from `md5:<hex>` / `sha256:<hex>` (bare 32/64 hex also accepted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checksum {
    Md5(String),
    Sha256(String),
}

impl Checksum {
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let (algo, hex) = match s.split_once(':') {
            Some((a, h)) => (a.to_ascii_lowercase(), h.trim()),
            None => (String::new(), s),
        };
        let hex = hex.to_ascii_lowercase();
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        match (algo.as_str(), hex.len()) {
            ("md5", 32) | ("", 32) => Some(Self::Md5(hex)),
            ("sha256" | "sha-256", 64) | ("", 64) => Some(Self::Sha256(hex)),
            _ => None,
        }
    }

    /// Hash `path` (blocking; call from `spawn_blocking`) and compare.
    pub fn verify(&self, path: &Path) -> io::Result<bool> {
        let actual = match self {
            Self::Md5(_) => hash_file::<md5::Md5>(path)?,
            Self::Sha256(_) => hash_file::<sha2::Sha256>(path)?,
        };
        let expected = match self {
            Self::Md5(h) | Self::Sha256(h) => h,
        };
        Ok(&actual == expected)
    }
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    hash_file::<sha2::Sha256>(path)
}

fn hash_file<D: sha2::Digest>(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut h = D::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn out_of_order_writes_produce_exact_file() {
        let dir = std::env::temp_dir().join(format!("ui-disk-{}", uuid::Uuid::new_v4()));
        let path = dir.join("f.bin");
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();

        let w = DiskWriter::spawn(create_sparse(&path, Some(data.len() as u64)).unwrap(), 4);
        // Write 3 chunks in reverse order.
        for (start, end) in [(200_000, 300_000), (100_000, 200_000), (0, 100_000)] {
            w.write(start as u64, Bytes::copy_from_slice(&data[start..end])).await.unwrap();
        }
        w.flush().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert_eq!(w.stats().written_bytes.load(Ordering::Relaxed), data.len() as u64);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parses_checksums() {
        assert!(matches!(Checksum::parse("sha256:ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789"), Some(Checksum::Sha256(_))));
        assert!(matches!(Checksum::parse("d41d8cd98f00b204e9800998ecf8427e"), Some(Checksum::Md5(_))));
        assert!(Checksum::parse("sha256:zz").is_none());
    }

    #[test]
    fn verifies_known_hashes() {
        let dir = std::env::temp_dir().join(format!("ui-hash-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("abc.txt");
        std::fs::write(&p, b"abc").unwrap();
        assert!(Checksum::parse("md5:900150983cd24fb0d6963f7d28e17f72").unwrap().verify(&p).unwrap());
        assert!(
            Checksum::parse("sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
                .unwrap()
                .verify(&p)
                .unwrap()
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
